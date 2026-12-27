//! #875 — `symforge serve --project ALIAS=PATH` serves several operator-fixed
//! repositories from one process, routes `project` on HTTP `/mcp`, and refuses a
//! client `index_folder` unless the operator allows it.
//!
//! Every test drives the REAL `serve::run` (bound on `127.0.0.1:0`, loopback only,
//! never a wildcard address) and learns the bound address through `bound_addr_tx`.
//! Every wait on the spawned server is bounded by a timeout.
#![cfg(feature = "server")]

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use symforge::server::serve::{ServeArgs, ServeError, run};

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

const WAIT: Duration = Duration::from_secs(120);

/// A fixture repository with one uniquely named file and symbol.
fn fixture_repo(file: &str, symbol: &str) -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().expect("fixture root");
    std::fs::create_dir(dir.path().join(".git")).expect("plant .git");
    std::fs::write(dir.path().join(file), format!("pub fn {symbol}() {{}}\n")).expect("seed");
    dir
}

fn spec(alias: &str, path: &Path) -> String {
    format!("{alias}={}", path.display())
}

fn args(projects: Vec<String>, allow_index_folder: bool) -> ServeArgs {
    ServeArgs {
        listen: "127.0.0.1:0".to_string(),
        explicit_listen: true,
        projects,
        allow_index_folder,
        ..ServeArgs::default()
    }
}

/// A running serve: its `/mcp` URL and the task to abort at the end.
struct Served {
    url: String,
    task: tokio::task::JoinHandle<Result<(), ServeError>>,
    /// These tests drive the granular tools, which only the full surface serves.
    _surface: stel_surface_env::EnvVarGuard,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start(mut serve_args: ServeArgs) -> Served {
    let surface = stel_surface_env::set_symforge_surface("full");
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    serve_args.bound_addr_tx = Some(tx);
    let task = tokio::spawn(run(serve_args));
    let bound = tokio::task::spawn_blocking(move || rx.recv_timeout(WAIT))
        .await
        .expect("join the address wait");
    let addr: SocketAddr = match bound {
        Ok(Ok(addr)) => addr,
        Ok(Err(bind)) => panic!("serve failed to bind: {bind}"),
        Err(_) => {
            let outcome = tokio::time::timeout(WAIT, task).await;
            panic!("serve never reported a bound address: {outcome:?}");
        }
    };
    assert!(addr.ip().is_loopback(), "tests bind loopback only: {addr}");
    Served {
        url: format!("http://{addr}/mcp"),
        task,
        _surface: surface,
    }
}

/// `run` must refuse before binding; returns the refusal.
async fn refused(serve_args: ServeArgs) -> ServeError {
    tokio::time::timeout(WAIT, run(serve_args))
        .await
        .expect("a startup refusal returns promptly")
        .expect_err("serve must refuse to start")
}

async fn rpc(url: &str, method: &str, params: serde_json::Value) -> serde_json::Value {
    let client = reqwest::Client::builder()
        .timeout(WAIT)
        .build()
        .expect("client");
    let response = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .send()
        .await
        .expect("request sent");
    assert!(response.status().is_success(), "HTTP {}", response.status());
    response.json().await.expect("JSON-RPC body")
}

/// `tools/call`; returns (text, isError).
async fn call(url: &str, tool: &str, arguments: serde_json::Value) -> (String, bool) {
    let response = rpc(
        url,
        "tools/call",
        serde_json::json!({"name": tool, "arguments": arguments}),
    )
    .await;
    let result = &response["result"];
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text content: {response}"))
        .to_string();
    (text, result["isError"] == serde_json::json!(true))
}

struct TwoRepos {
    _a: tempfile::TempDir,
    _b: tempfile::TempDir,
    served: Served,
}

async fn two_repos() -> TwoRepos {
    let a = fixture_repo("alpha.rs", "alpha_only_fn");
    let b = fixture_repo("beta.rs", "beta_only_fn");
    let served = start(args(vec![spec("a", a.path()), spec("b", b.path())], false)).await;
    TwoRepos {
        _a: a,
        _b: b,
        served,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_clients_route_by_project_at_the_same_time() {
    let repos = two_repos().await;
    let url = repos.served.url.clone();
    let (a, b) = tokio::join!(
        call(
            &url,
            "search_symbols",
            serde_json::json!({"query": "alpha_only_fn", "project": "a"})
        ),
        call(
            &url,
            "search_symbols",
            serde_json::json!({"query": "beta_only_fn", "project": "b"})
        ),
    );
    assert!(!a.1 && a.0.contains("alpha_only_fn"), "project a: {}", a.0);
    assert!(!b.1 && b.0.contains("beta_only_fn"), "project b: {}", b.0);

    // Each answer comes from its own repository only.
    let (cross, _) = call(
        &url,
        "search_symbols",
        serde_json::json!({"query": "beta_only_fn", "project": "a"}),
    )
    .await;
    assert!(!cross.contains("beta.rs"), "a must not see b: {cross}");
    let absolute_beta = repos._b.path().join("beta.rs");
    let response = rpc(
        &url,
        "tools/call",
        serde_json::json!({"name":"get_file_content",
            "arguments":{"project":"a", "path":absolute_beta}}),
    )
    .await;
    let result = &response["result"];
    assert_eq!(result["isError"], true, "{response}");
    assert!(
        !result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("beta_only_fn")
    );
    assert!(
        result["_meta"]["symforge/project_evidence"]["canonical_root"]
            .as_str()
            .is_none_or(
                |root| Path::new(root).canonicalize().ok() != repos._b.path().canonicalize().ok()
            )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_or_unknown_project_lists_the_aliases() {
    let repos = two_repos().await;
    let url = &repos.served.url;

    let (missing, is_error) = call(url, "search_symbols", serde_json::json!({"query": "x"})).await;
    assert!(is_error, "missing project is an error: {missing}");
    assert!(
        missing.contains("pass project") && missing.contains("a, b"),
        "{missing}"
    );

    let (unknown, is_error) = call(
        url,
        "search_symbols",
        serde_json::json!({"query": "x", "project": "zzz"}),
    )
    .await;
    assert!(is_error, "unknown project is an error: {unknown}");
    assert!(
        unknown.contains("'zzz'") && unknown.contains("a, b"),
        "{unknown}"
    );

    // A path is never an alias.
    let (path, is_error) = call(
        url,
        "search_symbols",
        serde_json::json!({"query": "x", "project": "C:/somewhere/a"}),
    )
    .await;
    assert!(is_error && path.contains("a, b"), "{path}");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_repository_without_project_behaves_as_today() {
    let a = fixture_repo("alpha.rs", "alpha_only_fn");
    let served = start(ServeArgs {
        workspace_root: Some(a.path().to_path_buf()),
        ..args(Vec::new(), false)
    })
    .await;
    let (text, is_error) = call(
        &served.url,
        "search_symbols",
        serde_json::json!({"query": "alpha_only_fn"}),
    )
    .await;
    assert!(!is_error && text.contains("alpha_only_fn"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn client_index_folder_is_refused_and_changes_nothing() {
    let repos = two_repos().await;
    let url = &repos.served.url;
    let other = fixture_repo("gamma.rs", "gamma_only_fn");

    for arguments in [
        serde_json::json!({"path": other.path().display().to_string()}),
        serde_json::json!({"path": other.path().display().to_string(), "project": "a"}),
        serde_json::json!({"path": other.path().display().to_string(), "add": true}),
    ] {
        let (text, is_error) = call(url, "index_folder", arguments).await;
        assert!(is_error, "index_folder must be refused: {text}");
        assert!(
            text.contains("fixed by the operator") && text.contains("a, b"),
            "{text}"
        );
    }

    for query in ["reindex", ""] {
        let (guide, error) = call(
            url,
            "code_search",
            serde_json::json!({"project": "a", "query": query}),
        )
        .await;
        assert!(!error && !guide.contains("def index_folder("), "{guide}");
        if !query.is_empty() {
            assert!(
                guide.contains("fixed") && guide.contains("alias"),
                "{guide}"
            );
        }
    }

    let (a, _) = call(
        url,
        "search_symbols",
        serde_json::json!({"query": "alpha_only_fn", "project": "a"}),
    )
    .await;
    assert!(a.contains("alpha_only_fn"), "a unchanged: {a}");
    let (gamma, _) = call(
        url,
        "search_symbols",
        serde_json::json!({"query": "gamma_only_fn", "project": "a"}),
    )
    .await;
    assert!(!gamma.contains("gamma.rs"), "nothing was indexed: {gamma}");
}

#[tokio::test(flavor = "multi_thread")]
async fn allow_index_folder_permits_it_on_one_repository() {
    let a = fixture_repo("alpha.rs", "alpha_only_fn");
    let other = fixture_repo("gamma.rs", "gamma_only_fn");
    let served = start(args(vec![spec("a", a.path())], true)).await;
    let (guide, error) = call(
        &served.url,
        "code_search",
        serde_json::json!({"query": "reindex"}),
    )
    .await;
    assert!(
        !error
            && guide.contains("index_folder directly")
            && !guide.contains("add=True")
            && !guide.contains("repo_map("),
        "{guide}"
    );
    let (refused, _) = call(
        &served.url,
        "code_execute",
        serde_json::json!({"code": format!(
            "index_folder(path={}, add=True)",
            serde_json::to_string(other.path()).unwrap()
        )}),
    )
    .await;
    assert!(
        refused.contains("index_folder directly") && !refused.contains("repo_map("),
        "{refused}"
    );
    let (text, is_error) = call(
        &served.url,
        "index_folder",
        serde_json::json!({"path": other.path().display().to_string()}),
    )
    .await;
    assert!(!is_error && text.starts_with("Indexed "), "{text}");
    let (gamma, _) = call(
        &served.url,
        "search_symbols",
        serde_json::json!({"query": "gamma_only_fn"}),
    )
    .await;
    assert!(gamma.contains("gamma_only_fn"), "{gamma}");
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_bad_project_lists() {
    let a = fixture_repo("alpha.rs", "alpha_only_fn");
    let b = fixture_repo("beta.rs", "beta_only_fn");
    let missing = a.path().join("does-not-exist");
    let nested = a.path().join("inner");
    std::fs::create_dir(&nested).expect("nested root");
    let cases: Vec<(Vec<String>, bool, &str)> = vec![
        (
            vec![spec("a", a.path()), spec("A", b.path())],
            false,
            "duplicate",
        ),
        (vec![spec("a/b", a.path())], false, "alias"),
        (vec![spec("a\\b", a.path())], false, "alias"),
        (vec![spec("*", a.path())], false, "alias"),
        (vec![spec("", a.path())], false, "alias"),
        (vec![spec(" a", a.path())], false, "alias"),
        (vec![spec("my repo", a.path())], false, "whitespace"),
        (vec![spec("a,b", a.path())], false, "comma"),
        (
            vec![spec("a", a.path()), spec("b", a.path())],
            false,
            "same repository",
        ),
        (
            vec![spec("a", a.path()), spec("inner", &nested)],
            false,
            "is inside",
        ),
        (vec![a.path().display().to_string()], false, "ALIAS=PATH"),
        (vec![spec("a", &missing)], false, "does not exist"),
        (
            vec![spec("a", a.path()), spec("b", b.path())],
            true,
            "--allow-index-folder",
        ),
    ];
    for (projects, allow, needle) in cases {
        let shown = format!("{projects:?} allow={allow}");
        let err = refused(args(projects, allow)).await;
        assert!(
            matches!(&err, ServeError::Projects(text) if text.contains(needle)),
            "{shown}: expected a --project refusal naming {needle:?}, got {err}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn resource_reads_route_by_project_or_list_the_aliases() {
    let repos = two_repos().await;
    let url = &repos.served.url;

    let routed = rpc(
        url,
        "resources/read",
        serde_json::json!({"uri": "symforge://file/content?path=beta.rs&project=b"}),
    )
    .await;
    let text = routed["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("routed read: {routed}"));
    assert!(text.contains("beta_only_fn"), "{text}");
    let echoed = routed["result"]["contents"][0]["uri"]
        .as_str()
        .unwrap_or_default();
    assert!(
        echoed.contains("project=b"),
        "the reply keeps ?project=: {echoed}"
    );

    // The same file does not exist in repository a.
    let elsewhere = rpc(
        url,
        "resources/read",
        serde_json::json!({"uri": "symforge://file/content?path=beta.rs&project=a"}),
    )
    .await;
    assert!(
        elsewhere["error"].is_object()
            || !elsewhere["result"]["contents"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("beta_only_fn"),
        "a must not serve b's file: {elsewhere}"
    );

    let ambiguous = rpc(
        url,
        "resources/read",
        serde_json::json!({"uri": "symforge://repo/map"}),
    )
    .await;
    let message = ambiguous["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("ambiguous read must error: {ambiguous}"));
    assert!(message.contains("a, b"), "{message}");

    // Static text needs no repository.
    let glossary = rpc(
        url,
        "resources/read",
        serde_json::json!({"uri": "symforge://glossary"}),
    )
    .await;
    assert!(
        glossary["result"]["contents"][0]["text"].is_string(),
        "{glossary}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn projects_fan_out_answers_from_every_listed_repository() {
    let repos = two_repos().await;
    let url = &repos.served.url;

    let (text, is_error) = call(
        url,
        "search_symbols",
        serde_json::json!({"query": "only_fn", "projects": ["*"]}),
    )
    .await;
    assert!(!is_error, "{text}");
    assert!(
        text.contains("alpha_only_fn") && text.contains("beta_only_fn"),
        "{text}"
    );
    assert!(
        text.contains("project: a") && text.contains("project: b"),
        "{text}"
    );

    let (unknown, is_error) = call(
        url,
        "search_symbols",
        serde_json::json!({"query": "only_fn", "projects": ["a", "zzz"]}),
    )
    .await;
    assert!(
        is_error && unknown.contains("'zzz'") && unknown.contains("a, b"),
        "{unknown}"
    );

    for (tool, arguments) in [
        ("get_repo_map", serde_json::json!({"projects": ["a", "b"]})),
        (
            "search_knowledge",
            serde_json::json!({"query": "x", "projects": ["a", "b"]}),
        ),
    ] {
        let (unsupported, is_error) = call(url, tool, arguments).await;
        assert!(
            is_error && unsupported.contains("pass project"),
            "{tool}: {unsupported}"
        );
    }

    // Fan-out answers are typed and checked like any other call.
    let response = rpc(
        url,
        "tools/call",
        serde_json::json!({"name": "search_symbols",
            "arguments": {"query": "only_fn", "projects": ["*"]}}),
    )
    .await;
    assert_eq!(
        response["result"]["_meta"]["symforge/result_status"]["outcome_class"],
        serde_json::json!("found"),
        "{response}"
    );
    let generation_for = |project| async move {
        let response = rpc(
            url,
            "tools/call",
            serde_json::json!({"name":"get_repo_map", "arguments":{"project":project}}),
        )
        .await;
        response["result"]["_meta"]["symforge/project_evidence"]["generation"]
            .as_u64()
            .expect("captured single-project generation")
    };
    let before = [generation_for("a").await, generation_for("b").await];
    let response = rpc(
        url,
        "tools/call",
        serde_json::json!({"name": "search_symbols",
            "arguments": {"query": "alpha_only_fn", "projects": ["a", "b"]}}),
    )
    .await;
    let result = &response["result"];
    let rendered = result["content"][0]["text"].as_str().unwrap();
    assert!(rendered.contains("alpha_only_fn") && !rendered.contains("beta_only_fn"));
    let receipts = result["_meta"]["symforge/project_evidence_set"]
        .as_array()
        .expect("one captured receipt per selected project, including B with no matches");
    assert_eq!(receipts.len(), 2);
    let after = [generation_for("a").await, generation_for("b").await];
    for (index, (project, root)) in [("a", repos._a.path()), ("b", repos._b.path())]
        .into_iter()
        .enumerate()
    {
        let receipt = receipts
            .iter()
            .find(|r| r["project_name"] == project)
            .unwrap();
        let actual = Path::new(receipt["canonical_root"].as_str().unwrap());
        assert_eq!(actual.canonicalize().unwrap(), root.canonicalize().unwrap());
        let generation = receipt["generation"].as_u64().unwrap();
        assert!(
            (before[index]..=after[index]).contains(&generation),
            "{receipt}"
        );
        assert_eq!(receipt["index_files"], 1);
        assert_eq!(receipt["freshness"]["state"], "snapshot_only");
    }
    let (bad_argument, is_error) = call(
        url,
        "search_symbols",
        serde_json::json!({"query": "only_fn", "projects": ["*"], "no_such_argument": 1}),
    )
    .await;
    assert!(
        is_error,
        "an unknown argument is refused on fan-out too: {bad_argument}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn aliases_match_case_insensitively() {
    let repos = two_repos().await;
    let (text, is_error) = call(
        &repos.served.url,
        "search_symbols",
        serde_json::json!({"query": "beta_only_fn", "project": "B"}),
    )
    .await;
    assert!(!is_error && text.contains("beta_only_fn"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn prompts_are_refused_on_several_repositories() {
    let repos = two_repos().await;
    let url = &repos.served.url;
    let listed = rpc(url, "prompts/list", serde_json::json!({})).await;
    assert_eq!(
        listed["result"]["prompts"],
        serde_json::json!([]),
        "{listed}"
    );
    let got = rpc(
        url,
        "prompts/get",
        serde_json::json!({"name": "symforge-review", "arguments": {}}),
    )
    .await;
    let message = got["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("prompts/get must be refused: {got}"));
    assert!(message.contains("a, b"), "{message}");
}

fn git(dir: &Path, args: &[&str]) {
    let status = symforge::process_util::hidden_command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?} failed");
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_reroute_only_into_listed_worktrees() {
    let base = tempfile::TempDir::new().expect("base");
    let main = base.path().join("main");
    std::fs::create_dir(&main).expect("repo main");
    std::fs::write(main.join("alpha.rs"), "pub fn alpha_only_fn() {}\n").expect("seed");
    git(&main, &["init", "-q"]);
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "seed"]);
    let listed = base.path().join("listed");
    let unlisted = base.path().join("unlisted");
    for (worktree, branch) in [(&listed, "listed"), (&unlisted, "unlisted")] {
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                &worktree.display().to_string(),
            ],
        );
    }
    let served = start(args(vec![spec("main", &main), spec("wt", &listed)], false)).await;
    let edit = |working_directory: &Path| {
        serde_json::json!({
            "project": "main",
            "path": "alpha.rs",
            "name": "alpha_only_fn",
            "old_text": "{}",
            "new_text": "{ /* edited */ }",
            "working_directory": working_directory.display().to_string(),
        })
    };

    let before = std::fs::read(unlisted.join("alpha.rs")).expect("unlisted file");
    let (text, is_error) = call(&served.url, "edit_within_symbol", edit(&unlisted)).await;
    assert!(is_error, "an unlisted worktree must be refused: {text}");
    assert!(
        text.contains("TargetPathRefused")
            && text.contains("the operator listed (main, wt); omit working_directory"),
        "{text}"
    );
    let after = std::fs::read(unlisted.join("alpha.rs")).expect("unlisted file");
    assert_eq!(after, before, "the unlisted worktree is unchanged");

    let (text, is_error) = call(&served.url, "edit_within_symbol", edit(&listed)).await;
    assert!(!is_error, "a listed worktree is a permitted target: {text}");
    let written = std::fs::read_to_string(listed.join("alpha.rs")).expect("listed file");
    assert!(written.contains("/* edited */"), "{written}");
}

#[tokio::test(flavor = "multi_thread")]
async fn server_view_checks_its_arguments() {
    let repos = two_repos().await;
    let url = &repos.served.url;

    let response = rpc(
        url,
        "tools/call",
        serde_json::json!({"name": "status", "arguments": {}}),
    )
    .await;
    assert_eq!(
        response["result"]["_meta"]["symforge/result_status"]["outcome_class"],
        serde_json::json!("found"),
        "{response}"
    );
    let (reset, is_error) = call(
        url,
        "status",
        serde_json::json!({"reset_calibration": true}),
    )
    .await;
    assert!(
        is_error && reset.contains("'reset_calibration'") && reset.contains("pass project"),
        "{reset}"
    );
    let (unknown, is_error) = call(url, "health", serde_json::json!({"no_such_argument": 1})).await;
    assert!(is_error, "an unknown argument is refused: {unknown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn listed_resources_name_their_repository() {
    let repos = two_repos().await;
    let url = &repos.served.url;
    let listed = rpc(url, "resources/list", serde_json::json!({})).await;
    let uris: Vec<&str> = listed["result"]["resources"]
        .as_array()
        .unwrap_or_else(|| panic!("{listed}"))
        .iter()
        .filter_map(|resource| resource["uri"].as_str())
        .collect();
    for uri in [
        "symforge://repo/map?project=a",
        "symforge://repo/map?project=b",
    ] {
        assert!(uris.contains(&uri), "{uri} missing from {uris:?}");
    }
    assert!(
        !uris.contains(&"symforge://repo/map"),
        "no bare repository URI: {uris:?}"
    );
    let read = rpc(
        url,
        "resources/read",
        serde_json::json!({"uri": "symforge://repo/map?project=a"}),
    )
    .await;
    assert!(read["result"]["contents"][0]["text"].is_string(), "{read}");

    let templates = rpc(url, "resources/templates/list", serde_json::json!({})).await;
    let all_take_project = templates["result"]["resourceTemplates"]
        .as_array()
        .unwrap_or_else(|| panic!("{templates}"))
        .iter()
        .all(|template| {
            template["uriTemplate"]
                .as_str()
                .is_some_and(|text| text.ends_with("project={project}"))
        });
    assert!(all_take_project, "{templates}");
}

#[tokio::test(flavor = "multi_thread")]
async fn status_and_health_name_the_served_repositories() {
    let repos = two_repos().await;
    let url = &repos.served.url;

    for tool in ["status", "health", "health_compact"] {
        let (view, is_error) = call(url, tool, serde_json::json!({})).await;
        assert!(!is_error, "{tool}: {view}");
        assert!(
            view.contains("name=a ") && view.contains("name=b "),
            "{tool}: {view}"
        );
        assert!(
            view.contains("index=ready") && view.contains("watcher="),
            "{tool}: {view}"
        );
        assert!(view.contains("Pass project=ALIAS"), "{tool}: {view}");
    }

    let (health, is_error) = call(url, "health", serde_json::json!({"project": "b"})).await;
    assert!(!is_error, "{health}");
    assert!(health.contains("Watcher:"), "{health}");
}

/// `batch_edit` structural mode routes by `project` like every edit: the
/// rewrite lands in the selected repository only.
#[tokio::test(flavor = "multi_thread")]
async fn structural_rewrite_routes_by_project() {
    let a = fixture_repo("alpha.rs", "alpha_only_fn");
    let b = fixture_repo("beta.rs", "beta_only_fn");
    let served = start(args(vec![spec("a", a.path()), spec("b", b.path())], false)).await;
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let (text, _) = call(
            &served.url,
            "search_symbols",
            serde_json::json!({"query": "beta_only_fn", "project": "b"}),
        )
        .await;
        if text.contains("beta.rs") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "b never indexed: {text}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (text, is_error) = call(
        &served.url,
        "batch_edit",
        serde_json::json!({
            "project": "b",
            "rewrite": {"pattern": "pub fn $N() {}", "template": "pub fn $N() { () }"}
        }),
    )
    .await;
    assert!(!is_error, "{text}");
    assert_eq!(
        std::fs::read_to_string(b.path().join("beta.rs")).unwrap(),
        "pub fn beta_only_fn() { () }\n"
    );
    assert_eq!(
        std::fs::read_to_string(a.path().join("alpha.rs")).unwrap(),
        "pub fn alpha_only_fn() {}\n",
        "the other repository is untouched"
    );
}

/// A second `symforge serve` process on the same repository.
struct OtherProcess(std::process::Child);

impl Drop for OtherProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn start_other_process(project: &str) -> (OtherProcess, String) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|socket| socket.local_addr())
        .expect("free port")
        .port();
    let address = format!("127.0.0.1:{port}");
    let child = symforge::process_util::hidden_command(env!("CARGO_BIN_EXE_symforge"))
        .args(["serve", "--listen", &address, "--project", project])
        .env("SYMFORGE_SURFACE", "full")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn symforge serve");
    let child = OtherProcess(child);
    let started = std::time::Instant::now();
    while tokio::net::TcpStream::connect(&address).await.is_err() {
        assert!(started.elapsed() < WAIT, "the second server never listened");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (child, format!("http://{address}/mcp"))
}

/// #1156: two clients edit two functions of one file at the same moment. On one
/// server both edits land. Across two processes one may be refused, but an edit
/// that is reported as written is in the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_edits_of_one_file_lose_nothing_that_was_reported_as_written() {
    let repo = tempfile::TempDir::new().expect("repo");
    std::fs::create_dir(repo.path().join(".git")).expect("plant .git");
    let file = repo.path().join("pair.rs");
    std::fs::write(
        &file,
        "pub fn left() -> u32 { 0 }\n\npub fn right() -> u32 { 0 }\n",
    )
    .expect("seed");
    let project = spec("pair", repo.path());
    let served = start(args(vec![project.clone()], false)).await;
    let mut other = None;

    let edit = |url: String, name: &'static str, value: u32| async move {
        let body = format!("pub fn {name}() -> u32 {{ {value} }}");
        let arguments = serde_json::json!({"path": "pair.rs", "name": name, "new_body": body});
        let (text, refused) = call(&url, "replace_symbol_body", arguments).await;
        (body, text, refused)
    };
    for value in 1..=60 {
        // The second process starts after the one-server rounds, so none of
        // its writes can get one of those refused.
        let one_server = value <= 30;
        if !one_server && other.is_none() {
            other = Some(start_other_process(&project).await);
        }
        let right_url = other.as_ref().map_or(&served.url, |(_, url)| url);
        let answers = tokio::join!(
            edit(served.url.clone(), "left", value),
            edit(right_url.clone(), "right", value)
        );
        let on_disk = std::fs::read_to_string(&file).expect("read");
        for name in ["left", "right"] {
            let copies = on_disk.matches(&format!("fn {name}(")).count();
            assert_eq!(copies, 1, "round {value}: {on_disk}");
        }
        let answers = [answers.0, answers.1];
        for (body, text, refused) in &answers {
            assert!(!(one_server && *refused), "round {value} refused: {text}");
            assert!(
                *refused || on_disk.contains(body.as_str()),
                "round {value} lost `{body}`, reported as written:\n{text}\non disk:\n{on_disk}"
            );
        }
        assert!(
            answers.iter().any(|(_, _, refused)| !refused),
            "round {value}: both refused: {answers:?}"
        );
    }
}

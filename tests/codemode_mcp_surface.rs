//! Feature 037 Slice 3: MCP `SYMFORGE_SURFACE=code`, `serve --surface code`,
//! `init --code-skill`, byte budget <= 4800 B, dispatch gating, and e2e chains.

#![cfg(feature = "server")]

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::daemon::{connect_existing_session_at, spawn_daemon_at};
use symforge::domain::ControlStateDir;
use symforge::live_index::LiveIndex;
use symforge::protocol::SymForgeServer;
use symforge::protocol::surface_probe::{
    CODE_SURFACE_INSTRUCTIONS, SERVER_INSTRUCTIONS_MAX_BYTES, SurfaceProfile, advertised_tools,
    enforce_compact_surface, list_tools_schema_bytes, server_instructions,
    surface_profile_from_env,
};
use symforge::stel::{CODE_SURFACE_TOOL_COUNT, CODE_TOOL_NAMES, code_surface_list_schema_bytes};
use symforge::watcher::WatcherInfo;

use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};

struct McpTestClient {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
    server: tokio::task::JoinHandle<()>,
    next_id: u64,
}

impl McpTestClient {
    async fn connect(server: SymForgeServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(async move {
            let service = rmcp::serve_server(server, server_io).await.unwrap();
            service.waiting().await.unwrap();
        });
        let (reader, writer) = tokio::io::split(client_io);
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            server,
            next_id: 1,
        };
        assert!(
            client
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": "2025-11-25", "capabilities": {},
                        "clientInfo": {"name": "fixture", "version": "0.1.0"},
                    })
                )
                .await
                .is_object()
        );
        client
            .write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        client
    }

    async fn write(&mut self, request: Value) {
        self.writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let line = tokio::time::timeout(std::time::Duration::from_secs(30), self.lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id);
        assert!(response["error"].is_null(), "MCP request {method} failed");
        response["result"].clone()
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
            .await
    }

    async fn close(mut self) {
        self.writer.shutdown().await.unwrap();
        drop(self.writer);
        drop(self.lines);
        self.server.await.unwrap();
    }
}

fn build_server_fixture() -> (TempDir, SymForgeServer) {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/math.rs"),
        r#"pub fn add_pair(a: i32, b: i32) -> i32 {
    a + b
}

pub fn sum_triple(x: i32, y: i32, z: i32) -> i32 {
    add_pair(add_pair(x, y), z)
}
"#,
    )
    .expect("write src/math.rs");

    let canonical = root.canonicalize().expect("canon");
    let shared = LiveIndex::load(&canonical).expect("load index");
    let server = SymForgeServer::new(
        shared,
        "code-surface-test".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(canonical),
        None,
    );
    (dir, server)
}

fn first_text_block(res: &rmcp::model::CallToolResult) -> &str {
    res.content
        .iter()
        .find_map(|c| match c {
            rmcp::model::ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .expect("expected text content block")
}

fn code_execute_meta(res: &rmcp::model::CallToolResult) -> &Value {
    res.meta
        .as_ref()
        .and_then(|m| m.0.get("symforge/code_execute"))
        .expect("code_execute counters in _meta")
}

#[tokio::test]
async fn ledger_mcp_7_first_code_search_explains_all_three_workflows() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let (_dir, server) = build_server_fixture();
    for args in [json!({}), json!({"query": "search_symbols"})] {
        let result = server
            .dispatch_tool_result_for_tests("code_search", args)
            .await
            .unwrap();
        let text = first_text_block(&result);
        let summary = text
            .split_once("\n\n")
            .expect("workflow introduction before stubs")
            .0;
        assert!(summary.chars().count() < 600);
        assert!(summary.lines().all(|line| line.starts_with("# ")));
        for expected in [
            "code-mode",
            "safe-refactor",
            "triage-debug",
            "code_execute",
            "symforge_edit",
            "diff_symbols",
        ] {
            assert!(
                summary.contains(expected),
                "code_search workflow missing {expected}"
            );
        }
        assert!(text.contains("def search_symbols("));
    }
    for query in ["index", "reindex", "refresh"] {
        let result = server
            .dispatch_tool_result_for_tests("code_search", json!({"query": query, "limit": 1}))
            .await
            .unwrap();
        let text = first_text_block(&result);
        assert!(!text.contains("No Code Mode stub matched"), "{text}");
        for hint in [
            "def index_folder(",
            "add=True",
            "without project",
            "project_id",
        ] {
            assert!(text.contains(hint), "{query} missing {hint} in {text}");
        }
    }
}

async fn code_execute_text(server: &SymForgeServer, code: &str) -> String {
    let res = server
        .dispatch_tool_result_for_tests("code_execute", json!({"code": code}))
        .await
        .expect("code_execute");
    assert_ne!(res.is_error, Some(true), "{}", first_text_block(&res));
    first_text_block(&res).to_owned()
}

fn lean_value_before_receipts(text: &str) -> &str {
    text.split_once("\n\nSource receipts")
        .expect("source receipt section after the lean value")
        .0
}

#[tokio::test]
async fn code_execute_renders_search_references_and_symbol_reads_as_lean_text() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (_dir, server) = build_server_fixture();

    assert_eq!(
        lean_value_before_receipts(
            &code_execute_text(&server, r#"search_symbols(query="add_pair")"#).await
        ),
        "end_line\tkind\tname\tstart_line\ttier\n@ src/math.rs\n3\tfn\tadd_pair\t1\texact"
    );
    assert_eq!(
        lean_value_before_receipts(
            &code_execute_text(&server, r#"find_references(name="add_pair")"#).await
        ),
        "caller_kind\tenclosing_line\tenclosing_symbol\tline\ttext\n@ src/math.rs\nfn\t5\tsum_triple\t6\t    add_pair(add_pair(x, y), z)\nfn\t5\tsum_triple\t6\t    add_pair(add_pair(x, y), z)"
    );
    assert_eq!(
        lean_value_before_receipts(
            &code_execute_text(
                &server,
                r#"get_symbol(path="src/math.rs", name="add_pair")"#
            )
            .await
        ),
        "@ end_line=3\tkind=fn\tname=add_pair\tpath=src/math.rs\tstart_line=1\tsymbol_line=1\nsource:\npub fn add_pair(a: i32, b: i32) -> i32 {\n    a + b\n}"
    );
    assert_eq!(
        lean_value_before_receipts(
            &code_execute_text(&server, r#"find_references(name="add_pair", context=1)"#).await
        ),
        "@ caller_kind=fn\tenclosing_line=5\tenclosing_symbol=sum_triple\tline=6\tpath=src/math.rs\ttext=    add_pair(add_pair(x, y), z)\ncontext:\n5: pub fn sum_triple(x: i32, y: i32, z: i32) -> i32 {\n6:     add_pair(add_pair(x, y), z)\n7: }\n@ caller_kind=fn\tenclosing_line=5\tenclosing_symbol=sum_triple\tline=6\tpath=src/math.rs\ttext=    add_pair(add_pair(x, y), z)\ncontext:\n5: pub fn sum_triple(x: i32, y: i32, z: i32) -> i32 {\n6:     add_pair(add_pair(x, y), z)\n7: }"
    );
    assert_eq!(
        code_execute_text(&server, "print(\"hi\")\n\"done\"").await,
        "done\nstdout:\nhi\n"
    );
}

const BARE_COUNT_SCRIPT: &str = r#"len(find_references(name="add_pair", max_per_file=1))"#;

fn assert_bare_count_keeps_notice(text: &str) {
    let (value, notices) = text
        .split_once("\n\nHost-call completeness: ")
        .unwrap_or_else(|| panic!("missing completeness suffix: {text}"));
    assert_eq!(
        value.split_once("\n\n").map_or(value, |(value, _)| value),
        "1"
    );
    let notices: Value = serde_json::from_str(notices).expect("notices json");
    assert_eq!(notices["notices"][0]["op"], "find_references");
    assert_eq!(notices["notices"][0]["omitted_rows"], 1);
    assert!(notices.get("withheld_files_meaning").is_none(), "{text}");
}

#[tokio::test]
async fn code_execute_lean_text_explains_withheld_files_when_it_reports_them() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/math.rs"),
        "pub fn add_pair(a: i32, b: i32) -> i32 { a + b }\n",
    )
    .expect("write math");
    std::fs::File::create(root.join("src/held.rs"))
        .expect("create held")
        .set_len(4 * 1024 * 1024 + 1)
        .expect("size held past the indexing limit");
    let canonical = root.canonicalize().expect("canon");
    let server = SymForgeServer::new(
        LiveIndex::load(&canonical).expect("load index"),
        "code-surface-withheld-test".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(canonical),
        None,
    );
    let text = code_execute_text(&server, r#"len(find_references(name="add_pair"))"#).await;
    let (_, notices) = text
        .split_once("\n\nHost-call completeness: ")
        .unwrap_or_else(|| panic!("missing completeness suffix: {text}"));
    let notices: Value = serde_json::from_str(notices).expect("notices json");
    assert_eq!(notices["notices"][0]["withheld_files"], 1, "{text}");
    assert!(
        notices["withheld_files_meaning"]
            .as_str()
            .is_some_and(|m| m.contains("had no searchable text")
                && m.contains("may or may not contain matches")),
        "{text}"
    );
}

fn withheld_listing_server() -> (TempDir, SymForgeServer) {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::create_dir_all(root.join("lib")).expect("mkdir lib");
    std::fs::write(
        root.join("src/math.rs"),
        "pub fn add_pair(a: i32, b: i32) -> i32 { a + b }\npub fn twice(a: i32) -> i32 { add_pair(a, a) }\n",
    )
    .expect("write math");
    let paths = std::iter::once("lib/held.rs".to_owned())
        .chain((0..11).map(|i| format!("src/held_{i:02}.rs")));
    for path in paths {
        std::fs::File::create(root.join(path))
            .expect("create held")
            .set_len(4 * 1024 * 1024 + 1)
            .expect("size held past the indexing limit");
    }
    let canonical = root.canonicalize().expect("canon");
    let server = SymForgeServer::new(
        LiveIndex::load(&canonical).expect("load index"),
        "code-surface-withheld-listing-test".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(canonical),
        None,
    );
    (dir, server)
}

const WITHHELD_LISTING_SCRIPT: &str = "a = search_text(query=\"add_pair\", path_prefix=\"lib\")\nb = find_references(name=\"add_pair\")\nlen(a) + len(b)";

async fn withheld_listing_tail(server: &SymForgeServer) -> (Value, Value) {
    withheld_script_tail(server, WITHHELD_LISTING_SCRIPT).await
}

async fn withheld_script_tail(server: &SymForgeServer, script: &str) -> (Value, Value) {
    let res = server
        .dispatch_tool_result_for_tests("code_execute", json!({"code": script}))
        .await
        .expect("code_execute");
    let text = first_text_block(&res).to_owned();
    assert_ne!(res.is_error, Some(true), "{text}");
    let (_, tail) = text
        .split_once("\n\nHost-call completeness: ")
        .unwrap_or_else(|| panic!("missing completeness suffix: {text}"));
    let tail: Value = serde_json::from_str(tail).expect("notices json");
    (tail, code_execute_meta(&res).clone())
}

#[tokio::test]
async fn code_execute_notices_list_in_scope_withheld_files_and_mirror_them_in_meta() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (_dir, server) = withheld_listing_server();
    let (tail, meta) = {
        let _surface = stel_surface_env::set_symforge_surface("code");
        withheld_listing_tail(&server).await
    };
    let notices = &tail["notices"];
    let search = &notices[0];
    assert_eq!(search["op"], "search_text", "{tail}");
    assert_eq!(search["withheld_files"], 1, "{tail}");
    assert_eq!(
        search["withheld_listed"],
        json!([{
            "path": "lib/held.rs",
            "reason": "oversized",
            "rule_ids": [],
        }]),
        "{tail}"
    );
    let refs = &notices[1];
    assert_eq!(refs["op"], "find_references", "{tail}");
    assert_eq!(refs["withheld_files"], 12, "{tail}");
    let listed: Vec<&str> = refs["withheld_listed"]
        .as_array()
        .unwrap_or_else(|| panic!("find_references lists withheld files: {tail}"))
        .iter()
        .map(|entry| entry["path"].as_str().expect("listed path"))
        .collect();
    assert_eq!(
        listed,
        expected_second_listing(),
        "lib/held.rs was listed by the first notice: {tail}"
    );
    for entry in refs["withheld_listed"].as_array().expect("listed metadata") {
        assert_eq!(entry["reason"], "oversized", "{tail}");
        assert_eq!(entry["rule_ids"], json!([]), "{tail}");
    }
    let all_listed: BTreeSet<&str> = std::iter::once("lib/held.rs")
        .chain(listed.iter().copied())
        .collect();
    assert_eq!(all_listed.len(), 10, "execution-wide path cap: {tail}");
    assert_eq!(
        listed.len(),
        9,
        "remaining paths after the first notice: {tail}"
    );
    assert_eq!(meta["notices"], tail["notices"], "{meta}");
    let meaning = tail["withheld_files_meaning"]
        .as_str()
        .unwrap_or_else(|| panic!("meaning present: {tail}"));
    for phrase in ["had no searchable text", "may or may not contain matches"] {
        assert!(
            meaning.contains(phrase),
            "meaning lacks {phrase:?}: {meaning}"
        );
    }
    assert!(
        !meaning.contains("secret_remediate"),
        "the code surface cannot call secret_remediate: {meaning}"
    );

    let (tail, _) = {
        let _surface = stel_surface_env::set_symforge_surface("full");
        withheld_listing_tail(&server).await
    };
    assert_eq!(tail["withheld_files_meaning"], meaning);

    let (tail, _) = {
        let _surface = stel_surface_env::set_symforge_surface("full");
        symforge::protocol::surface_probe::with_connection_surface(
            Some(SurfaceProfile::Code),
            withheld_listing_tail(&server),
        )
        .await
    };
    assert_eq!(tail["withheld_files_meaning"], meaning);
}

fn expected_second_listing() -> Vec<String> {
    (0..9).map(|i| format!("src/held_{i:02}.rs")).collect()
}

#[tokio::test]
async fn daemon_proxied_code_execute_fills_the_listing_with_files_not_yet_named() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (dir, _local) = withheld_listing_server();
    let daemon_home = TempDir::new().expect("daemon home");
    let control_state = ControlStateDir::new(daemon_home.path().to_path_buf());
    let loopback = std::net::Ipv4Addr::LOCALHOST.to_string();
    let daemon = spawn_daemon_at(&loopback, &control_state)
        .await
        .expect("spawn isolated daemon");
    let session = connect_existing_session_at(
        dir.path(),
        "mcp-code-withheld-listing-test",
        Some(std::process::id()),
        &control_state,
    )
    .await
    .expect("connect daemon session")
    .expect("daemon session available");
    let server = SymForgeServer::new_daemon_proxy(session.clone());
    let res = symforge::protocol::result_status::with_project_evidence_scope(
        None,
        server.dispatch_tool_result_for_tests(
            "code_execute",
            json!({"code": WITHHELD_LISTING_SCRIPT}),
        ),
    )
    .await
    .expect("code_execute over daemon");
    let text = first_text_block(&res).to_owned();
    let status_res = server
        .dispatch_tool_result_for_tests("status", json!({}))
        .await
        .expect("status after code_execute");
    let status_text = first_text_block(&status_res).to_owned();
    let _ = session.close().await;
    let _ = daemon.shutdown_tx.send(());
    assert_ne!(res.is_error, Some(true), "{text}");
    assert!(
        !status_text.contains("daemon_degraded_local_fallback"),
        "the daemon must answer, not the local fallback: {status_text}"
    );
    let evidence = res
        .meta
        .as_ref()
        .and_then(|meta| meta.0.get("symforge/project_evidence"))
        .unwrap_or_else(|| panic!("daemon project evidence attached: {text}"));
    assert!(
        evidence
            .get("project_id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.starts_with("project-v1-")),
        "expected a daemon project_id receipt: {evidence}"
    );
    let (_, tail) = text
        .split_once("\n\nHost-call completeness: ")
        .unwrap_or_else(|| panic!("missing completeness suffix: {text}"));
    let tail: Value = serde_json::from_str(tail).expect("notices json");
    let refs = &tail["notices"][1];
    assert_eq!(refs["withheld_files"], 12, "{tail}");
    let listed: Vec<&str> = refs["withheld_listed"]
        .as_array()
        .unwrap_or_else(|| panic!("find_references lists withheld files: {tail}"))
        .iter()
        .map(|entry| entry["path"].as_str().expect("listed path"))
        .collect();
    assert_eq!(listed, expected_second_listing(), "{tail}");
}

#[tokio::test]
async fn code_execute_lists_each_withheld_file_once_per_execution() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (_dir, server) = withheld_listing_server();
    let (tail, meta) = {
        let _surface = stel_surface_env::set_symforge_surface("code");
        withheld_script_tail(
            &server,
            "a = search_text(query=\"add_pair\", path_prefix=\"lib\")
b = search_text(query=\"add_pair\", path_prefix=\"lib\")
len(a) + len(b)",
        )
        .await
    };
    let notices = &tail["notices"];
    assert_eq!(notices[0]["withheld_files"], 1, "{tail}");
    assert_eq!(
        notices[0]["withheld_listed"][0]["path"], "lib/held.rs",
        "{tail}"
    );
    assert_eq!(notices[0]["more_calls"], 1, "{tail}");
    assert_eq!(
        notices.as_array().map(Vec::len),
        Some(1),
        "the repeated call folds into the notice that listed lib/held.rs: {tail}"
    );
    assert_eq!(meta["notices"], tail["notices"], "{meta}");
}

#[tokio::test]
async fn code_execute_caps_disjoint_and_repeated_withheld_paths_across_calls() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (_dir, server) = withheld_listing_server();
    let (tail, _) = {
        let _surface = stel_surface_env::set_symforge_surface("code");
        withheld_script_tail(
            &server,
            "a = search_text(query=\"add_pair\", path_prefix=\"lib\")\nb = find_references(name=\"add_pair\")\nc = find_references(name=\"add_pair\")\nlen(a) + len(b) + len(c)",
        )
        .await
    };
    let notices = tail["notices"].as_array().expect("notices");
    assert_eq!(notices.len(), 2, "both scopes are reported: {tail}");
    assert_eq!(notices[0]["withheld_files"], 1, "{tail}");
    assert_eq!(notices[1]["more_calls"], 1, "{tail}");
    let listed: Vec<&str> = notices
        .iter()
        .flat_map(|notice| notice["withheld_listed"].as_array().into_iter().flatten())
        .map(|entry| entry["path"].as_str().expect("listed path"))
        .collect();
    assert!(
        notices
            .iter()
            .skip(1)
            .all(|notice| notice["withheld_files"] == 12),
        "each find_references notice retains its scope count: {tail}"
    );
    let all: BTreeSet<&str> = listed.iter().copied().collect();
    assert_eq!(listed.len(), 10, "execution-wide listed path cap: {tail}");
    assert_eq!(
        all.len(),
        10,
        "one execution-wide cap, no duplicate paths: {tail}"
    );
    assert!(
        listed.contains(&"lib/held.rs"),
        "first scope remains listed: {tail}"
    );
    assert_eq!(
        listed
            .iter()
            .filter(|path| path.starts_with("src/held_"))
            .count(),
        9,
        "remaining cap is shared by the second and repeated scope: {tail}"
    );
}

#[test]
fn code_runner_caps_examples_from_backends_with_per_call_budgets() {
    use symforge::codemode::{
        CodeBackendError, CodeModeRunner, CodeReadBackend, CodeReadCompleteness, CodeReadOp,
        CodeReadResult, WithheldFileEntry, WithheldReason,
    };

    struct PerCallBudget;

    impl CodeReadBackend for PerCallBudget {
        fn execute_op(
            &self,
            _op: CodeReadOp,
            _kwargs: serde_json::Map<String, Value>,
        ) -> Result<Value, CodeBackendError> {
            Ok(json!([]))
        }

        fn execute_op_with_completeness(
            &self,
            op: CodeReadOp,
            kwargs: serde_json::Map<String, Value>,
            _already_listed: &BTreeSet<String>,
        ) -> Result<CodeReadResult, CodeBackendError> {
            let prefix = kwargs["query"].as_str().unwrap();
            let withheld_files = if prefix == "first" { 1 } else { 12 };
            let withheld_listed = (0..withheld_files.min(10))
                .map(|n| WithheldFileEntry {
                    path: format!("{prefix}/{n}.rs"),
                    reason: WithheldReason::Oversized,
                    rule_ids: Vec::new(),
                })
                .collect();
            Ok(CodeReadResult {
                completeness: CodeReadCompleteness {
                    withheld_files,
                    withheld_listed,
                    ..CodeReadCompleteness::default()
                },
                value: self.execute_op(op, kwargs)?,
                withheld: Vec::new(),
                notes: Vec::new(),
                receipt: Default::default(),
            })
        }
    }

    let result = CodeModeRunner::default().execute(
        "search_text(query='first')\nsearch_text(query='second')",
        &PerCallBudget,
    );
    let reported: Vec<_> = result
        .notices
        .iter()
        .map(|notice| {
            (
                notice.completeness.withheld_files,
                notice.completeness.withheld_listed.len(),
            )
        })
        .collect();
    assert_eq!(reported, [(1, 1), (12, 9)]);
}

#[tokio::test]
async fn code_execute_lean_text_keeps_completeness_notices_for_a_bare_count() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (_dir, server) = build_server_fixture();
    assert_bare_count_keeps_notice(&code_execute_text(&server, BARE_COUNT_SCRIPT).await);
}

#[tokio::test]
async fn daemon_proxied_code_execute_keeps_completeness_notices_for_a_bare_count() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (dir, _local) = build_server_fixture();
    let daemon_home = TempDir::new().expect("daemon home");
    let control_state = ControlStateDir::new(daemon_home.path().to_path_buf());
    let loopback = std::net::Ipv4Addr::LOCALHOST.to_string();
    let daemon = spawn_daemon_at(&loopback, &control_state)
        .await
        .expect("spawn isolated daemon");
    let session = connect_existing_session_at(
        dir.path(),
        "mcp-code-notice-test",
        Some(std::process::id()),
        &control_state,
    )
    .await
    .expect("connect daemon session")
    .expect("daemon session available");
    let server = SymForgeServer::new_daemon_proxy(session.clone());
    let code = r#"
a = find_references(name="add_pair", max_per_file=1)
missing = file_content(path="src/batch1_missing.rs")
len(a)
"#;
    let res = symforge::protocol::result_status::with_project_evidence_scope(
        None,
        server.dispatch_tool_result_for_tests("code_execute", json!({"code": code})),
    )
    .await
    .expect("code_execute over daemon");
    let text = first_text_block(&res).to_owned();
    let _ = session.close().await;
    let _ = daemon.shutdown_tx.send(());
    assert_ne!(res.is_error, Some(true), "{text}");
    assert_bare_count_keeps_notice(&text);
    let meta = code_execute_meta(&res);
    let receipts = meta["receipts"]
        .as_array()
        .expect("ordinal source receipts");
    assert_eq!(receipts.len(), 2);
    let root = dir.path().canonicalize().unwrap();
    let mut generation = None;
    for (i, op) in ["find_references", "file_content"].into_iter().enumerate() {
        let entry = &receipts[i];
        assert_eq!(entry["call"], i + 1);
        assert_eq!(entry["op"], op);
        let source = &entry["project"];
        assert_eq!(
            std::path::Path::new(source["canonical_root"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            root,
        );
        let observed = source["generation"].as_u64().unwrap();
        assert!(observed > 0);
        assert_eq!(*generation.get_or_insert(observed), observed);
        assert!(
            text.lines().any(|line| {
                line.contains(&format!("Receipt #{}", i + 1))
                    && line.contains(&format!("generation={observed}"))
            }),
            "{text}"
        );
    }
}

#[tokio::test]
async fn code_execute_json_opt_out_restores_the_full_outcome_text() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _json = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let (_dir, server) = build_server_fixture();

    let res = server
        .dispatch_tool_result_for_tests(
            "code_execute",
            json!({"code": r#"len(search_symbols(query="add_pair"))"#}),
        )
        .await
        .expect("code_execute");
    let parsed: Value = serde_json::from_str(first_text_block(&res)).expect("json result");
    assert_eq!(parsed["status"], "ok");
    assert_eq!(parsed["value"], 1);
    assert_eq!(parsed["calls"], 1);
    assert_eq!(parsed["stdout"], "");
    assert_eq!(code_execute_meta(&res)["calls"], 1);

    let res = server
        .dispatch_tool_result_for_tests(
            "code_execute",
            json!({"code": r#"search_symbols(query="add_pair")"#}),
        )
        .await
        .expect("code_execute");
    let text = first_text_block(&res);
    assert!(
        text.contains('\n'),
        "json output must be pretty-printed: {text}"
    );
    assert!(
        text.lines().all(|line| line.len() < 768),
        "every pretty-printed JSON line must stay under OMP's 768-byte OutputSink clamp: {text}"
    );
    let parsed: Value = serde_json::from_str(text).expect("pretty json result");
    assert_eq!(parsed["status"], "ok");
    assert_eq!(parsed["value"][0]["name"], "add_pair");
}

const OVER_CAP_ROWS_SCRIPT: &str =
    "[{'kind': 'fn', 'name': 'n' + str(i), 'path': 'src/x.rs'} for i in range(1000)]";

fn over_cap_rows_lean_text() -> String {
    let rows: Vec<String> = (0..1000).map(|i| format!("fn\tn{i}")).collect();
    format!("kind\tname\n@ src/x.rs\n{}", rows.join("\n"))
}

#[tokio::test]
async fn code_execute_inlines_lean_text_when_only_the_json_form_is_over_the_cap() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (_dir, server) = build_server_fixture();

    let res = server
        .dispatch_tool_result_for_tests("code_execute", json!({"code": OVER_CAP_ROWS_SCRIPT}))
        .await
        .expect("code_execute");
    assert_eq!(first_text_block(&res), over_cap_rows_lean_text());
    assert!(
        code_execute_meta(&res)["output_bytes"].as_u64().unwrap()
            > symforge::codemode::DEFAULT_MAX_OUTPUT_CHARS as u64
    );

    let _json = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let res = server
        .dispatch_tool_result_for_tests("code_execute", json!({"code": OVER_CAP_ROWS_SCRIPT}))
        .await
        .expect("code_execute");
    let parsed: Value = serde_json::from_str(first_text_block(&res)).expect("json result");
    assert_eq!(parsed["truncated"], true);
    let rows = parsed["value"].as_array().expect("whole-row list");
    assert!(!rows.is_empty() && rows.len() < 1000, "{}", rows.len());
    assert_eq!(
        rows[0],
        json!({"kind": "fn", "name": "n0", "path": "src/x.rs"})
    );
    let notes = parsed["notes"].as_array().expect("notes");
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].as_str().unwrap().starts_with(&format!(
            "value cut to fit 32000 chars: {} of 1000 rows shown",
            rows.len()
        )),
        "{notes:?}"
    );
}

#[tokio::test]
async fn over_cap_lean_text_has_no_preview_json_or_spill_path() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (_dir, server) = build_server_fixture();
    let script = "[{'kind': 'fn', 'name': 'symbol_number_' + str(i), 'line': i, 'path': 'src/x.rs'} for i in range(3000)]";
    let res = server
        .dispatch_tool_result_for_tests("code_execute", json!({"code": script}))
        .await
        .expect("code_execute");
    let text = first_text_block(&res);
    for absent in [
        "preview_json",
        "spill_path",
        "symforge-code-spill-",
        "_truncated",
    ] {
        assert!(!text.contains(absent), "{absent} in {text}");
    }
    let (body, notes) = text.split_once("\n\nNote: ").expect("cut note");
    assert_eq!(body.lines().nth(1), Some("@ src/x.rs"), "{body}");
    assert!(body.contains("symbol_number_0"), "{body}");
    assert!(
        notes.starts_with("value cut to fit 32000 chars: "),
        "{notes}"
    );
    assert!(notes.contains(" of 3000 rows shown"), "{notes}");
    let meta_notes = code_execute_meta(&res)["notes"]
        .as_array()
        .expect("meta notes");
    assert_eq!(meta_notes.len(), 1, "{meta_notes:?}");
}

#[tokio::test]
async fn code_execute_errors_render_lean_text_and_keep_json_on_request() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (_dir, server) = build_server_fixture();
    let res = server
        .dispatch_tool_result_for_tests("code_execute", json!({"code": "1/0"}))
        .await
        .expect("code_execute");
    assert!(
        first_text_block(&res).starts_with("Script stopped: ZeroDivisionError"),
        "{}",
        first_text_block(&res)
    );

    let _json = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let res = server
        .dispatch_tool_result_for_tests("code_execute", json!({"code": "1/0"}))
        .await
        .expect("code_execute");
    let parsed: Value = serde_json::from_str(first_text_block(&res)).expect("json error outcome");
    assert_eq!(parsed["status"], "error");
}

fn outcome_class(res: &rmcp::model::CallToolResult) -> &str {
    res.meta
        .as_ref()
        .and_then(|m| m.0.get("symforge/result_status"))
        .and_then(|status| status["outcome_class"].as_str())
        .expect("result status in _meta")
}

#[tokio::test]
async fn notes_follow_the_value_in_lean_text_and_mirror_in_meta() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (_dir, server) = build_server_fixture();
    let code = "hits = search_symbols(query='add_pair', limit=500)
missing = symbol_context(name='ghost_fn_xyz')
[h['name'] for h in hits]";
    let res = server
        .dispatch_tool_result_for_tests("code_execute", json!({"code": code}))
        .await
        .expect("code_execute");
    assert_ne!(res.is_error, Some(true), "{}", first_text_block(&res));
    assert_eq!(outcome_class(&res), "found");
    let text = first_text_block(&res);
    let body = text
        .split_once(
            "

Host-call completeness: ",
        )
        .map_or(text, |(body, _)| body);
    let (value, note_block) = body
        .split_once(
            "

",
        )
        .expect("notes after the value");
    assert_eq!(value, r#"["add_pair"]"#);
    let note_block = note_block
        .split_once("\n\nSource receipts")
        .map_or(note_block, |(notes, _)| notes);
    let lines: Vec<&str> = note_block.lines().collect();
    assert_eq!(
        lines,
        vec![
            r#"Note: call 1 search_symbols: "limit" = 500 is above its maximum of 100; 100 was used."#,
            "Note: call 2 symbol_context: not_found: Symbol 'ghost_fn_xyz' not found in index",
        ]
    );
    let meta_notes: Vec<String> =
        serde_json::from_value(code_execute_meta(&res)["notes"].clone()).expect("meta notes");
    let shown: Vec<String> = lines
        .iter()
        .map(|line| line.trim_start_matches("Note: ").to_owned())
        .collect();
    assert_eq!(meta_notes, shown);
}

#[tokio::test]
async fn all_calls_not_found_is_classed_not_found() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (_dir, server) = build_server_fixture();
    let res = server
        .dispatch_tool_result_for_tests(
            "code_execute",
            json!({"code": "symbol_context(name='ghost_fn_xyz')"}),
        )
        .await
        .expect("code_execute");
    assert_ne!(res.is_error, Some(true), "{}", first_text_block(&res));
    assert_eq!(outcome_class(&res), "not_found");
}

#[tokio::test]
async fn code_surface_advertises_four_tools_under_4800_bytes_and_gates_legacy_tools() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");

    assert_eq!(surface_profile_from_env(), SurfaceProfile::Code);

    let tools = advertised_tools();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names.as_slice(), CODE_TOOL_NAMES);
    assert_eq!(tools.len(), CODE_SURFACE_TOOL_COUNT);

    let (count, bytes) = code_surface_list_schema_bytes();
    let (probe_count, probe_bytes) = list_tools_schema_bytes(SurfaceProfile::Code);
    assert_eq!(count, 4);
    assert_eq!(probe_count, 4);
    assert_eq!(bytes, probe_bytes);
    assert!(
        bytes <= 4_800,
        "code surface tools/list JSON (with outputSchema) must be <= 4800 B (~1200 tokens); got {bytes} B"
    );
    // Instructions budget check
    let instr = server_instructions(SurfaceProfile::Code).expect("code instructions");
    assert_eq!(instr, CODE_SURFACE_INSTRUCTIONS);
    for hint in [
        "code_search(query=\"reindex\")",
        "add=True",
        "without project",
        "project_id",
        "no API fees",
    ] {
        assert!(instr.contains(hint), "missing {hint} in {instr}");
    }
    assert!(
        instr.len() <= SERVER_INSTRUCTIONS_MAX_BYTES,
        "CODE_SURFACE_INSTRUCTIONS must fit <= {} B, got {} B",
        SERVER_INSTRUCTIONS_MAX_BYTES,
        instr.len()
    );

    // Dispatch gate: advertised 4 pass, unlisted legacy tools and compact `symforge` fail.
    for allowed in CODE_TOOL_NAMES {
        assert!(
            enforce_compact_surface(allowed).is_ok(),
            "`{allowed}` must be callable on code surface"
        );
    }
    for blocked in ["search_text", "get_symbol", "index_folder", "symforge"] {
        let err = enforce_compact_surface(blocked)
            .expect_err("unlisted tool must be rejected on code surface");
        assert!(
            err.message.contains("code surface") && err.message.contains("code_execute"),
            "rejection must guide caller to code_execute; got: {}",
            err.message
        );
    }

    drop(_surface);
    let _full = stel_surface_env::set_symforge_surface("full");
    let full_names: BTreeSet<String> = advertised_tools()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    assert_eq!(
        full_names,
        CODE_TOOL_NAMES.into_iter().map(String::from).collect()
    );
}

#[tokio::test]
async fn code_surface_refusal_names_the_matching_code_function() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let refusal = |tool: &str| {
        enforce_compact_surface(tool)
            .expect_err("unlisted tool must be rejected on code surface")
            .message
            .to_string()
    };
    let read = refusal("get_symbol");
    assert!(
        read.contains("get_symbol(name=") && read.contains("code_execute"),
        "{read}"
    );
    let aliased = refusal("get_file_content");
    assert!(aliased.contains("file_content(path="), "{aliased}");
    let dependents = refusal("find_dependents");
    assert!(dependents.contains("find_dependents(path="), "{dependents}");
    let edit = refusal("replace_symbol_body");
    assert!(edit.contains("symforge_edit"), "{edit}");
    let health = refusal("health");
    assert!(
        health.contains("health with code_search") && health.contains("code_execute"),
        "{health}"
    );
}

#[tokio::test]
async fn missing_edit_plan_carries_not_found_through_daemon_and_code_mode() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let (project, _) = build_server_fixture();
    let daemon_home = TempDir::new().unwrap();
    let control = ControlStateDir::new(daemon_home.path().to_path_buf());
    let loopback = std::net::Ipv4Addr::LOCALHOST.to_string();
    let daemon = spawn_daemon_at(&loopback, &control).await.unwrap();
    let session = connect_existing_session_at(
        project.path(),
        "fixture",
        Some(std::process::id()),
        &control,
    )
    .await
    .unwrap()
    .unwrap();
    let server = SymForgeServer::new_daemon_proxy(session.clone());
    let mut mcp = McpTestClient::connect(server).await;

    let target = format!("absent_{}", std::process::id());
    let direct = mcp.call("edit_plan", json!({"target": target})).await;
    let script = format!(
        "edit_plan(target={})",
        serde_json::to_string(&target).unwrap()
    );
    let code = mcp.call("code_execute", json!({"code": script})).await;

    mcp.close().await;
    let _ = session.close().await;
    let _ = daemon.shutdown_tx.send(());

    assert!(
        direct["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not found")
    );
    let meta = |result: &Value| result["_meta"]["symforge/result_status"]["outcome_class"].clone();
    assert_eq!(
        [meta(&direct), meta(&code)],
        [json!("not_found"), json!("not_found")]
    );
    assert_eq!(code["isError"], false);
    let outcome: Value =
        serde_json::from_str(code["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["value"]["error"], "not_found");
}

#[tokio::test]
async fn code_mode_runs_calls_suggested_by_edit_plan_and_investigation() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let (project, _) = build_server_fixture();
    let daemon_home = TempDir::new().unwrap();
    let control = ControlStateDir::new(daemon_home.path().to_path_buf());
    let loopback = std::net::Ipv4Addr::LOCALHOST.to_string();
    let daemon = spawn_daemon_at(&loopback, &control).await.unwrap();
    let session = connect_existing_session_at(
        project.path(),
        "fixture",
        Some(std::process::id()),
        &control,
    )
    .await
    .unwrap()
    .unwrap();
    let mut mcp = McpTestClient::connect(SymForgeServer::new_daemon_proxy(session.clone())).await;

    let target = ["add", "pair"].join("_");
    let listed = mcp.call("search_symbols", json!({"query": target})).await;
    assert_eq!(listed["isError"], false);
    let legacy = mcp.call("edit_plan", json!({"target": target})).await;
    let legacy_text = legacy["content"][0]["text"].as_str().unwrap();
    assert!(legacy_text.contains("get_symbol_context("));

    let execute_plan = format!(
        "edit_plan(target={})",
        serde_json::to_string(&target).unwrap()
    );
    let mut followed = Vec::new();
    for guidance in [execute_plan.as_str(), "investigation_suggest()"] {
        let guidance = mcp.call("code_execute", json!({"code": guidance})).await;
        let outcome: Value =
            serde_json::from_str(guidance["content"][0]["text"].as_str().unwrap()).unwrap();
        let text = outcome["value"].as_str().unwrap();
        let Some(call) = text.lines().find(|line| line.contains("symbol_context(")) else {
            panic!("guidance must suggest loading the symbol context");
        };
        let call = call.trim().trim_start_matches("1. ");
        let call = call.split_once(" — ").map_or(call, |(call, _)| call);
        let response = mcp.call("code_execute", json!({"code": call})).await;
        let outcome: Value =
            serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
        followed.push(outcome["value"]["name"] == target && call.starts_with("symbol_context("));
    }

    mcp.close().await;
    let _ = session.close().await;
    let _ = daemon.shutdown_tx.send(());
    assert_eq!(followed, [true; 2]);
}

#[tokio::test]
async fn nested_index_folder_keeps_same_project_reads_and_fences_root_changes() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let _tools = stel_surface_env::EnvVarGuard::set(
        "SYMFORGE_TOOLS",
        "code_execute,index_folder,search_symbols",
    );
    let (project, local) = build_server_fixture();
    let target = format!("probe_{}", std::process::id());
    std::fs::write(
        project.path().join("src/added.rs"),
        format!("pub fn {target}() {{}}\n"),
    )
    .unwrap();
    let (other, _) = build_server_fixture();
    let daemon_home = TempDir::new().unwrap();
    let control = ControlStateDir::new(daemon_home.path().to_path_buf());
    let loopback = std::net::Ipv4Addr::LOCALHOST.to_string();
    let daemon = spawn_daemon_at(&loopback, &control).await.unwrap();
    let session = connect_existing_session_at(
        project.path(),
        "fixture",
        Some(std::process::id()),
        &control,
    )
    .await
    .unwrap()
    .unwrap();
    let proxied = SymForgeServer::new_daemon_proxy(session.clone());

    let query = serde_json::to_string(&target).unwrap();
    let script = |root: &Path| {
        let path = serde_json::to_string(root).unwrap();
        format!(
            "before = search_symbols(query={query})\n\
                 opened = index_folder(path={path})\n\
                 after = search_symbols(query={query})\n\
                 {{\"opened\": opened, \"before\": len(before), \"after\": len(after)}}"
        )
    };
    let mut same_project = Vec::new();
    let mut changed_project = Vec::new();
    for server in [local, proxied] {
        let mut mcp = McpTestClient::connect(server).await;
        let response = mcp
            .call("code_execute", json!({"code": script(project.path())}))
            .await;
        let answer: Value =
            serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(
            answer["value"]["opened"]
                .as_str()
                .is_some_and(|text| text.starts_with("Indexed "))
        );
        same_project.push((
            answer["value"]["before"].clone(),
            answer["value"]["after"].clone(),
        ));

        let response = mcp
            .call("code_execute", json!({"code": script(other.path())}))
            .await;
        let answer: Value =
            serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(
            answer["value"]["opened"]
                .as_str()
                .is_some_and(|text| text.starts_with("Indexed "))
        );
        changed_project.push(answer["notes"].to_string().contains("fresh_run_required"));
        mcp.close().await;
    }
    let _ = session.close().await;
    let _ = daemon.shutdown_tx.send(());

    assert_eq!(same_project, [(json!(0), json!(1)), (json!(1), json!(1))]);
    assert_eq!(changed_project, [true; 2]);
}

#[tokio::test]
async fn failed_nested_index_folder_keeps_the_current_project_readable() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::set(
        "SYMFORGE_TOOLS",
        "code_execute,index_folder,search_symbols",
    );
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let (dir, server) = build_server_fixture();
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let server_task = tokio::spawn(async move {
        let service = rmcp::serve_server(server, server_io).await.unwrap();
        service.waiting().await.unwrap();
    });
    let missing = serde_json::to_string(&dir.path().join("missing")).unwrap();
    let code = format!(
        "failed = index_folder(path={missing})\n\
         matches = search_symbols(query=\"add_pair\", kind=\"fn\")\n\
         {{\"result\": failed, \"read_count\": len(matches)}}"
    );
    let (reader, mut writer) = tokio::io::split(client_io);
    let mut lines = BufReader::new(reader).lines();
    let mut response = Value::Null;
    for request in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "nested-index-test", "version": "0.1.0"},
        }}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "code_execute", "arguments": {"code": code},
        }}),
    ] {
        writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        if let Some(id) = request["id"].as_u64() {
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            response = serde_json::from_str(&line).unwrap();
            assert_eq!(response["id"], id);
        }
    }
    writer.shutdown().await.unwrap();
    drop(writer);
    drop(lines);
    server_task.await.unwrap();

    assert_eq!(response["result"]["isError"], false);
    let outcome: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["value"]["result"]["error"], "tool_error");
    assert!(
        outcome["value"]["result"]["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("Path does not exist: "))
    );
    assert_eq!(outcome["value"]["read_count"], 1);
}

#[tokio::test]
async fn additive_index_folder_keeps_daemon_code_execute_bound_to_home_project() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::set(
        "SYMFORGE_TOOLS",
        "code_execute,index_folder,search_symbols,get_file_content",
    );
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    let home = TempDir::new().expect("home project");
    std::fs::create_dir_all(home.path().join("src")).expect("create home source directory");
    std::fs::write(
        home.path().join("src/home.rs"),
        "pub fn home_only_symbol() -> bool { true }\n",
    )
    .expect("write home source");
    let second = TempDir::new().expect("second project");
    std::fs::create_dir_all(second.path().join("src")).expect("create second source directory");
    std::fs::write(
        second.path().join("src/second.rs"),
        "pub fn second_only_symbol() -> bool { true }\n",
    )
    .expect("write second source");
    for (root, text) in [
        (home.path(), "home_path_receipt"),
        (second.path(), "second_path_receipt"),
    ] {
        std::fs::write(root.join("src/lib.rs"), format!("pub fn {text}() {{}}\n")).unwrap();
    }

    let daemon_home = TempDir::new().expect("daemon home");
    let control_state = ControlStateDir::new(daemon_home.path().to_path_buf());
    let loopback = std::net::Ipv4Addr::LOCALHOST.to_string();
    let daemon = spawn_daemon_at(&loopback, &control_state)
        .await
        .expect("spawn isolated daemon");
    let session = connect_existing_session_at(
        home.path(),
        "mcp-code-additive-index-test",
        Some(std::process::id()),
        &control_state,
    )
    .await
    .expect("connect daemon session")
    .expect("daemon session available");
    let server = SymForgeServer::new_daemon_proxy(session.clone());
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let server_task = tokio::spawn(async move {
        let service = rmcp::serve_server(server, server_io).await.unwrap();
        service.waiting().await.unwrap();
    });
    let (reader, mut writer) = tokio::io::split(client_io);
    let mut lines = BufReader::new(reader).lines();
    let second_path = serde_json::to_string(second.path()).expect("serialize second project path");
    let before_code =
        "{\"home_count\": len(search_symbols(query=\"home_only_symbol\", kind=\"fn\"))}";
    let after_code = format!(
        "opened_bool = index_folder(path={second_path}, add=True)\n\
         native_matches = search_symbols(query=\"home_only_symbol\", kind=\"fn\")\n\
         opened_string = index_folder(path={second_path}, add=\"true\")\n\
         string_matches = search_symbols(query=\"home_only_symbol\", kind=\"fn\")\n\
         {{\"opened_bool\": opened_bool, \"native_matches\": native_matches, \"opened_string\": opened_string, \"string_matches\": string_matches}}"
    );
    let absolute_second = serde_json::to_string(&second.path().join("src/lib.rs")).unwrap();
    let path_code = format!(
        "second = file_content(path={absolute_second})\nhome = file_content(path=\"src/lib.rs\")\n[second[\"content\"], home[\"content\"]]"
    );
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "additive-index-test", "version": "0.1.0"},
        }}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "code_execute", "arguments": {"code": before_code},
        }}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
            "name": "code_execute", "arguments": {"code": after_code},
        }}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
            "name": "code_execute", "arguments": {"code": path_code},
        }}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {
            "name": "code_execute", "arguments": {"code": "file_content(path=\"src/lib.rs\")[\"content\"]"},
        }}),
    ];
    let mut before = Value::Null;
    let mut after = Value::Null;
    let mut routed = Value::Null;
    let mut follow_up = Value::Null;
    for request in requests {
        writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("write request");
        if let Some(id) = request["id"].as_u64() {
            let line = tokio::time::timeout(std::time::Duration::from_secs(30), lines.next_line())
                .await
                .expect("response timeout")
                .expect("read response")
                .expect("response line");
            let response: Value = serde_json::from_str(&line).expect("response JSON");
            assert_eq!(response["id"], id);
            match id {
                2 => before = response,
                3 => after = response,
                4 => routed = response,
                5 => follow_up = response,
                _ => {}
            }
        }
    }
    writer.shutdown().await.expect("close client");
    drop(writer);
    drop(lines);
    server_task.await.expect("server task");
    let _ = session.close().await;
    let _ = daemon.shutdown_tx.send(());

    assert_eq!(before["result"]["isError"], false);
    assert_eq!(after["result"]["isError"], false);
    let before_body: Value = serde_json::from_str(
        before["result"]["content"][0]["text"]
            .as_str()
            .expect("baseline code_execute text"),
    )
    .expect("baseline JSON result");
    let after_body: Value = serde_json::from_str(
        after["result"]["content"][0]["text"]
            .as_str()
            .expect("code_execute text"),
    )
    .expect("JSON result");
    assert_eq!(before_body["status"], "ok", "{before_body}");
    assert_eq!(before_body["value"]["home_count"], 1, "{before_body}");
    assert_eq!(after_body["status"], "ok", "{after_body}");
    assert!(
        after_body["value"]["opened_bool"]
            .as_str()
            .is_some_and(|opened| opened.starts_with("Indexed ")),
        "native additive index_folder did not succeed: {after_body}"
    );
    assert_eq!(
        after_body["value"]["native_matches"][0]["name"], "home_only_symbol",
        "nested read after native True left HOME: {after_body}"
    );
    assert!(
        after_body["value"]["opened_string"]
            .as_str()
            .is_some_and(|opened| opened.starts_with("Indexed ")),
        "string additive index_folder did not succeed: {after_body}"
    );
    assert_eq!(
        after_body["value"]["string_matches"][0]["name"], "home_only_symbol",
        "nested read after string 'true' left HOME: {after_body}"
    );
    assert!(
        !after_body.to_string().contains("fresh_run_required"),
        "additive index_folder must not force a new script: {after_body}"
    );
    let before_project = before["result"]["_meta"]["symforge/project_evidence"]["project_id"]
        .as_str()
        .expect("baseline project evidence")
        .to_owned();
    let after_project = after["result"]["_meta"]["symforge/project_evidence"]["project_id"]
        .as_str()
        .expect("post-index project evidence")
        .to_owned();
    assert_eq!(after_project, before_project);
    let decode = |response: &Value| {
        serde_json::from_str::<Value>(response["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap()
    };
    let routed = decode(&routed);
    assert_eq!(routed["status"], "ok", "{routed}");
    for (index, (root, marker)) in [
        (second.path(), "second_path_receipt"),
        (home.path(), "home_path_receipt"),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(routed["value"][index].as_str().unwrap().contains(marker));
        let project = &routed["receipts"][index]["project"];
        assert_eq!(
            std::path::Path::new(project["canonical_root"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            root.canonicalize().unwrap()
        );
        assert!(project["generation"].as_u64().unwrap() > 0);
    }
    let follow_up = decode(&follow_up);
    assert!(
        follow_up["value"]
            .as_str()
            .unwrap()
            .contains("home_path_receipt")
    );
    assert_eq!(
        follow_up["receipts"][0]["project"]["project_id"],
        before_project
    );
}

struct DaemonScripts {
    daemon: symforge::daemon::DaemonHandle,
    session: symforge::daemon::DaemonSessionClient,
    client: McpTestClient,
    _daemon_home: TempDir,
}

impl DaemonScripts {
    async fn start(home: &Path) -> Self {
        Self::start_bound(home, &std::net::Ipv4Addr::LOCALHOST.to_string()).await
    }

    async fn start_bound(home: &Path, bind_host: &str) -> Self {
        let daemon_home = TempDir::new().expect("daemon home");
        let control_state = ControlStateDir::new(daemon_home.path().to_path_buf());
        let daemon = spawn_daemon_at(bind_host, &control_state)
            .await
            .expect("spawn isolated daemon");
        let session = connect_existing_session_at(
            home,
            "mcp-code-open-test",
            Some(std::process::id()),
            &control_state,
        )
        .await
        .expect("connect daemon session")
        .expect("daemon session available");
        let client =
            McpTestClient::connect(SymForgeServer::new_daemon_proxy(session.clone())).await;
        Self {
            daemon,
            session,
            client,
            _daemon_home: daemon_home,
        }
    }

    async fn script(&mut self, code: &str) -> Value {
        let result = self
            .client
            .call("code_execute", json!({"code": code}))
            .await;
        serde_json::from_str(result["content"][0]["text"].as_str().expect("script text"))
            .expect("script outcome JSON")
    }

    async fn inventory(&mut self) -> Vec<String> {
        let result = self.client.call("status", json!({})).await;
        result["content"][0]["text"]
            .as_str()
            .expect("status text")
            .lines()
            .filter(|line| line.contains(" root=") && line.contains(" name="))
            .map(str::to_owned)
            .collect()
    }

    async fn finish(self) {
        self.client.close().await;
        let _ = self.session.close().await;
        let _ = self.daemon.shutdown_tx.send(());
    }
}

fn empty_git_checkout() -> TempDir {
    let dir = TempDir::new().expect("checkout");
    assert!(
        symforge::process_util::hidden_command("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .output()
            .unwrap()
            .status
            .success()
    );
    dir
}

fn git_checkout(marker: &str) -> TempDir {
    let dir = empty_git_checkout();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("src/lib.rs"),
        format!("pub fn {marker}() {{}}\n"),
    )
    .unwrap();
    dir
}

fn folder_name(dir: &TempDir) -> String {
    dir.path()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("temp folder name")
        .to_owned()
}

#[tokio::test]
async fn a_project_whose_index_folder_answer_was_lost_is_readable_by_id_and_name() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let a = git_checkout("home_checkout_marker");
    let b = git_checkout("second_checkout_marker");
    let mut fixture = DaemonScripts::start(a.path()).await;
    // Sent past the MCP server, so it never sees the answer.
    let opened = fixture
        .session
        .call_tool_value("index_folder", json!({"path": b.path(), "add": true}))
        .await
        .expect("the daemon opens B");
    let id = opened
        .split_whitespace()
        .find_map(|field| field.strip_prefix("project_id="))
        .unwrap_or_else(|| panic!("no project id: {opened}"))
        .to_owned();
    let inventory = fixture.inventory().await;

    let preview = fixture
        .client
        .call(
            "symforge_edit",
            json!({
                "project": folder_name(&b),
                "path": "src/lib.rs",
                "symbol": "second_checkout_marker",
                "op": "replace",
                "body": "pub fn second_checkout_marker() -> u8 { 2 }",
            }),
        )
        .await;

    let code = "file_content(path='src/lib.rs')['content']";
    let mut answers = Vec::new();
    for project in [id.clone(), folder_name(&b), "never-opened".to_owned()] {
        let answer = fixture
            .client
            .call("code_execute", json!({"project": project, "code": code}))
            .await;
        answers.push(answer["content"][0]["text"].as_str().unwrap().to_owned());
    }
    let home = fixture.script(code).await;
    fixture.finish().await;

    assert_eq!(inventory.len(), 2, "{inventory:?}");
    assert_eq!(preview["isError"], false, "{preview}");
    assert!(
        preview["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains(&format!("Target project: {id} root="))),
        "the preview names B: {preview}"
    );
    for answer in &answers[..2] {
        assert!(answer.contains("second_checkout_marker"), "{answer}");
    }
    assert!(
        answers[2].contains("project 'never-opened' is not open in this session"),
        "{}",
        answers[2]
    );
    assert!(
        home["value"]
            .as_str()
            .is_some_and(|text| text.contains("home_checkout_marker")),
        "A stays active: {home}"
    );
}

#[tokio::test]
async fn code_only_session_adds_a_second_git_checkout_and_is_told_the_edit_call() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let a = git_checkout("home_checkout_marker");
    let b = git_checkout("second_checkout_marker");
    let mut fixture = DaemonScripts::start(a.path()).await;
    let b_path = serde_json::to_string(b.path()).unwrap();

    std::fs::write(b.path().join(".gitignore"), "target/\n").unwrap();
    let command = format!("index_folder(path={b_path}, add=True)");
    let opened = fixture.script(&command).await;
    let reopened = fixture.script(&command).await;
    let project = reopened["value"]
        .as_str()
        .unwrap()
        .split_whitespace()
        .find_map(|field| field.strip_prefix("project_id="))
        .unwrap();
    let pinned = fixture
        .client
        .call("code_execute", json!({"project": project, "code": command}))
        .await;
    let targeted = fixture
        .client
        .call(
            "code_execute",
            json!({"project": project, "code": "file_content(path='src/lib.rs')['content']"}),
        )
        .await;
    let inventory = fixture.inventory().await;
    let home = fixture
        .script("file_content(path=\"src/lib.rs\")[\"content\"]")
        .await;
    fixture.finish().await;

    let error = pinned["content"][0]["text"].as_str().unwrap();
    assert!(
        error.contains("project_routing") && error.contains("without project"),
        "{error}"
    );
    for (result, changed) in [(opened, true), (reopened, false)] {
        assert_eq!(result["status"], "ok", "{result}");
        let reply = result["value"]
            .as_str()
            .unwrap_or_else(|| panic!("open was refused: {result}"));
        assert!(reply.starts_with("Indexed "), "{reply}");
        assert!(
            reply.contains(&format!(
                "\ngitignore_hygiene=effective changed={changed}\nedit_call=symforge_edit(project="
            )),
            "{reply}"
        );
    }
    assert!(
        targeted["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("second_checkout_marker")),
        "{targeted}"
    );
    assert_eq!(inventory.len(), 2, "{inventory:?}");
    let active: Vec<_> = inventory
        .iter()
        .filter(|row| row.contains(" active=yes"))
        .collect();
    assert_eq!(active.len(), 1, "{inventory:?}");
    assert!(active[0].contains(&folder_name(&a)), "{inventory:?}");
    assert!(
        inventory
            .iter()
            .any(|row| row.contains(&folder_name(&b)) && !row.contains(" active=yes")),
        "{inventory:?}"
    );
    assert!(
        home["value"]
            .as_str()
            .is_some_and(|text| text.contains("home_checkout_marker")),
        "{home}"
    );
}

#[tokio::test]
async fn empty_selected_project_keeps_the_complete_index_action_in_lean_output() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::unset("SYMFORGE_CODE_OUTPUT");
    let home = empty_git_checkout();
    let mut fixture = DaemonScripts::start(home.path()).await;
    let result = fixture
        .client
        .call(
            "code_execute",
            json!({"project": fixture.session.project_id(), "code": "search_symbols(query='later')"}),
        )
        .await;
    let path = serde_json::to_string(home.path()).unwrap();
    let denied = fixture
        .client
        .call(
            "code_execute",
            json!({"code": format!("attempt = index_folder(path={path})\n'finished'")}),
        )
        .await;
    fixture.finish().await;
    for response in [result, denied] {
        let text = response["content"][0]["text"].as_str().unwrap();
        for hint in ["index_folder(", "add=True", "without project", "project_id"] {
            assert!(text.contains(hint), "missing {hint} in {text}");
        }
    }
}

#[tokio::test]
async fn code_only_session_cannot_open_the_cases_that_stay_operator_gated() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let a = git_checkout("home_gated_marker");
    let b = git_checkout("second_gated_marker");
    let plain = TempDir::new().unwrap();
    let sensitive = if cfg!(windows) {
        "C:\\Windows\\System32"
    } else {
        "/etc"
    };
    let mut fixture = DaemonScripts::start(a.path()).await;
    let b_path = serde_json::to_string(b.path()).unwrap();
    let plain_path = serde_json::to_string(plain.path()).unwrap();
    let sensitive_path = serde_json::to_string(sensitive).unwrap();
    let scripts = [
        format!("index_folder(path={b_path})"),
        format!("index_folder(path={b_path}, add=False)"),
        format!("index_folder(path={b_path}, add=\"false\")"),
        format!("index_folder(path={plain_path}, add=True)"),
        format!("index_folder(path={sensitive_path}, add=True)"),
        "batch_edit(edits=[], dry_run=False)".to_owned(),
    ];
    let mut outcomes = Vec::new();
    for script in &scripts {
        outcomes.push(fixture.script(script).await);
    }
    let inventory = fixture.inventory().await;
    fixture.finish().await;

    for (script, outcome) in scripts.iter().zip(&outcomes) {
        assert_eq!(
            outcome["value"]["error"], "operator_policy",
            "{script}: {outcome}"
        );
    }
    assert!(inventory.len() <= 1, "{inventory:?}");
    assert!(
        inventory.iter().all(|row| !row.contains(&folder_name(&b))),
        "{inventory:?}"
    );
}

#[tokio::test]
async fn an_operator_allow_list_without_index_folder_still_refuses_the_add_open() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools =
        stel_surface_env::EnvVarGuard::set("SYMFORGE_TOOLS", "code_search,code_execute,status");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let a = git_checkout("home_listed_marker");
    let b = git_checkout("second_listed_marker");
    let mut fixture = DaemonScripts::start(a.path()).await;
    let b_path = serde_json::to_string(b.path()).unwrap();
    let outcome = fixture
        .script(&format!("index_folder(path={b_path}, add=True)"))
        .await;
    let guide = fixture
        .client
        .call("code_search", json!({"query": "reindex"}))
        .await;
    let inventory = fixture.inventory().await;
    fixture.finish().await;

    let text = guide["content"][0]["text"].as_str().unwrap();
    assert!(
        !text.contains("def index_folder(") && !text.contains("add=True"),
        "{text}"
    );

    assert_eq!(outcome["value"]["error"], "not_available", "{outcome}");
    assert!(
        inventory.iter().all(|row| !row.contains(&folder_name(&b))),
        "{inventory:?}"
    );
}

/// Live wildcard daemon listen. Ignored on Windows: binding `0.0.0.0` makes
/// Windows Firewall prompt "allow public and private networks" for every new test
/// binary path. Linux and macOS still run it. The non-loopback bind policy is
/// covered on every platform, without a socket, by
/// `test_daemon_bind_policy_allows_non_loopback_with_explicit_opt_in`, and the
/// add/open refusal it drives is covered without a socket by
/// `test_checkout_only_open_admits_nothing_a_path_read_would_refuse`.
#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "binds 0.0.0.0; triggers the Windows Firewall prompt (run with --ignored)"
)]
async fn a_daemon_that_refuses_path_reads_refuses_the_add_open_end_to_end() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let _bind = stel_surface_env::EnvVarGuard::unset("SYMFORGE_DAEMON_BIND");
    let _allow = stel_surface_env::EnvVarGuard::set("SYMFORGE_DAEMON_ALLOW_NON_LOOPBACK", "1");
    let a = git_checkout("home_remote_marker");
    let b = git_checkout("second_remote_marker");
    let mut fixture = DaemonScripts::start_bound(a.path(), "0.0.0.0").await;
    let b_path = serde_json::to_string(b.path()).unwrap();
    let outcome = fixture
        .script(&format!("index_folder(path={b_path}, add=True)"))
        .await;
    let inventory = fixture.inventory().await;
    fixture.finish().await;

    assert_eq!(outcome["value"]["error"], "tool_error", "{outcome}");
    let message = outcome["value"]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("checkout_only_refused"), "{outcome}");
    assert!(
        inventory.iter().all(|row| !row.contains(&folder_name(&b))),
        "{inventory:?}"
    );
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let output = symforge::process_util::hidden_command("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[tokio::test]
async fn code_only_session_opens_a_linked_worktree_and_leaves_its_main_checkout_alone() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let a = git_checkout("home_worktree_marker");
    let main = git_checkout("main_worktree_marker");
    run_git(main.path(), &["config", "user.email", "test@example.com"]);
    run_git(main.path(), &["config", "user.name", "worktree-test"]);
    run_git(main.path(), &["add", "-A"]);
    run_git(main.path(), &["commit", "--quiet", "-m", "initial"]);
    let parent = TempDir::new().expect("worktree parent");
    let linked = parent.path().join("linked_checkout");
    run_git(
        main.path(),
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked-branch",
            linked.to_str().expect("utf-8 worktree path"),
        ],
    );
    let status_before = run_git(main.path(), &["status", "--porcelain"]);
    let exclude_path = main.path().join(".git").join("info").join("exclude");
    let exclude_before = std::fs::read(&exclude_path).ok();
    let mut fixture = DaemonScripts::start(a.path()).await;
    let linked_path = serde_json::to_string(&linked).unwrap();

    let opened = fixture
        .script(&format!("index_folder(path={linked_path}, add=True)"))
        .await;
    let inventory = fixture.inventory().await;
    fixture.finish().await;

    let reply = opened["value"]
        .as_str()
        .unwrap_or_else(|| panic!("the linked worktree open was refused: {opened}"));
    assert!(reply.starts_with("Indexed "), "{reply}");
    assert!(
        inventory.iter().any(|row| row.contains("linked_checkout")),
        "{inventory:?}"
    );
    assert!(
        inventory
            .iter()
            .all(|row| !row.contains(&folder_name(&main))),
        "the main checkout must not be opened: {inventory:?}"
    );
    assert_eq!(
        run_git(main.path(), &["status", "--porcelain"]),
        status_before
    );
    assert_eq!(std::fs::read(&exclude_path).ok(), exclude_before);
}

#[tokio::test]
async fn daemonless_stdio_reads_absolute_git_checkout_then_its_relative_home() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let (a, server) = build_server_fixture();
    let b = TempDir::new().unwrap();
    assert!(
        symforge::process_util::hidden_command("git")
            .args(["init", "--quiet"])
            .current_dir(b.path())
            .output()
            .unwrap()
            .status
            .success()
    );
    let target = b.path().join("src/math.rs");
    std::fs::create_dir(b.path().join("src")).unwrap();
    std::fs::write(&target, "pub fn sibling_stdio_route() {}\n").unwrap();
    let path = serde_json::to_string(&target).unwrap();
    let code = format!(
        "b = file_content(path={path})\na = file_content(path=\"src/math.rs\")\n[b[\"content\"], a[\"content\"]]"
    );
    let mut client = McpTestClient::connect(server.with_stdio_transport_lane()).await;
    let result = client.call("code_execute", json!({"code":code})).await;
    client.close().await;
    let outcome: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["status"], "ok", "{outcome}");
    for (index, (root, marker)) in [(b.path(), "sibling_stdio_route"), (a.path(), "add_pair")]
        .into_iter()
        .enumerate()
    {
        assert!(outcome["value"][index].as_str().unwrap().contains(marker));
        let project = &outcome["receipts"][index]["project"];
        assert_eq!(
            Path::new(project["canonical_root"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            root.canonicalize().unwrap()
        );
    }
}

#[tokio::test]
async fn unbound_stdio_guides_indexing_and_can_read_an_absolute_checkout() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let root = git_checkout("unbound_marker");
    let path = serde_json::to_string(root.path()).unwrap();
    let server = SymForgeServer::new(
        LiveIndex::empty(),
        "unbound".into(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        None,
        None,
    );
    let server = server.with_stdio_transport_lane();
    let mut client = McpTestClient::connect(server.clone()).await;
    let status = client.call("status", json!({})).await;
    let discovery = client.call("code_search", json!({"query":"reindex"})).await;
    let refused = client
        .call(
            "code_execute",
            json!({"code":format!("index_folder(path={path})")}),
        )
        .await;
    let assigned = client
        .call(
            "code_execute",
            json!({"code":format!("attempt = index_folder(path={path})\n'finished'")}),
        )
        .await;
    let additive = client
        .call(
            "code_execute",
            json!({"code":format!("index_folder(path={path}, add=True)")}),
        )
        .await;
    let miss = client
        .call("code_execute", json!({"code": "repo_map()"}))
        .await;
    let lean = {
        let _lean = stel_surface_env::EnvVarGuard::unset("SYMFORGE_CODE_OUTPUT");
        client
            .call(
                "code_execute",
                json!({"code": "search_symbols(query='missing')"}),
            )
            .await
    };
    let read = client
        .call(
            "code_execute",
            json!({"code": format!("repo_map(path={path})")}),
        )
        .await;
    client.close().await;

    let result: Value = serde_json::from_str(read["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(result["value"]["total_files"], 1, "{result}");
    let _tools = stel_surface_env::EnvVarGuard::set(
        "SYMFORGE_TOOLS",
        "code_search,code_execute,status,get_repo_map",
    );
    let mut client = McpTestClient::connect(server).await;
    let listed_status = client.call("status", json!({})).await;
    let listed_guide = client.call("code_search", json!({"query":"reindex"})).await;
    let listed_empty = client
        .call("code_execute", json!({"code": "repo_map()"}))
        .await;
    let listed_map = client
        .call(
            "code_execute",
            json!({"code": format!("repo_map(path={path})")}),
        )
        .await;
    client.close().await;
    let mapped: Value =
        serde_json::from_str(listed_map["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mapped["value"]["total_files"], 1, "{mapped}");
    for response in [
        listed_status,
        listed_guide,
        listed_empty,
        status,
        discovery,
        refused,
        assigned,
        additive,
        miss,
        lean,
    ] {
        let text = response["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("repo_map(path="), "{text}");
        assert!(!text.contains("add=True"), "{text}");
        assert!(text.contains("bound") && text.contains("rebuild"), "{text}");
    }
}

#[tokio::test]
async fn memory_only_checkpoint_is_a_normal_result_in_direct_and_code_mode() {
    use symforge::domain::StatePlacement;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools =
        stel_surface_env::EnvVarGuard::set("SYMFORGE_TOOLS", "code_execute,checkpoint_now");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let source = format!("pub fn probe_{}() {{}}\n", std::process::id());
    std::fs::write(root.join("lib.rs"), source).unwrap();
    let placement = StatePlacement::MemoryOnly {
        failures: Vec::new(),
    };
    let index = LiveIndex::load_for_state_placement(root, &placement).unwrap();
    let server = SymForgeServer::new_with_state_placement(
        index,
        "fixture".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(root.to_path_buf()),
        Some(placement),
        None,
    );
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let server_task = tokio::spawn(async move {
        let service = rmcp::serve_server(server, server_io).await.unwrap();
        service.waiting().await.unwrap();
    });
    let (reader, mut writer) = tokio::io::split(client_io);
    let mut lines = BufReader::new(reader).lines();
    let mut accepted = [false; 2];
    for request in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "checkpoint-test", "version": "0.1.0"},
        }}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "checkpoint_now", "arguments": {},
        }}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
            "name": "code_execute", "arguments": {"code": "checkpoint = checkpoint_now()\n{\"checkpoint\": checkpoint}"},
        }}),
    ] {
        writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let Some(id) = request["id"].as_u64() else {
            continue;
        };
        let response = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["id"], id);
        if id == 1 {
            continue;
        }
        let result = &response["result"];
        let content = result["content"][0]["text"].as_str().unwrap();
        let message = if id == 3 {
            let body: Value = serde_json::from_str(content).unwrap();
            let checkpoint = &body["value"]["checkpoint"];
            checkpoint
                .as_str()
                .or_else(|| checkpoint["message"].as_str())
                .unwrap_or_default()
                .to_owned()
        } else {
            content.to_owned()
        };
        accepted[(id - 2) as usize] = result["isError"] != true
            && result["_meta"]["symforge/result_status"]["outcome_class"] == "found"
            && message.contains("applied=false")
            && message.contains("persistence_unavailable");
    }
    writer.shutdown().await.unwrap();
    drop(writer);
    drop(lines);
    server_task.await.unwrap();
    assert_eq!(accepted, [true; 2]);
    assert!(!root.join(".symforge/index.bin").exists());
}

#[tokio::test]
async fn nested_checkpoint_failure_is_outer_error_and_success_is_verified() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools =
        stel_surface_env::EnvVarGuard::set("SYMFORGE_TOOLS", "code_execute,checkpoint_now");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let (dir, server) = build_server_fixture();
    let state_dir = dir.path().join(".symforge");
    if state_dir.is_dir() {
        std::fs::remove_dir_all(&state_dir).expect("remove temp state directory");
    } else if state_dir.exists() {
        std::fs::remove_file(&state_dir).expect("remove temp state path");
    }
    std::fs::write(&state_dir, b"blocks state directory").expect("block state directory");

    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let server_task = tokio::spawn(async move {
        let service = rmcp::serve_server(server, server_io).await.unwrap();
        service.waiting().await.unwrap();
    });
    let code = "checkpoint = checkpoint_now(verify_after_write=True)\n{\"checkpoint\": checkpoint}";
    let (reader, mut writer) = tokio::io::split(client_io);
    let mut lines = BufReader::new(reader).lines();
    for request in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "nested-checkpoint-test", "version": "0.1.0"},
        }}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "code_execute", "arguments": {"code": code},
        }}),
    ] {
        writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        if request["id"].as_u64() == Some(2) {
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let failure: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(failure["id"], 2);
            assert_eq!(failure["result"]["isError"], true);
            assert_eq!(
                failure["result"]["_meta"]["symforge/result_status"]["outcome_class"],
                "internal_failure"
            );
            let failure_body: Value = serde_json::from_str(
                failure["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default(),
            )
            .unwrap();
            let failure_message = failure_body["value"]["checkpoint"]["message"]
                .as_str()
                .unwrap_or_default();
            assert!(failure_message.contains("creating project state directory"));
            assert!(!failure_message.contains("Checkpoint complete"));
        } else if request["id"].as_u64() == Some(1) {
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let response: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(response["id"], 1);
        }
    }

    std::fs::remove_file(&state_dir).expect("remove blocking state file");
    std::fs::create_dir(&state_dir).expect("create state directory");
    writer
        .write_all(
            format!(
                "{}\n",
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                    "name": "code_execute", "arguments": {"code": code},
                }})
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let success: Value = serde_json::from_str(&line).unwrap();
    writer.shutdown().await.unwrap();
    drop(writer);
    drop(lines);
    server_task.await.unwrap();

    assert_eq!(success["id"], 3);
    assert_eq!(success["result"]["isError"], false);
    assert_eq!(
        success["result"]["_meta"]["symforge/result_status"]["outcome_class"],
        "found"
    );
    let success_body: Value = serde_json::from_str(
        success["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default(),
    )
    .unwrap();
    assert!(
        success_body["value"]["checkpoint"]
            .as_str()
            .is_some_and(|value| value.starts_with("Checkpoint complete"))
    );
    let snapshot = state_dir.join("index.bin");
    assert!(snapshot.is_file());
    assert!(LiveIndex::load(dir.path()).is_ok());
}

#[tokio::test]
async fn code_search_and_code_execute_and_symforge_edit_and_status_chain_e2e() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let (_dir, server) = build_server_fixture();

    // 1. `code_search` with empty query -> 1-line index
    let index_res = server
        .dispatch_tool_result_for_tests("code_search", json!({}))
        .await
        .expect("code_search index");
    assert_ne!(index_res.is_error, Some(true));
    let index_text = first_text_block(&index_res);
    assert!(index_text.contains("def search_symbols(*,"));
    assert!(index_text.contains("def find_references(*,"));

    // 2. `code_search(query="references")` -> full TypedDict + function stub
    let stub_res = server
        .dispatch_tool_result_for_tests("code_search", json!({"query": "references", "limit": 2}))
        .await
        .expect("code_search references");
    let stub_text = first_text_block(&stub_res);
    assert!(stub_text.contains("class RefHit(TypedDict):"));

    // 3. `code_execute` chaining search_symbols -> find_references -> get_symbol
    let exec_res = server
        .dispatch_tool_result_for_tests(
            "code_execute",
            json!({
                "code": r#"
defs = search_symbols(query="add_pair", kind="fn")
refs = find_references(name="add_pair", kind="call")
caller_targets = [{"path": r["path"], "name": r["enclosing_symbol"]} for r in refs if r["enclosing_symbol"]]
bodies = get_symbol(targets=caller_targets)
{"def_line": defs[0]["start_line"], "caller": bodies[0]["name"], "call_sites": len(refs)}
"#,
                "timeout_ms": 5000
            }),
        )
        .await
        .expect("code_execute");
    assert_ne!(exec_res.is_error, Some(true));
    assert_eq!(
        lean_value_before_receipts(first_text_block(&exec_res)),
        "call_sites: 2\ncaller: sum_triple\ndef_line: 1"
    );
    assert_eq!(code_execute_meta(&exec_res)["calls"], 3);

    // 4. `symforge_edit` preview works cleanly alongside Code Mode
    let edit_res = server
        .dispatch_tool_result_for_tests(
            "symforge_edit",
            json!({
                "path": "src/math.rs",
                "symbol": "add_pair",
                "op": "replace",
                "body": "pub fn add_pair(a: i32, b: i32) -> i32 {\n    a.saturating_add(b)\n}",
                "apply": false
            }),
        )
        .await
        .expect("symforge_edit preview");
    assert_ne!(edit_res.is_error, Some(true));
    assert!(first_text_block(&edit_res).contains("saturating_add"));

    // 5. `status` reports surface=code when SYMFORGE_SURFACE=code
    let _surface = stel_surface_env::set_symforge_surface("code");
    let status_res = server
        .dispatch_tool_result_for_tests("status", json!({}))
        .await
        .expect("status");
    assert!(
        first_text_block(&status_res).contains("surface: code"),
        "status must report surface: code, got: {}",
        first_text_block(&status_res)
    );
}

#[test]
fn serve_surface_flag_and_init_code_skill_install_cleanly() {
    use clap::Parser;

    let parsed = symforge::cli::Cli::try_parse_from(["symforge", "serve", "--surface", "code"])
        .expect("parse serve --surface code");
    match parsed.command {
        Some(symforge::cli::Commands::Serve(args)) => {
            assert_eq!(
                args.surface.map(|s| s.into_profile()),
                Some(SurfaceProfile::Code)
            );
        }
        other => panic!("expected Serve command, got {other:?}"),
    }

    // Verify `install_code_skill_for_client` writes SKILL.md for Claude, Codex, and OMP
    let fake_home = TempDir::new().expect("fake home");
    std::fs::create_dir_all(fake_home.path().join(".claude")).unwrap();
    std::fs::create_dir_all(fake_home.path().join(".codex")).unwrap();
    std::fs::create_dir_all(fake_home.path().join(".omp")).unwrap();

    let written = symforge::cli::init::install_code_skill_for_client(
        symforge::cli::InitClient::All,
        fake_home.path(),
        Path::new("/usr/local/bin/symforge"),
    )
    .expect("install code skill");

    assert_eq!(written.len(), 3);
    for path in &written {
        assert!(path.is_file(), "expected skill file at {}", path.display());
        let content = std::fs::read_to_string(path).unwrap();
        assert!(content.contains("name: symforge-code"));
        assert!(content.contains("symforge\" code run"));
        assert!(content.contains("symforge\" q search_symbols -a query=target_fn"));
    }
}

#[tokio::test]
async fn daemon_proxied_code_execute_preserves_session_across_multiple_calls_and_status() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/math.rs"),
        "pub fn add_pair(a: i32, b: i32) -> i32 { a + b }\npub fn triple(x: i32) -> i32 { add_pair(x, x) + x }\n",
    )
    .expect("write src/math.rs");

    let daemon_home = TempDir::new().expect("daemon home");
    let control_state = ControlStateDir::new(daemon_home.path().to_path_buf());
    let loopback = std::net::Ipv4Addr::LOCALHOST.to_string();
    let daemon = spawn_daemon_at(&loopback, &control_state)
        .await
        .expect("spawn isolated daemon");

    let session = connect_existing_session_at(
        root,
        "mcp-code-multi-call-test",
        Some(std::process::id()),
        &control_state,
    )
    .await
    .expect("connect daemon session")
    .expect("daemon session available");

    let server = SymForgeServer::new_daemon_proxy(session.clone());

    for round in 1..=3 {
        let res = symforge::protocol::result_status::with_project_evidence_scope(
            None,
            server.dispatch_tool_result_for_tests(
                "code_execute",
                json!({
                    "code": format!(
                        "hits = search_symbols(query=\"add_pair\", kind=\"fn\")\n{{\"round\": {round}, \"name\": hits[0][\"name\"]}}"
                    )
                }),
            ),
        )
        .await
        .expect("code_execute over daemon");
        assert_ne!(
            res.is_error,
            Some(true),
            "round {round} failed: {}",
            first_text_block(&res)
        );
        assert_eq!(
            lean_value_before_receipts(first_text_block(&res)),
            format!("name: add_pair\nround: {round}"),
            "daemon-proxied code_execute renders the same lean text as the local path"
        );
        assert_eq!(code_execute_meta(&res)["calls"], 1);
        // Verify daemon ProjectEvidence receipt was attached to `_meta` (never degraded/unavailable).
        let meta = res.meta.as_ref().expect("result _meta present");
        let ev = meta
            .0
            .get("symforge/project_evidence")
            .expect("symforge/project_evidence attached");
        assert!(
            ev.get("project_id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.starts_with("project-v1-")),
            "expected verified daemon project_id receipt on _meta, got: {ev}"
        );
    }

    let res = symforge::protocol::result_status::with_project_evidence_scope(
        None,
        server
            .dispatch_tool_result_for_tests("code_execute", json!({"code": OVER_CAP_ROWS_SCRIPT})),
    )
    .await
    .expect("over-cap code_execute over daemon");
    assert_eq!(first_text_block(&res), over_cap_rows_lean_text());

    // Verify the underlying daemon session is still alive and healthy (not degraded or closed).
    let status_res = server
        .dispatch_tool_result_for_tests("status", json!({}))
        .await
        .expect("status after 3x code_execute");
    let status_text = first_text_block(&status_res);
    assert!(
        !status_text.contains("daemon_degraded_local_fallback"),
        "daemon session should remain healthy and open across code_execute calls, got:\n{status_text}"
    );

    // Explicit direct query on the original `session` proves `DELETE /v1/sessions/{id}` was never called.
    let (probe_res, probe_ev) = session
        .call_code_query(&symforge::codemode::DaemonCodeQueryRequest {
            op: symforge::codemode::CodeReadOp::SearchSymbols,
            kwargs: serde_json::from_value(json!({"query": "triple"})).unwrap(),
            project: None,
            default_project: None,
            already_listed: BTreeSet::new(),
            timeout_ms: None,
        })
        .await
        .expect("session must still be open on daemon");
    assert!(
        probe_res.is_ok(),
        "direct code-query probe failed: {probe_res:?}"
    );
    assert!(
        probe_ev.is_some(),
        "daemon /code-query must emit PROJECT_EVIDENCE_HEADER receipt"
    );

    let _ = session.close().await;
    let _ = daemon.shutdown_tx.send(());
}

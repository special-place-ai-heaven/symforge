//! Regression coverage for #1007 (Code Mode `index_folder` confirmation dead end)
//! and the distinct #1027 standalone daemon-only refusal.
//!
//! All daemon-backed cases use a private daemon and a throwaway control-state
//! home, a real daemon-proxy `SymForgeServer` on the stdio transport lane, and
//! raw MCP JSON-RPC over an in-memory duplex stream. The fixtures are ordinary
//! local Git repositories; `.symforge/` is excluded so Git cleanliness means
//! the working trees have no changes or visible new files.
#![cfg(feature = "server")]

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::daemon::{
    DaemonHandle, DaemonSessionClient, connect_existing_session_at, spawn_daemon_at,
};
use symforge::domain::ControlStateDir;
use symforge::live_index::LiveIndex;
use symforge::process_util::hidden_command;
use symforge::protocol::SymForgeServer;
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};

const LEGACY_VERSION: &str = "2025-11-25";
const MODERN_VERSION: &str = "2026-07-28";
const CODE_TOOLS: [&str; 4] = ["code_search", "code_execute", "symforge_edit", "status"];
const MORE_THAN_1000: &str = "more than 1,000 candidate files";

type PromptCallback = Box<dyn FnMut(&Value) + Send>;

#[derive(Clone, Copy)]
enum Mode {
    Legacy,
    Modern,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = hidden_command("git")
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} failed in {}:\nstdout: {}\nstderr: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init_repo(file_count: usize, marker: &str) -> TempDir {
    let dir = TempDir::new().expect("fixture checkout");
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "fixture"]);
    git(root, &["config", "user.email", "fixture@example.invalid"]);
    git(root, &["config", "core.autocrlf", "false"]);
    let exclude = root.join(".git").join("info").join("exclude");
    std::fs::create_dir_all(exclude.parent().unwrap()).expect("create git info");
    std::fs::write(&exclude, ".symforge/\n").expect("write git exclude");
    let src = root.join("src");
    std::fs::create_dir_all(&src).expect("create src");
    std::fs::write(
        src.join("marker.rs"),
        format!("pub fn {marker}() -> i32 {{\n    1007\n}}\n"),
    )
    .expect("write marker");
    for index in 0..file_count.saturating_sub(1) {
        std::fs::write(src.join(format!("empty_{index:04}.rs")), "").expect("write empty source");
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "fixture"]);
    assert_eq!(git(root, &["status", "--porcelain=v1"]), "");
    dir
}

fn entry_limit_repo() -> TempDir {
    let dir = init_repo(10, "entry_limit_marker");
    let bulk = dir.path().join("bulk");
    std::fs::create_dir(&bulk).expect("create bulk dir");
    for index in 0..4_100 {
        std::fs::create_dir(bulk.join(format!("d{index:04}"))).expect("create bulk subdir");
    }
    dir
}

#[cfg(windows)]
fn timeout_repo() -> Option<TempDir> {
    let dir = init_repo(10, "timeout_marker");
    let link = dir.path().join("slowlink");
    match std::os::windows::fs::symlink_dir(r"\\192.0.2.1\share", &link) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("skipping probe-timeout fixture: symlink creation denied: {error}");
            return None;
        }
        Err(error) => panic!("create slow symlink: {error}"),
    }
    // Keep the symlink out of Git status so cleanliness assertions still mean
    // source-tree cleanliness.
    let exclude = dir.path().join(".git").join("info").join("exclude");
    let mut text = std::fs::read_to_string(&exclude).expect("read git exclude");
    text.push_str("slowlink\n");
    std::fs::write(&exclude, text).expect("write git exclude");
    Some(dir)
}

fn normalize_path(path: &Path) -> String {
    let resolved = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let normalized = resolved.to_string_lossy().replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/').to_owned();
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    normalize_path(left) == normalize_path(right)
}

fn row_matches_root(row: &str, root: &Path) -> bool {
    let expected = format!("root={}", normalize_path(root));
    if cfg!(windows) {
        row.to_ascii_lowercase().contains(&expected)
    } else {
        row.contains(&expected)
    }
}

fn assert_git_clean(label: &str, repo: &Path) {
    let status = git(repo, &["status", "--porcelain=v1"]);
    assert_eq!(status, "", "{label} Git tree must stay clean:\n{status}");
}

fn result_text(result: &Value) -> &str {
    result["content"]
        .as_array()
        .and_then(|blocks| blocks.first())
        .and_then(|block| block["text"].as_str())
        .unwrap_or_else(|| panic!("MCP tool result has no text content: {result}"))
}

fn is_error(result: &Value) -> bool {
    result["isError"].as_bool() == Some(true)
}

fn parse_code_json(result: &Value) -> Value {
    serde_json::from_str(result_text(result)).unwrap_or_else(|error| {
        panic!(
            "expected SYMFORGE_CODE_OUTPUT=json envelope ({error}): {}",
            result_text(result)
        )
    })
}

fn indexed_project_id(result: &Value) -> String {
    assert!(
        !is_error(result),
        "index_folder add=True was refused: {}",
        result_text(result)
    );
    let outcome = parse_code_json(result);
    assert_eq!(outcome["status"], "ok", "{outcome}");
    let reply = outcome["value"]
        .as_str()
        .unwrap_or_else(|| panic!("expected index reply string: {outcome}"));
    assert!(reply.starts_with("Indexed "), "{reply}");
    reply
        .split_whitespace()
        .find_map(|field| field.strip_prefix("project_id="))
        .unwrap_or_else(|| panic!("index reply has no project_id: {reply}"))
        .to_owned()
}

fn modern_meta(capabilities: &Value) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_VERSION,
        "io.modelcontextprotocol/clientCapabilities": capabilities,
        "io.modelcontextprotocol/clientInfo": {
            "name": "codemode-confirmation-test",
            "version": "0.1.0"
        }
    })
}

struct StdioClient {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
    server: tokio::task::JoinHandle<()>,
    next_id: u64,
    modern: bool,
    capabilities: Value,
    prompt_action: &'static str,
    on_prompt: Option<PromptCallback>,
    server_requests: Vec<Value>,
}

impl StdioClient {
    async fn connect(
        server: SymForgeServer,
        mode: Mode,
        capabilities: Value,
        prompt_action: &'static str,
        on_prompt: Option<PromptCallback>,
    ) -> Self {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let service = rmcp::serve_server(server, server_io).await.unwrap();
            service.waiting().await.unwrap();
        });
        let (reader, writer) = tokio::io::split(client_io);
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            server: server_task,
            next_id: 1,
            modern: matches!(mode, Mode::Modern),
            capabilities,
            prompt_action,
            on_prompt,
            server_requests: Vec::new(),
        };
        match mode {
            Mode::Legacy => {
                let init = client
                    .request_with_params(
                        "initialize",
                        json!({
                            "protocolVersion": LEGACY_VERSION,
                            "capabilities": client.capabilities.clone(),
                            "clientInfo": {"name": "codemode-confirmation-test", "version": "0.1.0"}
                        }),
                        false,
                    )
                    .await;
                assert_eq!(init["protocolVersion"], LEGACY_VERSION, "{init}");
                client
                    .write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                    .await;
            }
            Mode::Modern => {
                let meta = modern_meta(&client.capabilities);
                let discover = client
                    .request_with_params("server/discover", json!({"_meta": meta}), false)
                    .await;
                assert!(discover.is_object(), "{discover}");
            }
        }
        client
    }

    async fn write(&mut self, message: Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .expect("write MCP message");
        self.writer.flush().await.expect("flush MCP message");
    }

    async fn handle_server_request(&mut self, message: &Value) {
        self.server_requests.push(message.clone());
        let method = message["method"].as_str().unwrap_or_default();
        let result = if method == "elicitation/create" || method == "elicitation/elicit" {
            if let Some(callback) = self.on_prompt.as_mut() {
                callback(message);
            }
            let mut result = json!({"action": self.prompt_action});
            if self.prompt_action == "accept" {
                result["content"] = json!({});
            }
            result
        } else {
            json!({})
        };
        self.write(json!({"jsonrpc": "2.0", "id": message["id"].clone(), "result": result}))
            .await;
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let modern_meta = self.modern && method != "server/discover" && method != "initialize";
        self.request_with_params(method, params, modern_meta).await
    }

    async fn request_with_params(
        &mut self,
        method: &str,
        mut params: Value,
        add_modern_meta: bool,
    ) -> Value {
        if add_modern_meta {
            params["_meta"] = modern_meta(&self.capabilities);
        }
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
        loop {
            let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
                .await
                .unwrap_or_else(|_| panic!("MCP {method} response timed out"))
                .expect("read MCP response")
                .expect("MCP stdout closed before response");
            let message: Value = serde_json::from_str(&line).expect("parse MCP JSON line");
            if message.get("method").is_some() && message.get("id").is_some() {
                self.handle_server_request(&message).await;
                continue;
            }
            if message.get("id") == Some(&json!(id)) {
                assert!(
                    message["error"].is_null(),
                    "MCP {method} returned JSON-RPC error: {message}"
                );
                return message["result"].clone();
            }
            assert!(
                message.get("method").is_some(),
                "unexpected MCP message while waiting for {method} id {id}: {message}"
            );
        }
    }

    async fn tools_list(&mut self) -> Vec<String> {
        let result = self.request("tools/list", json!({})).await;
        result["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list has no tools array: {result}"))
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
            .collect()
    }

    async fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
        retry: Option<(&str, Value)>,
    ) -> Value {
        let mut params = json!({"name": name, "arguments": arguments});
        if let Some((request_state, input_responses)) = retry {
            params["requestState"] = json!(request_state);
            params["inputResponses"] = input_responses;
        }
        self.request("tools/call", params).await
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        drop(self.writer);
        drop(self.lines);
        self.server.await.expect("MCP stdio server task");
    }
}

struct DaemonCase {
    a: TempDir,
    b: TempDir,
    _home: TempDir,
    daemon: DaemonHandle,
    session: DaemonSessionClient,
    client: StdioClient,
}

impl DaemonCase {
    async fn start(
        b: TempDir,
        mode: Mode,
        capabilities: Value,
        prompt_action: &'static str,
        on_prompt: Option<PromptCallback>,
    ) -> Self {
        let a = init_repo(1, "active_a_marker");
        let home = TempDir::new().expect("private daemon home");
        let control = ControlStateDir::new(home.path().to_path_buf());
        let daemon = spawn_daemon_at("127.0.0.1", &control)
            .await
            .expect("spawn private daemon");
        let session = connect_existing_session_at(
            a.path(),
            "codemode-confirmation-test",
            Some(std::process::id()),
            &control,
        )
        .await
        .expect("connect daemon session")
        .expect("daemon session available");
        let server = SymForgeServer::new_daemon_proxy(session.clone()).with_stdio_transport_lane();
        let client =
            StdioClient::connect(server, mode, capabilities, prompt_action, on_prompt).await;
        Self {
            a,
            b,
            _home: home,
            daemon,
            session,
            client,
        }
    }

    async fn finish(self) {
        self.client.close().await;
        let _ = self.session.close().await;
        let _ = self.daemon.shutdown_tx.send(());
    }
}

fn code_add(path: &Path) -> String {
    let path = serde_json::to_string(path.to_str().expect("UTF-8 fixture path")).unwrap();
    format!("index_folder(path={path}, add=True)")
}

async fn assert_four_tool_surface(client: &mut StdioClient) {
    let names = client.tools_list().await;
    assert_eq!(names, CODE_TOOLS, "Code Mode must list exactly four tools");
    assert!(!names.iter().any(|name| name == "index_folder"));
}

fn assert_legacy_prompt(case: &mut DaemonCase, expected_fragment: &str) {
    let prompts: Vec<&Value> = case
        .client
        .server_requests
        .iter()
        .filter(|request| request["method"] == "elicitation/create")
        .collect();
    assert_eq!(
        prompts.len(),
        1,
        "expected exactly one legacy elicitation prompt; got requests: {:?}",
        case.client.server_requests
    );
    let message = prompts[0]["params"]["message"]
        .as_str()
        .expect("elicitation prompt message");
    assert!(
        message.contains(expected_fragment),
        "prompt message {message:?} missing {expected_fragment:?}"
    );
}

fn assert_modern_input_required(result: &Value, expected_fragment: &str) -> (String, String) {
    assert_eq!(
        result["resultType"], "input_required",
        "expected modern input_required response: {result}"
    );
    assert!(
        result.get("isError").is_none(),
        "input_required must not be flattened into a complete error: {result}"
    );
    let request = &result["inputRequests"]["confirm"];
    assert_eq!(request["method"], "elicitation/create", "{result}");
    let message = request["params"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("input_required has no prompt message: {result}"));
    assert!(
        message.contains(expected_fragment),
        "input_required message {message:?} missing {expected_fragment:?}"
    );
    let state = result["requestState"]
        .as_str()
        .unwrap_or_else(|| panic!("input_required has no requestState: {result}"))
        .to_owned();
    (state, message.to_owned())
}

async fn status_rows(case: &mut DaemonCase) -> Vec<String> {
    let result = case
        .client
        .call_tool("status", json!({"detail": "projects"}), None)
        .await;
    assert!(
        !is_error(&result),
        "status failed: {}",
        result_text(&result)
    );
    result_text(&result)
        .lines()
        .filter(|line| line.contains(" root=") && line.contains(" name="))
        .map(str::to_owned)
        .collect()
}

fn active_rows(rows: &[String]) -> Vec<&String> {
    rows.iter()
        .filter(|row| row.contains(" active=yes"))
        .collect()
}

async fn assert_active_workspace_a(case: &mut DaemonCase) {
    let rows = status_rows(case).await;
    let active = active_rows(&rows);
    assert_eq!(active.len(), 1, "one active project expected: {rows:?}");
    assert!(
        row_matches_root(active[0], case.a.path()),
        "workspace A must remain active, got: {rows:?}"
    );
    assert!(
        active[0].contains(case.session.project_id()),
        "active row must carry A's project id {}: {rows:?}",
        case.session.project_id()
    );
    let projects = case.daemon.state.list_projects();
    assert!(
        projects
            .iter()
            .any(|project| same_path(Path::new(&project.canonical_root), case.a.path())),
        "daemon inventory must contain A: {projects:?}"
    );

    let read = case
        .client
        .call_tool(
            "code_execute",
            json!({"code": "search_symbols(query=\"active_a_marker\", kind=\"fn\")"}),
            None,
        )
        .await;
    assert!(
        !is_error(&read),
        "unqualified read failed: {}",
        result_text(&read)
    );
    let outcome = parse_code_json(&read);
    assert_eq!(outcome["status"], "ok", "{outcome}");
    let rows = outcome["value"].as_array().expect("search rows");
    assert_eq!(rows.len(), 1, "active read must find A's marker: {outcome}");
    assert_eq!(rows[0]["name"], "active_a_marker", "{outcome}");
    let receipt_root = outcome["receipts"][0]["project"]["canonical_root"]
        .as_str()
        .expect("read receipt root");
    assert!(
        same_path(Path::new(receipt_root), case.a.path()),
        "unqualified read receipt root must be A: {outcome}"
    );
    let receipt_id = outcome["receipts"][0]["project"]["project_id"]
        .as_str()
        .expect("read receipt project id");
    assert_eq!(receipt_id, case.session.project_id(), "{outcome}");
}

async fn assert_refused_and_b_untouched(case: &mut DaemonCase) {
    assert!(
        !case.b.path().join(".symforge").exists(),
        "refusal must not create B's state directory"
    );
    assert_git_clean("A after refusal", case.a.path());
    assert_git_clean("B after refusal", case.b.path());
    let projects = case.daemon.state.list_projects();
    assert_eq!(
        projects.len(),
        1,
        "refusal must not add a project: {projects:?}"
    );
    assert!(
        same_path(Path::new(&projects[0].canonical_root), case.a.path()),
        "only A may stay in daemon inventory: {projects:?}"
    );
    let rows = status_rows(case).await;
    assert_eq!(
        rows.len(),
        1,
        "refusal must not add a project row: {rows:?}"
    );
    assert!(
        row_matches_root(&rows[0], case.a.path()),
        "A must remain the only inventory row: {rows:?}"
    );
    assert!(rows[0].contains(" active=yes"), "{rows:?}");
}

async fn assert_accepted_inventory(case: &mut DaemonCase, b_project_id: &str) -> String {
    let rows = status_rows(case).await;
    assert_eq!(rows.len(), 2, "accepted add must show A and B: {rows:?}");
    let active = active_rows(&rows);
    assert_eq!(active.len(), 1, "one active project expected: {rows:?}");
    assert!(
        row_matches_root(active[0], case.a.path()),
        "A must remain active: {rows:?}"
    );
    let b_row = rows
        .iter()
        .find(|row| row_matches_root(row, case.b.path()))
        .unwrap_or_else(|| panic!("B missing from inventory: {rows:?}"));
    assert!(
        b_row.contains(b_project_id),
        "B row must carry returned project id {b_project_id}: {b_row}"
    );
    assert!(
        !b_row.contains(" active=yes"),
        "add=True must not activate B: {rows:?}"
    );
    let projects = case.daemon.state.list_projects();
    assert_eq!(
        projects.len(),
        2,
        "inventory must be A and B once: {projects:?}"
    );
    let b_projects: Vec<_> = projects
        .iter()
        .filter(|project| same_path(Path::new(&project.canonical_root), case.b.path()))
        .collect();
    assert_eq!(
        b_projects.len(),
        1,
        "B must be added exactly once: {projects:?}"
    );
    assert_eq!(b_projects[0].project_id, b_project_id);
    assert!(
        projects
            .iter()
            .any(|project| same_path(Path::new(&project.canonical_root), case.a.path())),
        "A must remain in inventory: {projects:?}"
    );
    assert!(case.b.path().join(".symforge").exists());
    assert_git_clean("A after accepted add", case.a.path());
    assert_git_clean("B after accepted add", case.b.path());
    b_row
        .split_whitespace()
        .find_map(|field| field.strip_prefix("generation="))
        .unwrap_or_else(|| panic!("B inventory row has no generation: {b_row}"))
        .to_owned()
}

fn assert_refusal_text(result: &Value, expected_fragments: &[&str]) {
    assert!(
        is_error(result),
        "expected a refusal result, got: {}",
        result_text(result)
    );
    let text = result_text(result);
    for fragment in expected_fragments {
        assert!(
            text.contains(fragment),
            "refusal text {text:?} missing {fragment:?}"
        );
    }
}

#[tokio::test]
async fn daemon_stdio_legacy_confirmation_matrix_and_limits() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    // Below the threshold with form support: no prompt.
    for (count, marker) in [(10, "b_ten_marker"), (1_000, "b_thousand_marker")] {
        let b = init_repo(count, marker);
        let mut case = DaemonCase::start(
            b,
            Mode::Legacy,
            json!({"elicitation": {"form": {}}}),
            "accept",
            None,
        )
        .await;
        assert_four_tool_surface(&mut case.client).await;
        let result = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code_add(case.b.path())}),
                None,
            )
            .await;
        assert!(
            case.client.server_requests.is_empty(),
            "{count} candidate files must not prompt: {:?}",
            case.client.server_requests
        );
        let b_id = indexed_project_id(&result);
        assert_accepted_inventory(&mut case, &b_id).await;
        assert_active_workspace_a(&mut case).await;
        case.finish().await;
    }

    // Over the threshold with form support, approved by the operator: no prompt.
    {
        let _approved = stel_surface_env::EnvVarGuard::set("SYMFORGE_CONFIRMATIONS", "never");
        let b = init_repo(1_001, "b_approved_marker");
        let mut case = DaemonCase::start(
            b,
            Mode::Legacy,
            json!({"elicitation": {"form": {}}}),
            "decline",
            None,
        )
        .await;
        let result = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code_add(case.b.path())}),
                None,
            )
            .await;
        assert!(
            case.client.server_requests.is_empty(),
            "an approved add must not prompt: {:?}",
            case.client.server_requests
        );
        let b_id = indexed_project_id(&result);
        assert_accepted_inventory(&mut case, &b_id).await;
        case.finish().await;
    }

    // Over the threshold without elicitation capability: no prompt, add works.
    {
        let b = init_repo(1_001, "b_no_cap_marker");
        let mut case = DaemonCase::start(b, Mode::Legacy, json!({}), "accept", None).await;
        assert_four_tool_surface(&mut case.client).await;
        let result = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code_add(case.b.path())}),
                None,
            )
            .await;
        assert!(
            case.client.server_requests.is_empty(),
            "no elicitation capability must not prompt: {:?}",
            case.client.server_requests
        );
        let b_id = indexed_project_id(&result);
        assert_accepted_inventory(&mut case, &b_id).await;
        assert_active_workspace_a(&mut case).await;
        case.finish().await;
    }

    // Both elicitation declarations prompt above 1,000 files and accept adds B
    // once while A stays active.
    for (capabilities, marker) in [
        (json!({"elicitation": {}}), "b_empty_cap_marker"),
        (json!({"elicitation": {"form": {}}}), "b_form_cap_marker"),
    ] {
        let b = init_repo(1_001, marker);
        let mut case = DaemonCase::start(b, Mode::Legacy, capabilities, "accept", None).await;
        assert_four_tool_surface(&mut case.client).await;
        let result = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code_add(case.b.path())}),
                None,
            )
            .await;
        assert_legacy_prompt(&mut case, MORE_THAN_1000);
        let b_id = indexed_project_id(&result);
        assert_accepted_inventory(&mut case, &b_id).await;
        assert_active_workspace_a(&mut case).await;
        case.finish().await;
    }

    // Entry-count limit: 10 source files but more than 4,000 inspected entries
    // reaches the inspection limit and still requires confirmation.
    {
        let b = entry_limit_repo();
        let mut case = DaemonCase::start(
            b,
            Mode::Legacy,
            json!({"elicitation": {"form": {}}}),
            "decline",
            None,
        )
        .await;
        let result = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code_add(case.b.path())}),
                None,
            )
            .await;
        assert_legacy_prompt(&mut case, "inspection limit");
        assert_refusal_text(&result, &["Confirmation was declined", "did not run"]);
        assert_refused_and_b_untouched(&mut case).await;
        case.finish().await;
    }
}

#[tokio::test]
async fn daemon_stdio_legacy_confirmation_decline_cancel_and_changed_target_leave_both_untouched() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    for (action, marker, phrase) in [
        ("decline", "b_decline_marker", "Confirmation was declined"),
        ("cancel", "b_cancel_marker", "Confirmation was canceled"),
    ] {
        let b = init_repo(1_001, marker);
        let mut case = DaemonCase::start(
            b,
            Mode::Legacy,
            json!({"elicitation": {"form": {}}}),
            action,
            None,
        )
        .await;
        let result = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code_add(case.b.path())}),
                None,
            )
            .await;
        assert_legacy_prompt(&mut case, MORE_THAN_1000);
        assert_refusal_text(&result, &[phrase, "did not run"]);
        assert_refused_and_b_untouched(&mut case).await;
        assert_active_workspace_a(&mut case).await;
        case.finish().await;
    }

    // Changed target while the legacy prompt is open: the accept answer must
    // not index the moved checkout.
    {
        let b = init_repo(1_001, "b_changed_marker");
        let target = b.path().to_path_buf();
        let moved_parent = TempDir::new().expect("moved checkout parent");
        let moved = moved_parent.path().join("checkout_b_moved");
        let moved_for_prompt = moved.clone();
        let on_prompt = Box::new(move |_message: &Value| {
            std::fs::rename(&target, &moved_for_prompt).expect("move target while prompt is open");
        });
        let mut case = DaemonCase::start(
            b,
            Mode::Legacy,
            json!({"elicitation": {"form": {}}}),
            "accept",
            Some(on_prompt),
        )
        .await;
        let result = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code_add(case.b.path())}),
                None,
            )
            .await;
        assert_legacy_prompt(&mut case, MORE_THAN_1000);
        assert_refusal_text(&result, &["target changed", "did not run"]);
        assert!(!case.b.path().exists(), "original B path should be moved");
        assert!(moved.exists(), "moved B should exist");
        assert!(
            !moved.join(".symforge").exists(),
            "changed target must not be indexed"
        );
        assert_git_clean("moved B after changed target", &moved);
        assert_git_clean("A after changed target", case.a.path());
        let projects = case.daemon.state.list_projects();
        assert_eq!(
            projects.len(),
            1,
            "changed target must not add B: {projects:?}"
        );
        assert!(same_path(
            Path::new(&projects[0].canonical_root),
            case.a.path()
        ));
        std::fs::rename(&moved, case.b.path()).expect("restore moved fixture path");
        assert_refused_and_b_untouched(&mut case).await;
        assert_active_workspace_a(&mut case).await;
        case.finish().await;
    }
}

#[tokio::test]
async fn daemon_stdio_modern_input_required_adds_once_keeps_a_active_and_handles_answers() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    // Modern inline protocol with no elicitation capability: add proceeds as
    // on legacy; no input_required.
    {
        let b = init_repo(1_001, "b_modern_control_marker");
        let mut case = DaemonCase::start(b, Mode::Modern, json!({}), "accept", None).await;
        assert_four_tool_surface(&mut case.client).await;
        let result = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code_add(case.b.path())}),
                None,
            )
            .await;
        assert_ne!(
            result["resultType"], "input_required",
            "without elicitation capability there is no prompt: {result}"
        );
        let b_id = indexed_project_id(&result);
        assert_accepted_inventory(&mut case, &b_id).await;
        assert_active_workspace_a(&mut case).await;
        case.finish().await;
    }

    // Empty elicitation capability: input_required, accept adds B once, replay
    // of the accepted state is refused without another add.
    {
        let b = init_repo(1_001, "b_modern_accept_marker");
        let mut case =
            DaemonCase::start(b, Mode::Modern, json!({"elicitation": {}}), "accept", None).await;
        assert_four_tool_surface(&mut case.client).await;
        let code = code_add(case.b.path());
        let first = case
            .client
            .call_tool("code_execute", json!({"code": code}), None)
            .await;
        let (state, _message) = assert_modern_input_required(&first, MORE_THAN_1000);
        assert!(
            !case.b.path().join(".symforge").exists(),
            "first input_required must not index B"
        );
        let retry = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code}),
                Some((&state, json!({"confirm": {"action": "accept"}}))),
            )
            .await;
        let b_id = indexed_project_id(&retry);
        let generation_before = assert_accepted_inventory(&mut case, &b_id).await;
        assert_active_workspace_a(&mut case).await;

        let replay = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code}),
                Some((&state, json!({"confirm": {"action": "accept"}}))),
            )
            .await;
        assert_refusal_text(&replay, &["expired or did not match", "did not run"]);
        let after_rows = status_rows(&mut case).await;
        assert_eq!(
            after_rows.len(),
            2,
            "replay must not add another row: {after_rows:?}"
        );
        let generation_after = after_rows
            .iter()
            .find(|row| row_matches_root(row, case.b.path()))
            .and_then(|row| {
                row.split_whitespace()
                    .find_map(|field| field.strip_prefix("generation="))
            })
            .expect("B generation after replay");
        assert_eq!(
            generation_after, generation_before,
            "replay must not reindex B"
        );
        assert_git_clean("B after replay", case.b.path());
        assert_git_clean("A after replay", case.a.path());
        assert_active_workspace_a(&mut case).await;
        case.finish().await;
    }

    // Form elicitation on modern: decline and cancel leave both trees and
    // inventory untouched.
    for (action, marker, phrase) in [
        (
            "decline",
            "b_modern_decline_marker",
            "Confirmation was declined",
        ),
        (
            "cancel",
            "b_modern_cancel_marker",
            "Confirmation was canceled",
        ),
    ] {
        let b = init_repo(1_001, marker);
        let mut case = DaemonCase::start(
            b,
            Mode::Modern,
            json!({"elicitation": {"form": {}}}),
            action,
            None,
        )
        .await;
        assert_four_tool_surface(&mut case.client).await;
        let code = code_add(case.b.path());
        let first = case
            .client
            .call_tool("code_execute", json!({"code": code}), None)
            .await;
        let (state, _message) = assert_modern_input_required(&first, MORE_THAN_1000);
        let retry = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code}),
                Some((&state, json!({"confirm": {"action": action}}))),
            )
            .await;
        assert_refusal_text(&retry, &[phrase, "did not run"]);
        assert_refused_and_b_untouched(&mut case).await;
        assert_active_workspace_a(&mut case).await;
        case.finish().await;
    }

    // Form elicitation on modern: moving the target after the prompt is issued
    // makes the retry's captured state unusable and indexes nothing.
    {
        let b = init_repo(1_001, "b_modern_changed_marker");
        let target = b.path().to_path_buf();
        let moved_parent = TempDir::new().expect("moved target parent");
        let moved = moved_parent.path().join("checkout_b_moved");
        let mut case = DaemonCase::start(
            b,
            Mode::Modern,
            json!({"elicitation": {"form": {}}}),
            "accept",
            None,
        )
        .await;
        let code = code_add(&target);
        let first = case
            .client
            .call_tool("code_execute", json!({"code": code}), None)
            .await;
        let (state, _message) = assert_modern_input_required(&first, MORE_THAN_1000);
        std::fs::rename(&target, &moved).expect("move target after input_required");
        let retry = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": code}),
                Some((&state, json!({"confirm": {"action": "accept"}}))),
            )
            .await;
        assert!(
            is_error(&retry),
            "changed target retry must be refused: {}",
            result_text(&retry)
        );
        assert!(
            !result_text(&retry).contains("Indexed ")
                && !result_text(&retry).contains("project_id="),
            "changed target must not index anything: {}",
            result_text(&retry)
        );
        assert!(!target.exists(), "original target path should be moved");
        assert!(moved.exists());
        assert!(!moved.join(".symforge").exists());
        assert_git_clean("moved B after modern changed target", &moved);
        assert_git_clean("A after modern changed target", case.a.path());
        let projects = case.daemon.state.list_projects();
        assert_eq!(
            projects.len(),
            1,
            "changed target must not add B: {projects:?}"
        );
        assert!(same_path(
            Path::new(&projects[0].canonical_root),
            case.a.path()
        ));
        std::fs::rename(&moved, &target).expect("restore moved target");
        assert_refused_and_b_untouched(&mut case).await;
        assert_active_workspace_a(&mut case).await;
        case.finish().await;
    }
}

#[tokio::test]
async fn daemon_stdio_modern_confirmation_refuses_enclosing_script_replay_and_handles_timeout() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    // A script with an earlier host operation must not become a retryable
    // whole-script confirmation; the recovery says to run index_folder by
    // itself, and nothing is added.
    {
        let b = init_repo(1_001, "b_enclosing_marker");
        let mut case = DaemonCase::start(
            b,
            Mode::Modern,
            json!({"elicitation": {"form": {}}}),
            "accept",
            None,
        )
        .await;
        let path = serde_json::to_string(case.b.path().to_str().unwrap()).unwrap();
        let code = format!(
            "before = search_symbols(query=\"active_a_marker\", kind=\"fn\")\nopened = index_folder(path={path}, add=True)\nopened"
        );
        let result = case
            .client
            .call_tool("code_execute", json!({"code": code}), None)
            .await;
        assert_ne!(
            result["resultType"], "input_required",
            "a script with earlier host operations must not become retryable: {result}"
        );
        assert!(result.get("requestState").is_none(), "{result}");
        let text = result_text(&result);
        assert!(
            text.contains("after earlier host operations")
                && text.contains("fresh code_execute call")
                && text.contains("did not run"),
            "missing recovery for enclosing script: {text}"
        );
        assert_refused_and_b_untouched(&mut case).await;
        assert_active_workspace_a(&mut case).await;

        // A retry that changes the enclosing script must not reuse the token.
        let code = code_add(case.b.path());
        let first = case
            .client
            .call_tool("code_execute", json!({"code": code}), None)
            .await;
        let (state, _message) = assert_modern_input_required(&first, MORE_THAN_1000);
        let tampered = format!("{code}\n\"tampered\"");
        let retry = case
            .client
            .call_tool(
                "code_execute",
                json!({"code": tampered}),
                Some((&state, json!({"confirm": {"action": "accept"}}))),
            )
            .await;
        assert_refusal_text(&retry, &["expired or did not match", "did not run"]);
        assert_refused_and_b_untouched(&mut case).await;
        assert_active_workspace_a(&mut case).await;
        case.finish().await;
    }
}

/// The probe timeout runs on its own runtime with a bounded shutdown: the
/// unreachable network link can leave the blocking probe thread stuck after
/// the five-second timeout, and that leaked thread must not hold up the suite.
#[test]
fn daemon_stdio_modern_probe_time_limit_becomes_confirmation() {
    #[cfg(windows)]
    {
        let Some(b) = timeout_repo() else {
            return;
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("probe-timeout runtime");
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(async {
                let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
                let _surface = stel_surface_env::set_symforge_surface("code");
                let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
                let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
                let slowlink = b.path().join("slowlink");
                let mut case = DaemonCase::start(
                    b,
                    Mode::Modern,
                    json!({"elicitation": {"form": {}}}),
                    "decline",
                    None,
                )
                .await;
                let code = code_add(case.b.path());
                let first = case
                    .client
                    .call_tool("code_execute", json!({"code": code}), None)
                    .await;
                let (state, _message) = assert_modern_input_required(&first, "time limit");
                let retry = case
                    .client
                    .call_tool(
                        "code_execute",
                        json!({"code": code}),
                        Some((&state, json!({"confirm": {"action": "decline"}}))),
                    )
                    .await;
                assert_refusal_text(&retry, &["Confirmation was declined", "did not run"]);
                assert_refused_and_b_untouched(&mut case).await;
                assert_active_workspace_a(&mut case).await;
                let _ = std::fs::remove_dir(&slowlink);
                case.finish().await;
            });
        }));
        runtime.shutdown_timeout(Duration::from_millis(100));
        if let Err(payload) = outcome {
            std::panic::resume_unwind(payload);
        }
    }
}

#[tokio::test]
async fn standalone_add_true_stays_daemon_only_without_a_modern_or_legacy_prompt() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    let a = init_repo(1, "active_a_marker");
    let b = init_repo(1_001, "b_standalone_marker");

    for mode in [Mode::Legacy, Mode::Modern] {
        let canonical = dunce::canonicalize(a.path()).expect("canonical A");
        let index = LiveIndex::load(&canonical).expect("load A");
        let server = SymForgeServer::new(
            index,
            "standalone-confirmation-test".to_owned(),
            Arc::new(Mutex::new(WatcherInfo::default())),
            Some(canonical),
            None,
        )
        .with_stdio_transport_lane();
        let mut client = StdioClient::connect(
            server,
            mode,
            json!({"elicitation": {"form": {}}}),
            "accept",
            None,
        )
        .await;
        assert_four_tool_surface(&mut client).await;
        let result = client
            .call_tool("code_execute", json!({"code": code_add(b.path())}), None)
            .await;
        assert!(
            client.server_requests.is_empty(),
            "standalone add=True must not send an elicitation request: {:?}",
            client.server_requests
        );
        assert_ne!(
            result["resultType"], "input_required",
            "standalone add=True must not issue modern input_required: {result}"
        );
        assert_refusal_text(
            &result,
            &["index_folder(add:true) requires the daemon", "repo_map("],
        );
        assert!(
            !b.path().join(".symforge").exists(),
            "standalone add=True must not index B"
        );
        assert_git_clean("B after standalone refusal", b.path());
        assert_git_clean("A after standalone refusal", a.path());
        client.close().await;
    }
}

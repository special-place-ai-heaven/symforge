//! #1047 probe: direct full-surface refusal status truth.
#![cfg(feature = "server")]

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::daemon::{
    CloseSessionResponse, DaemonHealth, OpenProjectRequest, OpenProjectResponse,
    connect_existing_session_at, spawn_daemon_at,
};
use symforge::domain::{ControlStateDir, RootCandidateSource, RootRequestMode, RootResolution};
use symforge::live_index::LiveIndex;
use symforge::protocol::SymForgeServer;
use symforge::protocol::result_status::{ReadOutcome, with_read_outcome_scope};
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf,
    WriteHalf,
};
use tokio::net::{TcpListener, TcpStream};

struct McpClient {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
    server: tokio::task::JoinHandle<()>,
    next_id: u64,
}

impl McpClient {
    async fn connect(server: SymForgeServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let service = rmcp::serve_server(server, server_io).await.expect("serve");
            let _ = service.waiting().await;
        });
        let (reader, writer) = tokio::io::split(client_io);
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            server,
            next_id: 1,
        };
        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "direct-refusal-test", "version": "0.1.0"},
                }),
            )
            .await;
        assert!(
            init.get("capabilities").is_some() && init.get("serverInfo").is_some(),
            "initialize failed: {init}"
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
            .expect("write MCP request");
        self.writer.flush().await.expect("flush MCP request");
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let line = tokio::time::timeout(Duration::from_secs(40), self.lines.next_line())
            .await
            .expect("MCP timeout")
            .expect("MCP stream")
            .expect("MCP line");
        let response: Value = serde_json::from_str(&line).expect("MCP JSON");
        assert_eq!(response["id"], id, "id mismatch: {response}");
        assert!(response["error"].is_null(), "MCP error: {response}");
        response["result"].clone()
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
            .await
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        drop(self.writer);
        drop(self.lines);
        let _ = self.server.await;
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = symforge::process_util::hidden_command("git")
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .current_dir(root)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn write_repo(root: &Path, relative: &str, text: &str) {
    std::fs::create_dir_all(root).expect("mkdir root");
    git(root, &["init", "-q", "-b", "main"]);
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, text).expect("write fixture");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "fixture"]);
}

fn standalone_server(root: &Path) -> SymForgeServer {
    let canonical = root.canonicalize().expect("canonical");
    let shared = LiveIndex::load(&canonical).expect("load index");
    SymForgeServer::new(
        shared,
        "direct-refusal-fixture".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(canonical),
        None,
    )
    .with_stdio_transport_lane()
}

fn result_text(result: &Value) -> String {
    result["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn outcome_class(result: &Value) -> Option<&str> {
    result
        .pointer("/_meta/symforge~1result_status/outcome_class")
        .and_then(Value::as_str)
}

fn refusal_problem(
    result: &Value,
    label: &str,
    allowed_classes: &[&str],
    expected_text: Option<&str>,
    required_fragments: &[&str],
) -> Option<String> {
    let text = result_text(result);
    let mut problems = Vec::new();
    if result.get("isError") != Some(&json!(true)) {
        problems.push(format!(
            "expected isError=true, got {:?}",
            result.get("isError")
        ));
    }
    match outcome_class(result) {
        Some(class) if allowed_classes.contains(&class) => {}
        Some(class) => problems.push(format!(
            "outcome_class={class:?}, expected one of {allowed_classes:?}"
        )),
        None => problems.push(format!(
            "missing matching result_status outcome_class; meta={:?}",
            result.get("_meta")
        )),
    }
    if let Some(expected) = expected_text
        && text != expected
    {
        problems.push(format!("text changed: got {text:?}, expected {expected:?}"));
    }
    for fragment in required_fragments {
        if !text.contains(fragment) {
            problems.push(format!(
                "missing text/recovery fragment {fragment:?} in {text:?}"
            ));
        }
    }
    (!problems.is_empty()).then(|| format!("{label}: {}", problems.join("; ")))
}

fn success_problem(result: &Value, label: &str) -> Option<String> {
    let text = result_text(result);
    let mut problems = Vec::new();
    if result.get("isError") != Some(&json!(false)) {
        problems.push(format!(
            "expected isError=false, got {:?}",
            result.get("isError")
        ));
    }
    if !text.starts_with("Indexed ") {
        problems.push(format!("expected Indexed success receipt, got {text:?}"));
    }
    if let Some(class) = outcome_class(result)
        && matches!(class, "invalid_request" | "internal_failure")
    {
        problems.push(format!("success carried error outcome_class={class:?}"));
    }
    (!problems.is_empty()).then(|| format!("{label}: {}", problems.join("; ")))
}

fn code_mode_refusal_problem(
    result: &Value,
    label: &str,
    required_fragments: &[&str],
) -> Option<String> {
    let text = result_text(result);
    let mut problems = Vec::new();
    if result.get("isError") != Some(&json!(true)) {
        problems.push(format!(
            "expected isError=true, got {:?}",
            result.get("isError")
        ));
    }
    match outcome_class(result) {
        Some("internal_failure") => {}
        other => problems.push(format!(
            "Code Mode outcome_class changed: got {other:?}, expected Some(\"internal_failure\")"
        )),
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(body) => {
            if body["status"] != json!("error") {
                problems.push(format!(
                    "expected JSON status=error, got {:?}",
                    body["status"]
                ));
            }
            if body["value"]["error"] != json!("tool_error") {
                problems.push(format!(
                    "expected value.error=tool_error, got {:?}",
                    body["value"]["error"]
                ));
            }
            let message = body["value"]["message"].as_str().unwrap_or_default();
            for fragment in required_fragments {
                if !message.contains(fragment) {
                    problems.push(format!(
                        "Code Mode message missing {fragment:?}: {message:?}"
                    ));
                }
            }
        }
        Err(error) => problems.push(format!("code_execute body is not JSON ({error}): {text}")),
    }
    (!problems.is_empty()).then(|| format!("{label}: {}", problems.join("; ")))
}

fn daemon_port_file(control: &ControlStateDir) -> std::path::PathBuf {
    symforge::paths::control_state_path(control, "daemon").join(
        symforge::paths::os_tagged_runtime_file_name("daemon", "port"),
    )
}

async fn wait_for_daemon_shutdown(port: u16, port_file: &Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let port_file_exists = port_file.exists();
        if !port_file_exists && TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "daemon shutdown did not finish within 15s: port={port}, port_file={} exists={port_file_exists}, port_refused=false",
                port_file.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_direct_index_folder_refusals_are_typed_and_successes_stay_success() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let _autospawn = stel_surface_env::EnvVarGuard::set("SYMFORGE_DAEMON_AUTOSPAWN", "off");
    let full_surface = stel_surface_env::set_symforge_surface("full");

    let root = TempDir::new().expect("root");
    let home = root.path().join("home");
    let sibling = root.path().join("sibling");
    write_repo(&home, "src/home.rs", "pub fn home_marker() {}\n");
    write_repo(&sibling, "src/sibling.rs", "pub fn sibling_marker() {}\n");
    let credential = root.path().join("credential_parent").join(".aws");
    std::fs::create_dir_all(&credential).expect("create credential fixture");
    std::fs::write(credential.join("credentials"), "fixture").expect("write credential fixture");

    let mut failures = Vec::new();
    let server = standalone_server(&home);
    let mut client = McpClient::connect(server).await;

    let add_refusal = client
        .call(
            "index_folder",
            json!({"path": sibling.display().to_string(), "add": true}),
        )
        .await;
    if let Some(problem) = refusal_problem(
        &add_refusal,
        "standalone add:true",
        &["invalid_request"],
        Some(
            "index_folder(add:true) requires the daemon. Omit add to index the folder and make it active.",
        ),
        &[],
    ) {
        failures.push(problem);
    }
    if sibling.join(".symforge").exists() {
        failures.push(
            "standalone add:true refusal must not create .symforge in the target".to_string(),
        );
    }

    let missing_path = root.path().join("missing-dir");
    let missing_refusal = client
        .call(
            "index_folder",
            json!({"path": missing_path.display().to_string()}),
        )
        .await;
    if let Some(problem) = refusal_problem(
        &missing_refusal,
        "standalone missing directory",
        &["invalid_request"],
        Some(&format!("Path does not exist: {}", missing_path.display())),
        &[],
    ) {
        failures.push(problem);
    }

    let credential_refusal = client
        .call(
            "index_folder",
            json!({"path": credential.display().to_string()}),
        )
        .await;
    if let Some(problem) = refusal_problem(
        &credential_refusal,
        "standalone credential directory",
        &["invalid_request"],
        None,
        &[
            "Refused to index credential directory",
            "A credential store (.aws, .kube, .ssh, .gnupg, .docker, .config/gcloud) is never indexed.",
        ],
    ) {
        failures.push(problem);
    }

    let open = client
        .call(
            "index_folder",
            json!({"path": sibling.display().to_string()}),
        )
        .await;
    if let Some(problem) = success_problem(&open, "standalone open success") {
        failures.push(problem);
    }
    let refresh = client
        .call(
            "index_folder",
            json!({"path": sibling.display().to_string()}),
        )
        .await;
    if let Some(problem) = success_problem(&refresh, "standalone refresh success") {
        failures.push(problem);
    }

    let invalid_retrieve = client
        .call("symforge_retrieve", json!({"hash": "zzzz"}))
        .await;
    if let Some(problem) = refusal_problem(
        &invalid_retrieve,
        "symforge_retrieve invalid hash",
        &["invalid_request"],
        Some("CCR retrieve: invalid hash (expected 12 hex chars)"),
        &[],
    ) {
        failures.push(problem);
    }
    client.close().await;

    let unbound = SymForgeServer::new(
        LiveIndex::empty(),
        "unbound".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        None,
        None,
    )
    .with_stdio_transport_lane();
    let mut unbound_client = McpClient::connect(unbound).await;
    let checkpoint_refusal = unbound_client.call("checkpoint_now", json!({})).await;
    if let Some(problem) = refusal_problem(
        &checkpoint_refusal,
        "checkpoint_now no root",
        &["internal_failure"],
        Some("Checkpoint failed: no repository root configured."),
        &[],
    ) {
        failures.push(problem);
    }
    unbound_client.close().await;

    drop(full_surface);
    let _code_surface = stel_surface_env::set_symforge_surface("code");
    let code_server = standalone_server(&home);
    let mut code_client = McpClient::connect(code_server).await;
    let code_add = code_client
        .call(
            "code_execute",
            json!({"code": format!("index_folder(path={:?}, add=True)", sibling.display().to_string())}),
        )
        .await;
    if let Some(problem) = code_mode_refusal_problem(
        &code_add,
        "Code Mode standalone add:true",
        &["index_folder(add:true) requires the daemon", "repo_map("],
    ) {
        failures.push(problem);
    }
    code_client.close().await;

    assert!(
        failures.is_empty(),
        "direct standalone refusal-status failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_backed_index_folder_successes_refusal_and_code_mode_stay_truthful() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let _autospawn = stel_surface_env::EnvVarGuard::set("SYMFORGE_DAEMON_AUTOSPAWN", "off");
    let full_surface = stel_surface_env::set_symforge_surface("full");

    let root = TempDir::new().expect("root");
    let home = root.path().join("home");
    let sibling = root.path().join("sibling");
    let third = root.path().join("third");
    write_repo(&home, "src/home.rs", "pub fn home_marker() {}\n");
    write_repo(&sibling, "src/sibling.rs", "pub fn sibling_marker() {}\n");
    write_repo(&third, "src/third.rs", "pub fn third_marker() {}\n");

    let daemon_home = TempDir::new().expect("daemon home");
    let control = ControlStateDir::new(daemon_home.path().to_path_buf());
    let mut daemon = Some(
        spawn_daemon_at("127.0.0.1", &control)
            .await
            .expect("daemon"),
    );
    let session = connect_existing_session_at(
        &home,
        "direct-refusal-test",
        Some(std::process::id()),
        &control,
    )
    .await
    .expect("connect")
    .expect("session");
    let dead_session = session.clone();
    let server = SymForgeServer::new_daemon_proxy(session).with_stdio_transport_lane();
    let mut client = McpClient::connect(server).await;

    let mut failures = Vec::new();
    let addition = client
        .call(
            "index_folder",
            json!({"path": sibling.display().to_string(), "add": true}),
        )
        .await;
    if let Some(problem) = success_problem(&addition, "daemon addition success") {
        failures.push(problem);
    } else if !result_text(&addition).contains("(added to working set)") {
        failures.push(format!(
            "daemon addition success lost its working-set receipt: {:?}",
            result_text(&addition)
        ));
    }
    let sibling_listed = daemon
        .as_ref()
        .expect("daemon running")
        .state
        .list_projects()
        .iter()
        .any(|project| project.project_name == "sibling");
    if !sibling_listed {
        failures.push("daemon addition success did not list sibling".to_string());
    }

    let open = client
        .call(
            "index_folder",
            json!({"path": sibling.display().to_string()}),
        )
        .await;
    if let Some(problem) = success_problem(&open, "daemon open success") {
        failures.push(problem);
    } else if !result_text(&open).contains("active_project=") {
        failures.push(format!(
            "daemon open success lost its activation receipt: {:?}",
            result_text(&open)
        ));
    }
    let refresh = client
        .call(
            "index_folder",
            json!({"path": sibling.display().to_string()}),
        )
        .await;
    if let Some(problem) = success_problem(&refresh, "daemon refresh success") {
        failures.push(problem);
    }
    let home_open = client
        .call("index_folder", json!({"path": home.display().to_string()}))
        .await;
    if let Some(problem) = success_problem(&home_open, "daemon return-home success") {
        failures.push(problem);
    }

    let handle = daemon.take().expect("daemon handle");
    let port = handle.port;
    let port_file = daemon_port_file(&control);
    let _ = handle.shutdown_tx.send(());
    wait_for_daemon_shutdown(port, &port_file).await;

    let dead_refusal = client
        .call("index_folder", json!({"path": third.display().to_string()}))
        .await;
    let canonical_third = std::fs::canonicalize(&third).expect("canonical third");
    let expected_dead_text = format!(
        "index_folder refused: the daemon is unreachable, and a local fallback would destructively replace this connection's home index with '{}'. Unqualified reads continue to serve the local home fallback; restore the daemon connection and retry.",
        canonical_third.display()
    );
    if let Some(problem) = refusal_problem(
        &dead_refusal,
        "daemon unreachable refusal",
        &["invalid_request", "internal_failure"],
        Some(&expected_dead_text),
        &[
            "Unqualified reads continue to serve the local home fallback",
            "restore the daemon connection and retry",
        ],
    ) {
        failures.push(problem);
    }
    client.close().await;

    drop(full_surface);
    let _code_surface = stel_surface_env::set_symforge_surface("code");
    let dead_code_server =
        SymForgeServer::new_daemon_proxy(dead_session).with_stdio_transport_lane();
    let mut dead_code_client = McpClient::connect(dead_code_server).await;
    let code_dead = dead_code_client
        .call(
            "code_execute",
            json!({"code": format!("index_folder(path={:?}, add=True)", third.display().to_string())}),
        )
        .await;
    if let Some(problem) = code_mode_refusal_problem(
        &code_dead,
        "Code Mode daemon unreachable",
        &[
            "daemon_transport",
            "index_folder was not sent to the daemon",
            "safe to retry",
        ],
    ) {
        failures.push(problem);
    }
    dead_code_client.close().await;

    assert!(
        failures.is_empty(),
        "daemon-backed refusal-status failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_index_folder_post_dispatch_connection_loss_is_outcome_unknown_without_retry() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let _autospawn = stel_surface_env::EnvVarGuard::set("SYMFORGE_DAEMON_AUTOSPAWN", "off");
    let full_surface = stel_surface_env::set_symforge_surface("full");

    let root = TempDir::new().expect("root");
    let home = root.path().join("home");
    let target = root.path().join("target");
    write_repo(&home, "src/home.rs", "pub fn home_marker() {}\n");
    write_repo(&target, "src/target.rs", "pub fn target_marker() {}\n");

    let daemon = spawn_connection_closing_daemon().await;
    let session = connect_existing_session_at(
        &home,
        "direct-refusal-test",
        Some(std::process::id()),
        &daemon.control_state(),
    )
    .await
    .expect("connect to closing fake daemon")
    .expect("fake daemon session");
    assert_eq!(session.port(), Some(daemon.port));
    let server = SymForgeServer::new_daemon_proxy(session).with_stdio_transport_lane();
    let mut client = McpClient::connect(server).await;

    let result = client
        .call(
            "index_folder",
            json!({"path": target.display().to_string()}),
        )
        .await;
    let expected_text = "Error: daemon_transport: index_folder may have reached the daemon before the connection was lost; outcome unknown (the operation may have run). The write was not retried automatically. Check repository state before trying again.";
    let failures = refusal_problem(
        &result,
        "daemon index_folder dropped connection after dispatch",
        &["internal_failure"],
        Some(expected_text),
        &[],
    )
    .into_iter()
    .collect::<Vec<_>>();
    let index_folder_requests = daemon.index_folder_requests.load(Ordering::SeqCst);

    client.close().await;
    daemon.shutdown().await;
    drop(full_surface);

    assert!(
        failures.is_empty(),
        "daemon connection-loss outcome failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
    assert_eq!(
        index_folder_requests, 1,
        "after an ambiguous index_folder connection loss the proxy must send exactly one request and never retry automatically"
    );
}

// ---------------------------------------------------------------------------
// #1051 daemon-path refusal typing: daemon answers that are transient/retryable
// must be Unavailable, not InvalidRequest; exact stub text is preserved.
// ---------------------------------------------------------------------------

const FAKE_DAEMON_REVISION_HEADER: &str = "x-symforge-code-query-revision";
const FAKE_DAEMON_REVISION: &str = "8";
const FAKE_DAEMON_SESSION_ID: &str = "fake-session-1051";

#[derive(Clone)]
struct FakeDaemonState {
    body: String,
}

fn fake_daemon_revision_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        FAKE_DAEMON_REVISION_HEADER,
        HeaderValue::from_static(FAKE_DAEMON_REVISION),
    );
    headers
}

async fn fake_daemon_health() -> impl IntoResponse {
    let executable_path = std::env::current_exe()
        .expect("current test executable path")
        .to_string_lossy()
        .into_owned();
    (
        fake_daemon_revision_headers(),
        Json(DaemonHealth {
            project_count: 1,
            session_count: 1,
            stale_sessions: 0,
            daemon_version: env!("CARGO_PKG_VERSION").to_string(),
            executable_path,
            auth_required: true,
            pid: Some(std::process::id()),
            started_at_unix_secs: None,
        }),
    )
}

async fn fake_daemon_open(Json(request): Json<OpenProjectRequest>) -> impl IntoResponse {
    let canonical = std::fs::canonicalize(&request.project_root).expect("canonical fake root");
    let binding = match symforge::discovery::resolve_root_candidate(
        &canonical,
        RootCandidateSource::McpClientRoot,
        RootRequestMode::Automatic,
    ) {
        RootResolution::Bound(binding) => binding,
        other => panic!("fake daemon fixture root did not bind: {other:?}"),
    };
    let project_name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("fixture")
        .to_string();
    (
        fake_daemon_revision_headers(),
        Json(OpenProjectResponse {
            project_id: binding.root_id.0,
            session_id: FAKE_DAEMON_SESSION_ID.to_string(),
            project_name,
            canonical_root: canonical.to_string_lossy().into_owned(),
            session_count: 1,
        }),
    )
}

async fn fake_daemon_tool(State(state): State<FakeDaemonState>) -> impl IntoResponse {
    state.body
}

async fn fake_daemon_close() -> impl IntoResponse {
    (
        fake_daemon_revision_headers(),
        Json(CloseSessionResponse {
            session_id: FAKE_DAEMON_SESSION_ID.to_string(),
            project_id: String::new(),
            remaining_sessions: 0,
            project_removed: true,
        }),
    )
}

struct FakeDaemon {
    home: TempDir,
    port: u16,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl FakeDaemon {
    fn control_state(&self) -> ControlStateDir {
        ControlStateDir::new(self.home.path().to_path_buf())
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = self.join.await;
    }
}

async fn spawn_fake_daemon(body: &str) -> FakeDaemon {
    let home = TempDir::new().expect("fake daemon home");
    let control = ControlStateDir::new(home.path().to_path_buf());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind fake daemon");
    let port = listener.local_addr().expect("fake daemon addr").port();
    let daemon_dir = symforge::paths::control_state_path(&control, "daemon");
    std::fs::create_dir_all(&daemon_dir).expect("create fake daemon control directory");
    std::fs::write(
        daemon_dir.join(symforge::paths::os_tagged_runtime_file_name(
            "daemon", "port",
        )),
        port.to_string(),
    )
    .expect("write fake daemon port file");
    let app = Router::new()
        .route("/health", get(fake_daemon_health))
        .route("/v1/sessions/open", post(fake_daemon_open))
        .route(
            "/v1/sessions/{session_id}/tools/{tool_name}",
            post(fake_daemon_tool),
        )
        .route("/v1/sessions/{session_id}", delete(fake_daemon_close))
        .with_state(FakeDaemonState {
            body: body.to_string(),
        });
    let (tx, rx) = tokio::sync::oneshot::channel();
    let join = tokio::spawn(async move {
        let shutdown = async {
            let _ = rx.await;
        };
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await
            .expect("fake daemon serve");
    });
    FakeDaemon {
        home,
        port,
        shutdown: Some(tx),
        join,
    }
}

struct ConnectionClosingDaemon {
    home: TempDir,
    port: u16,
    index_folder_requests: Arc<AtomicUsize>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl ConnectionClosingDaemon {
    fn control_state(&self) -> ControlStateDir {
        ControlStateDir::new(self.home.path().to_path_buf())
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = self.join.await;
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    const HEADER_LIMIT: usize = 1024 * 1024;
    let mut buffer = Vec::new();
    let header_end = loop {
        if buffer.len() > HEADER_LIMIT {
            return None;
        }
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers = std::str::from_utf8(&buffer[..header_end]).ok()?;
    let mut lines = headers.split("\r\n");
    let request_line = lines.next()?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next()?.to_string();
    let path = request_parts.next()?.to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().ok()?;
        }
    }
    let mut body = buffer[header_end..].to_vec();
    while body.len() < content_length {
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Some((method, path, body))
}

async fn write_fake_daemon_json(stream: &mut TcpStream, status: &str, payload: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{FAKE_DAEMON_REVISION_HEADER}: {FAKE_DAEMON_REVISION}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn handle_connection_closing_daemon_request(
    stream: &mut TcpStream,
    index_folder_requests: &Arc<AtomicUsize>,
) {
    let Some((method, path, body)) = read_http_request(stream).await else {
        return;
    };
    let path_only = path.split('?').next().unwrap_or(&path);
    match (method.as_str(), path_only) {
        ("GET", "/health") => {
            let executable_path = std::env::current_exe()
                .expect("current test executable path")
                .to_string_lossy()
                .into_owned();
            let health = DaemonHealth {
                project_count: 1,
                session_count: 1,
                stale_sessions: 0,
                daemon_version: env!("CARGO_PKG_VERSION").to_string(),
                executable_path,
                auth_required: true,
                pid: Some(std::process::id()),
                started_at_unix_secs: None,
            };
            write_fake_daemon_json(
                stream,
                "200 OK",
                &serde_json::to_string(&health).expect("serialize fake daemon health"),
            )
            .await;
        }
        ("POST", "/v1/sessions/open") => {
            let request: OpenProjectRequest = match serde_json::from_slice(&body) {
                Ok(request) => request,
                Err(error) => {
                    write_fake_daemon_json(
                        stream,
                        "400 Bad Request",
                        &json!({"error": format!("bad open request: {error}")}).to_string(),
                    )
                    .await;
                    return;
                }
            };
            let canonical = match std::fs::canonicalize(&request.project_root) {
                Ok(path) => path,
                Err(error) => {
                    write_fake_daemon_json(
                        stream,
                        "400 Bad Request",
                        &json!({"error": format!("bad project root: {error}")}).to_string(),
                    )
                    .await;
                    return;
                }
            };
            let binding = match symforge::discovery::resolve_root_candidate(
                &canonical,
                RootCandidateSource::McpClientRoot,
                RootRequestMode::Automatic,
            ) {
                RootResolution::Bound(binding) => binding,
                _ => {
                    write_fake_daemon_json(
                        stream,
                        "400 Bad Request",
                        "{\"error\":\"fake daemon root did not bind\"}",
                    )
                    .await;
                    return;
                }
            };
            let project_name = canonical
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("fixture")
                .to_string();
            let opened = OpenProjectResponse {
                project_id: binding.root_id.0,
                session_id: FAKE_DAEMON_SESSION_ID.to_string(),
                project_name,
                canonical_root: canonical.to_string_lossy().into_owned(),
                session_count: 1,
            };
            write_fake_daemon_json(
                stream,
                "200 OK",
                &serde_json::to_string(&opened).expect("serialize fake daemon open"),
            )
            .await;
        }
        ("POST", path) if path.ends_with("/tools/index_folder") => {
            index_folder_requests.fetch_add(1, Ordering::SeqCst);
            // Deliberately send no response. Dropping the stream closes the
            // connection after the request bytes were received, so the proxy
            // must treat the write as possibly delivered.
        }
        ("DELETE", path) if path.starts_with("/v1/sessions/") => {
            let closed = CloseSessionResponse {
                session_id: FAKE_DAEMON_SESSION_ID.to_string(),
                project_id: String::new(),
                remaining_sessions: 0,
                project_removed: true,
            };
            write_fake_daemon_json(
                stream,
                "200 OK",
                &serde_json::to_string(&closed).expect("serialize fake daemon close"),
            )
            .await;
        }
        _ => {
            write_fake_daemon_json(
                stream,
                "404 Not Found",
                "{\"error\":\"unexpected fake daemon request\"}",
            )
            .await;
        }
    }
}

async fn spawn_connection_closing_daemon() -> ConnectionClosingDaemon {
    let home = TempDir::new().expect("fake daemon home");
    let control = ControlStateDir::new(home.path().to_path_buf());
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind closing fake daemon");
    let port = listener.local_addr().expect("fake daemon addr").port();
    let daemon_dir = symforge::paths::control_state_path(&control, "daemon");
    std::fs::create_dir_all(&daemon_dir).expect("create fake daemon control directory");
    std::fs::write(daemon_port_file(&control), port.to_string())
        .expect("write fake daemon port file");
    let index_folder_requests = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&index_folder_requests);
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let join = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _addr)) = accepted else {
                        break;
                    };
                    let requests = Arc::clone(&requests);
                    tasks.spawn(async move {
                        handle_connection_closing_daemon_request(&mut stream, &requests).await;
                    });
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
        drop(listener);
        while tasks.join_next().await.is_some() {}
    });
    ConnectionClosingDaemon {
        home,
        port,
        index_folder_requests,
        shutdown: Some(tx),
        join,
    }
}

async fn run_daemon_refusal_case(
    label: &str,
    stub_body: &str,
    expected_retryable: bool,
) -> Vec<String> {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let _autospawn = stel_surface_env::EnvVarGuard::set("SYMFORGE_DAEMON_AUTOSPAWN", "off");
    let full_surface = stel_surface_env::set_symforge_surface("full");

    let root = TempDir::new().expect("root");
    let home = root.path().join("home");
    let target = root.path().join("target");
    write_repo(&home, "src/home.rs", "pub fn home_marker() {}\n");
    write_repo(&target, "src/target.rs", "pub fn target_marker() {}\n");

    let fake = spawn_fake_daemon(stub_body).await;
    let mut failures = Vec::new();
    let session = connect_existing_session_at(
        &home,
        "direct-refusal-test",
        Some(std::process::id()),
        &fake.control_state(),
    )
    .await
    .expect("connect to fake daemon");
    let Some(session) = session else {
        failures.push(format!("{label}: fake daemon session was not available"));
        fake.shutdown().await;
        return failures;
    };
    if session.port() != Some(fake.port) {
        failures.push(format!(
            "{label}: session connected to port {:?}, expected {}",
            session.port(),
            fake.port
        ));
    }

    let direct_server = SymForgeServer::new_daemon_proxy(session).with_stdio_transport_lane();
    let direct_probe = direct_server.clone();
    let mut client = McpClient::connect(direct_server).await;
    let result = client
        .call(
            "index_folder",
            json!({"path": target.display().to_string(), "add": true}),
        )
        .await;
    if let Some(problem) =
        refusal_problem(&result, label, &["internal_failure"], Some(stub_body), &[])
    {
        failures.push(problem);
    }

    let (direct_body, recorded) = with_read_outcome_scope(async {
        direct_probe
            .dispatch_tool_for_tests(
                "index_folder",
                json!({"path": target.display().to_string(), "add": true}),
            )
            .await
    })
    .await;
    if direct_body != stub_body {
        failures.push(format!(
            "{label}: direct handler text changed: got {direct_body:?}, expected {stub_body:?}"
        ));
    }
    let expected = ReadOutcome::Unavailable {
        retryable: expected_retryable,
    };
    if recorded != Some(expected) {
        failures.push(format!(
            "{label}: recorded ReadOutcome={recorded:?}, expected Some({expected:?})"
        ));
    }

    client.close().await;
    fake.shutdown().await;
    drop(full_surface);
    failures
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_loading_refusal_is_retryable_unavailable_not_invalid_request() {
    let loading_body = "Index is loading... Check status and retry the same call shortly.";
    let failures = run_daemon_refusal_case("daemon loading refusal", loading_body, true).await;
    assert!(
        failures.is_empty(),
        "daemon loading refusal status failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_idempotency_refusal_is_unavailable_not_invalid_request() {
    let idempotency_body = "Idempotency unavailable: durable process control state is unavailable.";
    let failures =
        run_daemon_refusal_case("daemon idempotency refusal", idempotency_body, false).await;
    assert!(
        failures.is_empty(),
        "daemon idempotency refusal status failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

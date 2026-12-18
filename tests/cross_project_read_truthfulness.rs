//! #1034: direct cross-project reads on the full daemon surface must report
//! truthfully. Each read verb is exercised through a real MCP duplex client
//! in front of a private daemon with project A active and project B added
//! additively (a separate Git root, not active).
//!
//! The response body is checked together with `isError` and the typed
//! `symforge/result_status.outcome_class`, so a correct answer cannot be marked
//! `internal_failure` and a real failure stays a typed error.
#![cfg(feature = "server")]

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use symforge::daemon::{
    DaemonHandle, DaemonSessionClient, connect_existing_session_at, spawn_daemon_at,
};
use symforge::domain::ControlStateDir;
use symforge::protocol::SymForgeServer;
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};

const A_SOURCE: &str = r#"pub fn shared_symbol_alpha() -> i32 {
    1
}

pub fn shared_anchor() -> i32 {
    10
}

pub fn alpha_only_target() -> i32 {
    20
}

pub fn alpha_caller() -> i32 {
    let _ = shared_anchor();
    let label = "shared_label_1034";
    shared_symbol_alpha() + alpha_only_target() + label.len() as i32
}
"#;

const B_SOURCE: &str = r#"pub fn shared_symbol_beta() -> i32 {
    1
}

pub fn shared_anchor() -> i32 {
    10
}

pub fn sibling_target() -> i32 {
    20
}

pub fn beta_caller() -> i32 {
    let _ = shared_anchor();
    let _ = sibling_target();
    let label = "shared_label_1034 beta_only_label_1034";
    shared_symbol_beta() + label.len() as i32
}
"#;

const A_DOC: &str =
    "# Alpha knowledge 1034\n\nQuartz boundary alpha_knowledge_1034 shared_knowledge_1034.\n";
const B_DOC: &str =
    "# Beta knowledge 1034\n\nQuartz boundary beta_knowledge_1034 shared_knowledge_1034.\n";

// ---------------------------------------------------------------------------
// MCP duplex client
// ---------------------------------------------------------------------------

struct ToolReply {
    text: String,
    raw: Value,
}

impl ToolReply {
    fn is_error(&self) -> bool {
        self.raw
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    fn outcome_class(&self) -> Option<&str> {
        self.raw
            .get("_meta")?
            .get("symforge/result_status")?
            .get("outcome_class")?
            .as_str()
    }
}

struct McpClient {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
    server: tokio::task::JoinHandle<()>,
    next_id: u64,
}

impl McpClient {
    async fn connect(server: SymForgeServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let service = rmcp::serve_server(server, server_io)
                .await
                .expect("serve MCP");
            let _ = service.waiting().await;
        });
        let (reader, writer) = tokio::io::split(client_io);
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            server: server_task,
            next_id: 1,
        };
        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "cross-project-read-truthfulness", "version": "0.1.0"},
                }),
            )
            .await;
        assert!(init.get("result").is_some(), "initialize failed: {init}");
        let _ = client
            .write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        client
    }

    async fn write(&mut self, request: Value) -> std::io::Result<()> {
        self.writer
            .write_all(format!("{request}\n").as_bytes())
            .await?;
        self.writer.flush().await
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await
            .expect("write MCP request");
        let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
            .await
            .expect("MCP response timeout")
            .expect("MCP response stream")
            .expect("MCP response line");
        let response: Value = serde_json::from_str(&line).expect("decode MCP response");
        assert_eq!(response["id"], id, "MCP response id mismatch: {response}");
        response
    }

    async fn call(&mut self, name: &str, arguments: Value) -> ToolReply {
        let response = self
            .request("tools/call", json!({"name": name, "arguments": arguments}))
            .await;
        let result = response
            .get("result")
            .unwrap_or_else(|| panic!("MCP tools/call {name} returned error: {response}"));
        let mut text = String::new();
        if let Some(blocks) = result.get("content").and_then(Value::as_array) {
            for block in blocks {
                if let Some(chunk) = block.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(chunk);
                }
            }
        }
        ToolReply {
            text,
            raw: result.clone(),
        }
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        drop(self.writer);
        drop(self.lines);
        let _ = self.server.await;
    }
}

// ---------------------------------------------------------------------------
// Private daemon + two-project fixture
// ---------------------------------------------------------------------------

fn run_git(project: &Path, args: &[&str]) {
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
        .current_dir(project)
        .output()
        .expect("run git for fixture repository");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_fixture_repo(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().expect("fixture repository");
    for (relative, text) in files {
        let path = dir.path().join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture parent");
        }
        std::fs::write(&path, text).expect("write fixture file");
    }
    run_git(dir.path(), &["init", "-q"]);
    run_git(dir.path(), &["add", "-A"]);
    run_git(dir.path(), &["commit", "-q", "-m", "fixture baseline"]);
    dir
}

fn token_after<'a>(text: &'a str, prefix: &str) -> &'a str {
    let start = text
        .find(prefix)
        .unwrap_or_else(|| panic!("expected `{prefix}` in {text}"))
        + prefix.len();
    text[start..]
        .split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ')' | '('))
        .next()
        .expect("token")
}

async fn wait_for_port_closed(port: u16) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "daemon port {port} did not close within 5s"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct Harness {
    _project_a: TempDir,
    _project_b: TempDir,
    _daemon_home: TempDir,
    _home_guard: stel_surface_env::EnvVarGuard,
    _surface_guard: stel_surface_env::EnvVarGuard,
    daemon: Option<DaemonHandle>,
    port: u16,
    session: DaemonSessionClient,
    mcp: McpClient,
    a_id: String,
    b_id: String,
}

impl Harness {
    async fn start() -> Self {
        let project_a = write_fixture_repo(&[
            ("src/alpha_file_1034.rs", A_SOURCE),
            ("docs/alpha_doc_1034.md", A_DOC),
        ]);
        let project_b = write_fixture_repo(&[
            ("src/beta_file_1034.rs", B_SOURCE),
            ("docs/beta_doc_1034.md", B_DOC),
        ]);
        let daemon_home = TempDir::new().expect("daemon home");
        let home_guard = stel_surface_env::EnvVarGuard::set(
            "SYMFORGE_HOME",
            daemon_home.path().to_str().expect("utf8 daemon home"),
        );
        let surface_guard = stel_surface_env::EnvVarGuard::set("SYMFORGE_SURFACE", "full");
        let control_state = ControlStateDir::new(daemon_home.path().to_path_buf());
        let daemon = spawn_daemon_at("127.0.0.1", &control_state)
            .await
            .expect("spawn private daemon");
        let port = daemon.port;
        let session = connect_existing_session_at(
            project_a.path(),
            "cross-project-read-truthfulness-test",
            Some(std::process::id()),
            &control_state,
        )
        .await
        .expect("connect session")
        .expect("session available");
        let server = SymForgeServer::new_daemon_proxy(session.clone()).with_stdio_transport_lane();
        let mut mcp = McpClient::connect(server).await;

        let index_a = mcp
            .call(
                "index_folder",
                json!({"path": project_a.path().display().to_string()}),
            )
            .await;
        assert!(
            !index_a.is_error() && index_a.text.contains("Indexed"),
            "index project A failed: is_error={} text={}",
            index_a.is_error(),
            index_a.text
        );
        let a_id = token_after(&index_a.text, "active_project=").to_string();

        let index_b = mcp
            .call(
                "index_folder",
                json!({
                    "path": project_b.path().display().to_string(),
                    "add": true,
                }),
            )
            .await;
        assert!(
            !index_b.is_error() && index_b.text.contains("added to working set"),
            "additive index project B failed: is_error={} text={}",
            index_b.is_error(),
            index_b.text
        );
        let b_id = token_after(&index_b.text, "symforge_edit(project=").to_string();
        assert_ne!(a_id, b_id, "project A and B must be distinct projects");

        Self {
            _project_a: project_a,
            _project_b: project_b,
            _daemon_home: daemon_home,
            _home_guard: home_guard,
            _surface_guard: surface_guard,
            daemon: Some(daemon),
            port,
            session,
            mcp,
            a_id,
            b_id,
        }
    }

    async fn call(&mut self, tool: &str, arguments: Value) -> ToolReply {
        self.mcp.call(tool, arguments).await
    }

    async fn finish(mut self) {
        self.mcp.close().await;
        let _ = self.session.close().await;
        if let Some(daemon) = self.daemon.take() {
            let _ = daemon.shutdown_tx.send(());
        }
        wait_for_port_closed(self.port).await;
    }
}

// ---------------------------------------------------------------------------
// Assertion helpers
// ---------------------------------------------------------------------------

fn truthful_error(
    reply: &ToolReply,
    label: &str,
    is_error: bool,
    allowed_classes: &[&str],
) -> Option<String> {
    if reply.raw.get("isError") != Some(&json!(is_error)) {
        return Some(format!(
            "{label}: expected isError={is_error}; outcome={:?} text={}",
            reply.outcome_class(),
            reply.text
        ));
    }
    let Some(class) = reply.outcome_class() else {
        return Some(format!(
            "{label}: missing symforge/result_status outcome_class: {}",
            reply.text
        ));
    };
    if !allowed_classes.contains(&class) {
        return Some(format!(
            "{label}: expected outcome_class in {allowed_classes:?}, got {class:?}; is_error={} text={}",
            reply.is_error(),
            reply.text
        ));
    }
    None
}

fn found_error(reply: &ToolReply, label: &str) -> Option<String> {
    truthful_error(reply, label, false, &["found"])
}

fn empty_error(reply: &ToolReply, label: &str, allowed_classes: &[&str]) -> Option<String> {
    truthful_error(reply, label, false, allowed_classes)
}

fn project_sections_error(
    reply: &ToolReply,
    label: &str,
    a_id: &str,
    b_id: &str,
) -> Option<String> {
    let mut missing = Vec::new();
    for id in [a_id, b_id] {
        if !reply.text.contains(&format!("project: {id}")) {
            missing.push(id);
        }
    }
    (!missing.is_empty()).then(|| {
        format!(
            "{label}: missing project section header(s) {missing:?}: {}",
            reply.text
        )
    })
}

fn finish_case_errors(errors: Vec<String>) {
    if !errors.is_empty() {
        panic!(
            "{} checks failed:\n{}",
            errors.len(),
            errors.join("\n---\n")
        );
    }
}

/// Every direct read verb with its target-B result arguments, a no-match
/// argument pair, and a shared-target marker pair for `projects:[A,B]`.
struct ToolCase {
    tool: &'static str,
    b_result: Value,
    b_no_match: Value,
    multi_result: Value,
    multi_no_match: Value,
    active_result: Value,
    active_no_match: Value,
    result_marker: &'static str,
    multi_markers: &'static [&'static str],
    forbidden_b_marker: &'static str,
    single_no_match_marker: &'static str,
    multi_no_match_marker: &'static str,
    active_no_match_marker: &'static str,
    empty_classes: &'static [&'static str],
}

fn cases() -> Vec<ToolCase> {
    vec![
        ToolCase {
            tool: "find_references",
            b_result: json!({"name": "sibling_target"}),
            b_no_match: json!({"name": "absent_symbol_1034_zz"}),
            multi_result: json!({"name": "shared_anchor"}),
            multi_no_match: json!({"name": "absent_symbol_1034_zz"}),
            active_result: json!({"name": "alpha_only_target"}),
            active_no_match: json!({"name": "absent_symbol_1034_zz"}),
            result_marker: "beta_file_1034.rs",
            multi_markers: &["alpha_file_1034.rs", "beta_file_1034.rs"],
            forbidden_b_marker: "alpha_file_1034.rs",
            single_no_match_marker: "No references",
            multi_no_match_marker: "No references",
            active_no_match_marker: "No references found",
            empty_classes: &["empty_result", "not_found"],
        },
        ToolCase {
            tool: "search_symbols",
            b_result: json!({"query": "sibling_target"}),
            b_no_match: json!({"query": "absent_symbol_1034_zz"}),
            multi_result: json!({"query": "shared_symbol"}),
            multi_no_match: json!({"query": "absent_symbol_1034_zz"}),
            active_result: json!({"query": "alpha_only_target"}),
            active_no_match: json!({"query": "absent_symbol_1034_zz"}),
            result_marker: "beta_file_1034.rs",
            multi_markers: &["alpha_file_1034.rs", "beta_file_1034.rs"],
            forbidden_b_marker: "alpha_file_1034.rs",
            single_no_match_marker: "No symbols",
            multi_no_match_marker: "No symbols",
            active_no_match_marker: "No symbols matching",
            empty_classes: &["empty_result"],
        },
        ToolCase {
            tool: "search_text",
            b_result: json!({"query": "beta_only_label_1034"}),
            b_no_match: json!({"query": "absent_text_1034_zz"}),
            multi_result: json!({"query": "shared_label_1034"}),
            multi_no_match: json!({"query": "absent_text_1034_zz"}),
            active_result: json!({"query": "alpha_only_target"}),
            active_no_match: json!({"query": "absent_text_1034_zz"}),
            result_marker: "beta_file_1034.rs",
            multi_markers: &["alpha_file_1034.rs", "beta_file_1034.rs"],
            forbidden_b_marker: "alpha_file_1034.rs",
            single_no_match_marker: "No text matches",
            multi_no_match_marker: "No text matches",
            active_no_match_marker: "No matches for",
            empty_classes: &["empty_result"],
        },
        ToolCase {
            tool: "search_files",
            b_result: json!({"query": "beta_file_1034"}),
            b_no_match: json!({"query": "alpha_file_1034"}),
            multi_result: json!({"query": "file_1034"}),
            multi_no_match: json!({"query": "absent_file_1034_zz"}),
            active_result: json!({"query": "alpha_file_1034"}),
            active_no_match: json!({"query": "absent_file_1034_zz"}),
            result_marker: "beta_file_1034.rs",
            multi_markers: &["alpha_file_1034.rs", "beta_file_1034.rs"],
            forbidden_b_marker: "alpha_file_1034.rs",
            single_no_match_marker: "No indexed source files matching",
            multi_no_match_marker: "No files matching",
            active_no_match_marker: "No indexed source files matching",
            empty_classes: &["empty_result", "not_found"],
        },
        ToolCase {
            tool: "search_knowledge",
            b_result: json!({"query": "beta_knowledge_1034"}),
            b_no_match: json!({"query": "alpha_knowledge_1034"}),
            multi_result: json!({"query": "shared_knowledge_1034"}),
            multi_no_match: json!({"query": "absent_knowledge_1034_zz"}),
            active_result: json!({"query": "alpha_knowledge_1034"}),
            active_no_match: json!({"query": "absent_knowledge_1034_zz"}),
            result_marker: "beta_doc_1034.md",
            multi_markers: &["alpha_doc_1034.md", "beta_doc_1034.md"],
            forbidden_b_marker: "alpha_doc_1034.md",
            single_no_match_marker: "No match:",
            multi_no_match_marker: "No match:",
            active_no_match_marker: "No match:",
            empty_classes: &["empty_result"],
        },
        ToolCase {
            tool: "review_knowledge",
            b_result: json!({"mode": "document", "path": "docs/beta_doc_1034.md"}),
            b_no_match: json!({"mode": "summary", "path_prefix": "docs/absent_1034/"}),
            multi_result: json!({"mode": "summary"}),
            multi_no_match: json!({"mode": "summary", "path_prefix": "docs/absent_1034/"}),
            active_result: json!({"mode": "document", "path": "docs/alpha_doc_1034.md"}),
            active_no_match: json!({"mode": "summary", "path_prefix": "docs/absent_1034/"}),
            result_marker: "beta_doc_1034.md",
            multi_markers: &["summary.total=1"],
            forbidden_b_marker: "alpha_doc_1034.md",
            single_no_match_marker: "summary.total=0",
            multi_no_match_marker: "summary.total=0",
            active_no_match_marker: "summary.total=0",
            empty_classes: &["empty_result", "found"],
        },
    ]
}

fn with_project(mut args: Value, project: &str) -> Value {
    args.as_object_mut()
        .expect("object args")
        .insert("project".to_string(), json!(project));
    args
}

fn with_projects(mut args: Value, projects: &[&str]) -> Value {
    args.as_object_mut()
        .expect("object args")
        .insert("projects".to_string(), json!(projects));
    args
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cross_project_single_target_reads_with_results_are_found() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let mut harness = Harness::start().await;
    let b_id = harness.b_id.clone();
    let mut errors = Vec::new();

    for case in cases() {
        let label = format!("{} project B result", case.tool);
        let reply = harness
            .call(case.tool, with_project(case.b_result, &b_id))
            .await;
        if let Some(error) = found_error(&reply, &label) {
            errors.push(error);
        }
        if !reply.text.contains(case.result_marker) {
            errors.push(format!(
                "{label}: expected marker {:?} in {}",
                case.result_marker, reply.text
            ));
        }
        if reply.text.contains(case.forbidden_b_marker) {
            errors.push(format!(
                "{label}: B-targeted read leaked A content {:?}: {}",
                case.forbidden_b_marker, reply.text
            ));
        }
        if reply.text.contains("internal_failure") {
            errors.push(format!(
                "{label}: response text mentions internal_failure: {}",
                reply.text
            ));
        }
    }

    // `search_files` has a single-project routed spelling and a cross-project
    // set spelling; the one-element set must take the cross-project branch and
    // still report the B result as found.
    let b_result = cases()
        .into_iter()
        .find(|case| case.tool == "search_files")
        .expect("search_files case")
        .b_result;
    let reply = harness
        .call("search_files", with_projects(b_result, &[b_id.as_str()]))
        .await;
    if let Some(error) = found_error(&reply, "search_files projects=[B] result") {
        errors.push(error);
    }
    if !reply.text.contains("beta_file_1034.rs") {
        errors.push(format!(
            "search_files projects=[B] result: missing beta_file_1034.rs: {}",
            reply.text
        ));
    }

    finish_case_errors(errors);
    harness.finish().await;
}

#[tokio::test]
async fn cross_project_multi_target_reads_return_both_projects_and_are_found() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let mut harness = Harness::start().await;
    let a_id = harness.a_id.clone();
    let b_id = harness.b_id.clone();
    let selector = [a_id.as_str(), b_id.as_str()];
    let mut errors = Vec::new();

    for case in cases() {
        let label = format!("{} projects=[A,B] result", case.tool);
        let reply = harness
            .call(case.tool, with_projects(case.multi_result, &selector))
            .await;
        if let Some(error) = found_error(&reply, &label) {
            errors.push(error);
        }
        if let Some(error) = project_sections_error(&reply, &label, &a_id, &b_id) {
            errors.push(error);
        }
        for marker in case.multi_markers {
            if !reply.text.contains(marker) {
                errors.push(format!("{label}: expected {:?} in {}", marker, reply.text));
            }
        }
        if reply.text.contains("internal_failure") {
            errors.push(format!(
                "{label}: response text mentions internal_failure: {}",
                reply.text
            ));
        }
    }

    finish_case_errors(errors);
    harness.finish().await;
}

#[tokio::test]
async fn cross_project_no_match_reads_report_empty_without_error_flag() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let mut harness = Harness::start().await;
    let a_id = harness.a_id.clone();
    let b_id = harness.b_id.clone();
    let selector = [a_id.as_str(), b_id.as_str()];
    let mut errors = Vec::new();

    for case in cases() {
        let single = harness
            .call(case.tool, with_project(case.b_no_match.clone(), &b_id))
            .await;
        let label = format!("{} project B no-match", case.tool);
        if let Some(error) = empty_error(&single, &label, case.empty_classes) {
            errors.push(error);
        }
        if !single.text.contains(case.single_no_match_marker) {
            errors.push(format!(
                "{label}: expected {:?} in {}",
                case.single_no_match_marker, single.text
            ));
        }
        if single.text.contains(case.result_marker) {
            errors.push(format!(
                "{label}: no-match response unexpectedly contains {:?}: {}",
                case.result_marker, single.text
            ));
        }

        let multi = harness
            .call(
                case.tool,
                with_projects(case.multi_no_match.clone(), &selector),
            )
            .await;
        let label = format!("{} projects=[A,B] no-match", case.tool);
        if let Some(error) = empty_error(&multi, &label, case.empty_classes) {
            errors.push(error);
        }
        if !multi.text.contains(case.multi_no_match_marker) {
            errors.push(format!(
                "{label}: expected {:?} in {}",
                case.multi_no_match_marker, multi.text
            ));
        }
        if multi.text.contains(case.result_marker) {
            errors.push(format!(
                "{label}: no-match response unexpectedly contains {:?}: {}",
                case.result_marker, multi.text
            ));
        }
    }

    // The one-element set spelling for search_files must also take the
    // cross-project branch for its no-match outcome.
    let search_files = cases()
        .into_iter()
        .find(|case| case.tool == "search_files")
        .expect("search_files case");
    let reply = harness
        .call(
            "search_files",
            with_projects(search_files.b_no_match, &[b_id.as_str()]),
        )
        .await;
    if let Some(error) = empty_error(
        &reply,
        "search_files projects=[B] no-match",
        search_files.empty_classes,
    ) {
        errors.push(error);
    }
    if !reply.text.contains("No files matching") {
        errors.push(format!(
            "search_files projects=[B] no-match: expected 'No files matching' in {}",
            reply.text
        ));
    }

    finish_case_errors(errors);
    harness.finish().await;
}

#[tokio::test]
async fn active_project_reads_are_unchanged() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let mut harness = Harness::start().await;
    let a_id = harness.a_id.clone();
    let b_id = harness.b_id.clone();
    let mut errors = Vec::new();

    for case in cases() {
        let found_label = format!("{} active A result", case.tool);
        let found = harness.call(case.tool, case.active_result).await;
        if let Some(error) = found_error(&found, &found_label) {
            errors.push(error);
        }
        if !found.text.contains("alpha_file_1034.rs") && !found.text.contains("alpha_doc_1034.md") {
            errors.push(format!("{found_label}: missing A content: {}", found.text));
        }
        if found.text.contains("beta_file_1034.rs") || found.text.contains("beta_doc_1034.md") {
            errors.push(format!(
                "{found_label}: active A read leaked B content: {}",
                found.text
            ));
        }
        if found.text.contains(&format!("project: {a_id}"))
            || found.text.contains(&format!("project: {b_id}"))
        {
            errors.push(format!(
                "{found_label}: active single-project read must not render cross-project headers: {}",
                found.text
            ));
        }

        let empty_label = format!("{} active A no-match", case.tool);
        let empty = harness.call(case.tool, case.active_no_match).await;
        if let Some(error) = empty_error(&empty, &empty_label, case.empty_classes) {
            errors.push(error);
        }
        if !empty.text.contains(case.active_no_match_marker) {
            errors.push(format!(
                "{empty_label}: expected {:?} in {}",
                case.active_no_match_marker, empty.text
            ));
        }
        if empty.text.contains(case.result_marker) {
            errors.push(format!(
                "{empty_label}: active no-match unexpectedly contains {:?}: {}",
                case.result_marker, empty.text
            ));
        }
    }

    finish_case_errors(errors);
    harness.finish().await;
}

#[tokio::test]
async fn cross_project_real_failures_are_typed_errors_not_internal_failure() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let mut harness = Harness::start().await;
    let b_id = harness.b_id.clone();
    let missing_project = "project-missing-1034";
    let mut errors = Vec::new();

    // Invalid selector: `project` and `projects` together are a usage error.
    for case in cases() {
        let mut args = case.b_result.clone();
        let object = args.as_object_mut().expect("object args");
        object.insert("project".to_string(), json!(b_id));
        object.insert("projects".to_string(), json!([b_id]));
        let reply = harness.call(case.tool, args).await;
        if let Some(error) = truthful_error(
            &reply,
            &format!("{} invalid selector", case.tool),
            true,
            &["invalid_request"],
        ) {
            errors.push(error);
        }
    }

    // Missing project: every read verb that accepts a project selector must
    // surface invalid_request.
    for case in cases() {
        let reply = harness
            .call(
                case.tool,
                with_project(case.b_no_match.clone(), missing_project),
            )
            .await;
        if let Some(error) = truthful_error(
            &reply,
            &format!("{} missing project", case.tool),
            true,
            &["invalid_request"],
        ) {
            errors.push(error);
        }
    }

    // Knowledge validation error before routing stays invalid_request.
    let knowledge_validation = harness
        .call(
            "search_knowledge",
            json!({"query": "shared_knowledge_1034", "project": b_id, "projects": [b_id]}),
        )
        .await;
    if let Some(error) = truthful_error(
        &knowledge_validation,
        "search_knowledge invalid selector",
        true,
        &["invalid_request"],
    ) {
        errors.push(error);
    }
    let knowledge_error = harness
        .call(
            "review_knowledge",
            json!({
                "mode": "document",
                "path": "docs/absent_1034.md",
                "project": b_id,
            }),
        )
        .await;
    if let Some(error) = truthful_error(
        &knowledge_error,
        "review_knowledge missing document",
        true,
        &["invalid_request"],
    ) {
        errors.push(error);
    }

    finish_case_errors(errors);
    harness.finish().await;
}

#[tokio::test]
async fn code_execute_cross_project_results_stay_unchanged() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let mut harness = Harness::start().await;
    let b_id = harness.b_id.clone();

    let reply = harness
        .call(
            "code_execute",
            json!({
                "code": "hits = search_symbols(query=\"sibling_target\", kind=\"fn\")\nhits",
                "project": b_id,
            }),
        )
        .await;
    assert!(
        !reply.is_error(),
        "code_execute project B failed: outcome={:?} text={}",
        reply.outcome_class(),
        reply.text
    );
    assert!(
        reply.text.contains("sibling_target") && reply.text.contains("beta_file_1034.rs"),
        "code_execute project B must return B's symbol: {}",
        reply.text
    );
    assert!(
        !reply.text.contains("alpha_file_1034.rs"),
        "code_execute project B leaked A content: {}",
        reply.text
    );
    assert!(
        !reply.text.contains("internal_failure"),
        "code_execute project B reported internal_failure: {}",
        reply.text
    );

    harness.finish().await;
}

//! #1052: search_symbols reports the real number of partly parsed in-scope files
//! and its MCP answer warns that files in the searched scope were only partly
//! parsed (naming them), without contradicting structural search_text.
#![cfg(feature = "server")]

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::live_index::LiveIndex;
use symforge::process_util::hidden_command;
use symforge::protocol::SymForgeServer;
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn git(root: &Path, args: &[&str]) {
    let output = hidden_command("git")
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
}

fn tracked_repo(files: &[(&str, &str)]) -> TempDir {
    let repo = tempfile::tempdir().unwrap();
    for (relative, source) in files {
        let path = repo.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "fixture"]);
    repo
}

const GOOD_SOURCE: &str = "pub fn batch_item() {}\npub fn batch_item_two() {}\n";

fn partial_fixture() -> TempDir {
    tracked_repo(&[
        ("src/broken_a.rs", "pub fn broken_target() { let x = ;\n"),
        ("src/broken_b.rs", "pub fn batch_item_broken( {\n"),
        ("src/good.rs", GOOD_SOURCE),
        // Outside path_prefix="src": must not be counted for an src-scoped search.
        ("other/broken_c.rs", "pub fn outside_broken( {\n"),
    ])
}

fn clean_fixture() -> TempDir {
    tracked_repo(&[("src/good.rs", GOOD_SOURCE)])
}

fn run_code(repo: &TempDir, script: &str) -> Value {
    let home = tempfile::tempdir().unwrap();
    let output = hidden_command(env!("CARGO_BIN_EXE_symforge"))
        .args(["code", "run", "-c", script, "--root"])
        .arg(repo.path())
        .env("SYMFORGE_NO_DAEMON", "1")
        .env("SYMFORGE_HOME", home.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn notice_for(output: &Value, call: u64) -> Option<&Value> {
    output["notices"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["call"] == json!(call)))
}

fn unparsed_for(output: &Value, call: u64) -> u64 {
    notice_for(output, call)
        .and_then(|notice| notice["unparsed_files"].as_u64())
        .unwrap_or(0)
}

fn has_partial_parse_warning(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("partly parsed") || lower.contains("partially parsed")
}

#[tokio::test]
async fn code_mode_search_symbols_reports_partly_parsed_in_scope_files() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let partial = partial_fixture();
    let output = run_code(
        &partial,
        r#"
hits = search_symbols(query="batch_item", path_prefix="src", limit=1)
miss = search_symbols(query="broken_target", path_prefix="src")
structural = search_text(query="fn $N() { $$$ }", structural=True, path_prefix="src")
{"hits": [hit["name"] for hit in hits], "miss": miss, "structural": structural}
"#,
    );
    assert_eq!(
        output["value"]["hits"].as_array().map(Vec::len),
        Some(1),
        "sanity: limit=1 keeps one matching symbol: {output}"
    );
    assert_eq!(
        output["value"]["miss"],
        json!([]),
        "broken_target exists only in a partly parsed file: {output}"
    );

    let hits_notice = notice_for(&output, 1).unwrap_or_else(|| {
        panic!("search_symbols hits call must emit a completeness notice: {output}")
    });
    assert_eq!(
        hits_notice["unparsed_files"],
        json!(2),
        "search_symbols(query=batch_item, limit=1) must report the two partly parsed in-scope files: {output}"
    );
    assert_eq!(
        hits_notice["omitted_rows_inexact"],
        json!(true),
        "a notice with partly parsed files has inexact omission counts: {output}"
    );

    let miss_notice = notice_for(&output, 2).unwrap_or_else(|| {
        panic!(
            "zero-hit search_symbols must emit a notice for partly parsed in-scope files: {output}"
        )
    });
    assert_eq!(
        miss_notice["unparsed_files"],
        json!(2),
        "zero-hit search_symbols(query=broken_target) must report the two partly parsed in-scope files: {output}"
    );

    let structural_notice = notice_for(&output, 3).unwrap_or_else(|| {
        panic!("structural search_text must emit a notice for partly parsed files: {output}")
    });
    assert_eq!(
        structural_notice["unparsed_files"],
        json!(2),
        "structural search_text and search_symbols must agree on the scoped count: {output}"
    );
}

#[tokio::test]
async fn code_mode_clean_fixture_reports_no_partial_parse_notice() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let clean = clean_fixture();
    let output = run_code(
        &clean,
        r#"
hits = search_symbols(query="batch_item", path_prefix="src", limit=1)
structural = search_text(query="fn $N() { $$$ }", structural=True, path_prefix="src")
{"hits": [hit["name"] for hit in hits], "structural": structural}
"#,
    );
    assert_eq!(
        output["value"]["hits"].as_array().map(Vec::len),
        Some(1),
        "sanity: limit=1 keeps one matching symbol: {output}"
    );
    assert_eq!(
        unparsed_for(&output, 1),
        0,
        "clean search_symbols must not report partly parsed files: {output}"
    );
    assert_eq!(
        unparsed_for(&output, 2),
        0,
        "clean structural search_text must not report partly parsed files: {output}"
    );
    assert!(
        !has_partial_parse_warning(&output.to_string()),
        "clean fixture must not raise a false partial-parse warning: {output}"
    );
}

fn standalone_server(root: &Path) -> SymForgeServer {
    let canonical = root.canonicalize().expect("canonical");
    let shared = LiveIndex::load(&canonical).expect("load index");
    SymForgeServer::new(
        shared,
        "partial-parse-fixture".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(canonical),
        None,
    )
    .with_stdio_transport_lane()
}

struct McpClient {
    lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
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
                    "clientInfo": {"name": "partial-parse-test", "version": "0.1.0"},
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_mcp_search_symbols_warns_with_partly_parsed_in_scope_paths() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let _autospawn = stel_surface_env::EnvVarGuard::set("SYMFORGE_DAEMON_AUTOSPAWN", "off");
    let _surface = stel_surface_env::set_symforge_surface("full");

    let partial = partial_fixture();
    let server = standalone_server(partial.path());
    let mut client = McpClient::connect(server).await;

    for (label, query) in [("hits", "batch_item"), ("zero-hit", "broken_target")] {
        let result = client
            .call(
                "search_symbols",
                json!({"query": query, "path_prefix": "src"}),
            )
            .await;
        assert_eq!(result["isError"], json!(false), "{label}: {result}");
        let text = result_text(&result);
        assert!(
            has_partial_parse_warning(&text),
            "{label} answer must warn that files in scope were only partly parsed: {text}"
        );
        for path in ["src/broken_a.rs", "src/broken_b.rs"] {
            assert!(
                text.contains(path),
                "{label} answer must name partly parsed in-scope path {path}: {text}"
            );
        }
        assert!(
            !text.contains("other/broken_c.rs"),
            "{label} answer must not name a partly parsed file outside path_prefix=src: {text}"
        );
    }
    client.close().await;

    let clean = clean_fixture();
    let server = standalone_server(clean.path());
    let mut client = McpClient::connect(server).await;
    for (label, query) in [
        ("clean hits", "batch_item"),
        ("clean zero-hit", "broken_target"),
    ] {
        let result = client
            .call(
                "search_symbols",
                json!({"query": query, "path_prefix": "src"}),
            )
            .await;
        assert_eq!(result["isError"], json!(false), "{label}: {result}");
        let text = result_text(&result);
        assert!(
            !has_partial_parse_warning(&text),
            "{label} clean answer must not warn about partly parsed files: {text}"
        );
    }
    client.close().await;
}

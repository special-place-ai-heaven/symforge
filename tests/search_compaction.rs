//! Search compaction integration (011 US3).

#![cfg(feature = "server")]

use std::fs;
use std::path::PathBuf;

use serde_json::json;
use symforge::live_index::LiveIndex;
use symforge::protocol::SymForgeServer;
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    server: SymForgeServer,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("src")).expect("src dir");
        let mut body = String::from("fn main() {}\n");
        body.push_str("fn disk_error() { log::error!(\"ERROR: disk full\"); }\n");
        body.push_str("fn retry_failed() { log::error!(\"ERROR: retry failed\"); }\n");
        for i in 0..50 {
            body.push_str(&format!("fn helper_{i}() {{ let x = {i}; }}\n"));
        }
        fs::write(root.join("src/lib.rs"), &body).expect("write lib.rs");

        let shared = LiveIndex::load(&root).expect("LiveIndex::load");
        let server = SymForgeServer::new(
            shared,
            "search_compaction_test".to_string(),
            std::sync::Arc::new(parking_lot::Mutex::new(WatcherInfo::default())),
            Some(root),
            None,
        );
        Self { _dir: dir, server }
    }
}

#[tokio::test]
async fn search_text_compaction_preserves_error_lines_and_discloses_truncation() {
    let fixture = Fixture::new();
    let out = fixture
        .server
        .dispatch_tool_for_tests(
            "search_text",
            json!({
                "query": "fn",
                "limit": 500,
                "max_per_file": 50
            }),
        )
        .await;
    assert!(
        out.contains("ERROR: disk") || out.contains("ERROR: retry"),
        "expected error lines preserved: {out}"
    );
    assert!(
        out.contains("omitted") || out.contains("more"),
        "expected truncation disclosure: {out}"
    );
}

fn server_at(root: PathBuf) -> SymForgeServer {
    let shared = LiveIndex::load(&root).expect("load");
    SymForgeServer::new(
        shared,
        "search_compaction_caps".to_string(),
        std::sync::Arc::new(parking_lot::Mutex::new(WatcherInfo::default())),
        Some(root),
        None,
    )
}

#[tokio::test]
async fn search_text_file_cap_applies_only_when_the_caller_passes_no_limit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root: PathBuf = dir.path().to_path_buf();
    fs::create_dir_all(root.join("src")).expect("src dir");
    for i in 0..30 {
        fs::write(
            root.join(format!("src/file_{i:02}.rs")),
            format!("fn match_me_{i}() {{}}\n"),
        )
        .expect("write");
    }
    let server = server_at(root);
    let file_headers = |out: &str| out.lines().filter(|l| l.starts_with("src/file_")).count();

    let default_caps = server
        .dispatch_tool_for_tests("search_text", json!({ "query": "match_me" }))
        .await;
    assert_eq!(file_headers(&default_caps), 20, "{default_caps}");

    let explicit_limit = server
        .dispatch_tool_for_tests("search_text", json!({ "query": "match_me", "limit": 500 }))
        .await;
    assert_eq!(file_headers(&explicit_limit), 30, "{explicit_limit}");
}

#[tokio::test]
async fn search_text_explicit_max_per_file_raises_the_per_file_cap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root: PathBuf = dir.path().to_path_buf();
    fs::create_dir_all(root.join("src")).expect("src dir");
    let body: String = (0..30)
        .map(|i| format!("pub fn r{i}() {{ let row_probe = {i}; }}\n"))
        .collect();
    fs::write(root.join("src/rows.rs"), body).expect("write");
    let server = server_at(root);
    let rows = |out: &str| {
        out.lines()
            .filter(|l| l.contains("let row_probe ="))
            .count()
    };

    let explicit = server
        .dispatch_tool_for_tests(
            "search_text",
            json!({ "query": "row_probe", "max_per_file": 30 }),
        )
        .await;
    assert_eq!(rows(&explicit), 30, "{explicit}");

    let default_caps = server
        .dispatch_tool_for_tests("search_text", json!({ "query": "row_probe" }))
        .await;
    assert_eq!(rows(&default_caps), 5, "{default_caps}");
}

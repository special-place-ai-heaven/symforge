//! Direct Code Mode reads of a file holding a secret value answer on every lane,
//! with the value masked and no withheld notice.
#![cfg(feature = "server")]

use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::codemode::{CodeModeRunner, LocalCodeBackend};
use symforge::live_index::LiveIndex;
use symforge::process_util::hidden_command;
use symforge::protocol::SymForgeServer;
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;

const PATH: &str = "fixture.py";
const SYMBOL: &str = "get_symbol(path=\"fixture.py\", name=\"callback\")";
const FILE: &str = "file_content(path=\"fixture.py\")";

fn fixture() -> (TempDir, String) {
    let root = TempDir::new().expect("fixture");
    let canary = ["Qm7XkR2v", "Tz9WbN4p", "Ls8HdJ3c"].concat();
    std::fs::write(
        root.path().join(PATH),
        format!("password = \"{canary}\"\n\ndef callback():\n    return 42\n"),
    )
    .expect("write fixture");
    (root, canary)
}

fn assert_masked_answer(envelope: &Value, canary: &str) {
    let serialized = envelope.to_string();
    assert!(!serialized.contains(canary), "source canary was disclosed");
    assert!(
        serialized.contains("return 42"),
        "the rest of the file must be served: {serialized}"
    );
    assert!(
        !serialized.contains("policy_withheld") && !serialized.contains("\"withheld\""),
        "a masked file is not withheld: {serialized}"
    );
}

#[test]
fn local_direct_reads_answer_masked() {
    let (root, canary) = fixture();
    std::fs::write(root.path().join("plain.py"), "def plain():\n    pass\n").unwrap();
    let backend = LocalCodeBackend::open_read_only(root.path()).expect("open index");
    for code in [
        SYMBOL.to_string(),
        FILE.to_string(),
        format!("[{SYMBOL}, {FILE}]"),
        "get_symbol(targets=[{'path':'fixture.py','name':'callback'}, {'path':'plain.py','name':'plain'}])"
            .to_string(),
    ] {
        let outcome = CodeModeRunner::default().execute(&code, &backend);
        assert_masked_answer(&serde_json::to_value(outcome).unwrap(), &canary);
    }
    for code in [
        "file_context(path=\"fixture.py\")",
        "symbol_context(path=\"fixture.py\", name=\"callback\")",
        "inspect_match(path=\"fixture.py\", line=1)",
    ] {
        let outcome = serde_json::to_value(CodeModeRunner::default().execute(code, &backend))
            .unwrap()
            .to_string();
        assert!(!outcome.contains(&canary), "{code}: {outcome}");
        assert!(!outcome.contains("policy_withheld"), "{code}: {outcome}");
    }
}

#[test]
fn cli_direct_reads_answer_masked() {
    let (root, canary) = fixture();
    let home = TempDir::new().expect("home");
    for code in [SYMBOL, FILE] {
        let output = hidden_command(env!("CARGO_BIN_EXE_symforge"))
            .args([
                "code",
                "run",
                "--root",
                root.path().to_str().unwrap(),
                "--code",
                code,
            ])
            .env("SYMFORGE_NO_DAEMON", "1")
            .env("SYMFORGE_HOME", home.path())
            .output()
            .expect("run CLI");
        assert!(output.stderr.is_empty(), "unexpected stderr");
        let json: Value = serde_json::from_slice(&output.stdout).expect("JSON outcome");
        assert_masked_answer(&json, &canary);
    }
}

#[test]
fn unindexed_disk_file_is_served_masked() {
    let (root, canary) = fixture();
    let backend = LocalCodeBackend::open_read_only(root.path()).unwrap();
    let content = std::fs::read(root.path().join(PATH)).unwrap();
    std::fs::write(root.path().join("late.py"), content).unwrap();
    let outcome = CodeModeRunner::default().execute("file_content(path=\"late.py\")", &backend);
    assert_masked_answer(&serde_json::to_value(outcome).unwrap(), &canary);
}

#[test]
fn single_query_cli_answers_masked() {
    let (root, canary) = fixture();
    let home = TempDir::new().unwrap();
    for (op, args) in [
        ("get_symbol", r#"{"path":"fixture.py","name":"callback"}"#),
        ("file_content", r#"{"path":"fixture.py"}"#),
    ] {
        let output = hidden_command(env!("CARGO_BIN_EXE_symforge"))
            .args(["q", op, args, "--root", root.path().to_str().unwrap()])
            .env("SYMFORGE_NO_DAEMON", "1")
            .env("SYMFORGE_HOME", home.path())
            .output()
            .unwrap();
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_ne!(json["status"], "error", "{json}");
        assert_masked_answer(&json, &canary);
    }
}

#[test]
fn daemon_direct_reads_match_local_and_answer_masked() {
    let (root, canary) = fixture();
    let home = TempDir::new().expect("daemon home");
    let state = symforge::domain::ControlStateDir::new(home.path().to_path_buf());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let outcomes = runtime.block_on(async {
        let daemon = symforge::daemon::spawn_daemon_at("127.0.0.1", &state)
            .await
            .unwrap();
        let session = symforge::daemon::connect_existing_session_at(
            root.path(),
            "masked-test",
            Some(std::process::id()),
            &state,
        )
        .await
        .unwrap()
        .expect("session");
        let handle = tokio::runtime::Handle::current();
        let outcomes = tokio::task::spawn_blocking(move || {
            let backend =
                symforge::codemode::DaemonCodeBackend::new_ephemeral(handle, session, None);
            let outcomes =
                [SYMBOL, FILE].map(|code| CodeModeRunner::default().execute(code, &backend));
            backend.close_best_effort();
            outcomes
        })
        .await
        .unwrap();
        let _ = daemon.shutdown_tx.send(());
        outcomes
    });
    let local = LocalCodeBackend::open_read_only(root.path()).unwrap();
    for (code, outcome) in [SYMBOL, FILE].into_iter().zip(outcomes) {
        let local = CodeModeRunner::default().execute(code, &local);
        assert_eq!(
            serde_json::to_value(&outcome).unwrap()["value"],
            serde_json::to_value(&local).unwrap()["value"]
        );
        assert_masked_answer(&serde_json::to_value(outcome).unwrap(), &canary);
    }
}

#[tokio::test]
async fn mcp_direct_reads_answer_masked() {
    let (root, canary) = fixture();
    let canonical = root.path().canonicalize().unwrap();
    let server = SymForgeServer::new(
        LiveIndex::load(&canonical).expect("load index"),
        "masked-test".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(canonical),
        None,
    );
    for code in [SYMBOL, FILE] {
        let result = server
            .dispatch_tool_result_for_tests("code_execute", json!({"code": code}))
            .await
            .expect("MCP result");
        assert_ne!(result.is_error, Some(true), "{code}");
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(!serialized.contains(&canary), "{serialized}");
        assert!(serialized.contains("return 42"), "{serialized}");
    }
}

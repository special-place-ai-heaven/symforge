//! Issue #1014: the shared Code Mode result contract must report host failures
//! truthfully without mistaking user-returned data for a failure.
//!
//! The contract is checked at the MCP result surface: `isError`,
//! `_meta["symforge/result_status"]`, `_meta["symforge/code_execute"]`, lean
//! text, the JSON body, notes and notices (including at the output limit).

#![cfg(feature = "server")]

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::domain::LanguageId;
use symforge::live_index::{IndexState, IndexedFile, LiveIndex};
use symforge::protocol::SymForgeServer;
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;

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
        "codemode-truth-test".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(canonical),
        None,
    );
    (dir, server)
}

/// A bound checkout whose index is still the cold-start loading placeholder.
fn build_pending_read_server() -> (TempDir, SymForgeServer) {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    let source = "pub fn add_pair() {}\n";
    std::fs::write(root.join("src/math.rs"), source).expect("write source");
    let canonical = root.canonicalize().expect("canon");
    let shared = LiveIndex::empty();
    let parsed =
        symforge::parsing::process_file("src/math.rs", source.as_bytes(), LanguageId::Rust);
    shared.update_file(
        "src/math.rs".to_string(),
        IndexedFile::from_parse_result(parsed, source.as_bytes().to_vec()),
    );
    assert_eq!(shared.read().index_state(), IndexState::Loading);
    let server = SymForgeServer::new(
        shared,
        "codemode-pending-test".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(canonical),
        None,
    );
    (dir, server)
}

fn first_text(res: &rmcp::model::CallToolResult) -> &str {
    res.content
        .iter()
        .find_map(|block| block.as_text().map(|text| text.text.as_str()))
        .expect("text content block")
}

fn outcome_class(res: &rmcp::model::CallToolResult) -> &str {
    res.meta
        .as_ref()
        .and_then(|meta| meta.0.get("symforge/result_status"))
        .and_then(|status| status["outcome_class"].as_str())
        .expect("symforge/result_status.outcome_class")
}

fn execute_meta(res: &rmcp::model::CallToolResult) -> &Value {
    res.meta
        .as_ref()
        .and_then(|meta| meta.0.get("symforge/code_execute"))
        .expect("symforge/code_execute metadata")
}

fn before_receipts(text: &str) -> &str {
    text.split_once("\n\nSource receipts")
        .map_or(text, |(value, _)| value)
}

fn lean_value(text: &str) -> &str {
    let without_receipts = before_receipts(text);
    without_receipts
        .split_once("\n\nNote: ")
        .map_or(without_receipts, |(value, _)| value)
}

fn meta_notes(res: &rmcp::model::CallToolResult) -> Vec<String> {
    execute_meta(res)
        .get("notes")
        .and_then(Value::as_array)
        .map(|notes| {
            notes
                .iter()
                .map(|note| note.as_str().expect("note string").to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn has_notes(res: &rmcp::model::CallToolResult) -> bool {
    !meta_notes(res).is_empty()
}

fn has_recovery_instruction(note: &str) -> bool {
    let lower = note.to_ascii_lowercase();
    (lower.contains("again") || lower.contains("retry")) && lower.contains("status")
}

fn assert_clear_failure_wording(text: &str, case: &str) {
    let lower = text.to_ascii_lowercase();
    assert!(
        ["fail", "error", "refus", "unavailable", "did not run"]
            .iter()
            .any(|marker| lower.contains(marker)),
        "{case}: output must unmistakably report a failure, got:\n{text}"
    );
}

fn assert_no_failure_wording(text: &str, case: &str) {
    let lower = text.to_ascii_lowercase();
    for marker in ["failed", "error:", "refused", "unavailable"] {
        assert!(
            !lower.contains(marker),
            "{case}: successful output must not look like a failure ({marker}):\n{text}"
        );
    }
}

async fn call_code(
    server: &SymForgeServer,
    code: &str,
    json_output: bool,
) -> rmcp::model::CallToolResult {
    let _output = stel_surface_env::EnvVarGuard::set(
        "SYMFORGE_CODE_OUTPUT",
        if json_output { "json" } else { "lean" },
    );
    server
        .dispatch_tool_result_for_tests("code_execute", json!({"code": code}))
        .await
        .expect("code_execute request")
}

const BIG_ROWS: &str = "[{'kind': 'fn', 'name': 'symbol_number_' + str(i), 'line': i, 'path': 'src/x.rs'} for i in range(3000)]";

#[tokio::test]
async fn successful_call_stays_a_found_result_in_lean_and_json() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let (_dir, server) = build_server_fixture();
    let code = "search_symbols(query='add_pair', kind='fn')";

    let lean = call_code(&server, code, false).await;
    assert_eq!(lean.is_error, Some(false), "{}", first_text(&lean));
    assert_eq!(outcome_class(&lean), "found");
    assert_eq!(execute_meta(&lean)["calls"], 1);
    assert!(!has_notes(&lean), "{:?}", meta_notes(&lean));
    let text = first_text(&lean);
    assert!(lean_value(text).contains("add_pair"), "{text}");
    assert_no_failure_wording(text, "successful call");

    let json = call_code(&server, code, true).await;
    assert_eq!(json.is_error, Some(false), "{}", first_text(&json));
    assert_eq!(outcome_class(&json), "found");
    assert_eq!(execute_meta(&json)["calls"], 1);
    assert!(!has_notes(&json), "{:?}", meta_notes(&json));
    let body: Value = serde_json::from_str(first_text(&json)).expect("JSON body");
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["value"][0]["name"], "add_pair", "{body}");
    assert!(
        body.get("notes")
            .is_none_or(|notes| notes.as_array().is_some_and(Vec::is_empty)),
        "{body}"
    );
}

#[tokio::test]
async fn user_returned_error_shaped_data_is_not_treated_as_host_failure() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let (_dir, server) = build_server_fixture();
    let code = "{'error': 'this is user data', 'message': 'not a host failure', 'ok': True}";

    let lean = call_code(&server, code, false).await;
    assert_eq!(lean.is_error, Some(false), "{}", first_text(&lean));
    assert_eq!(outcome_class(&lean), "found");
    assert_eq!(execute_meta(&lean)["calls"], 0);
    assert!(!has_notes(&lean), "{:?}", meta_notes(&lean));
    let text = first_text(&lean);
    assert!(text.contains("this is user data"), "{text}");

    let json = call_code(&server, code, true).await;
    assert_eq!(json.is_error, Some(false), "{}", first_text(&json));
    assert_eq!(outcome_class(&json), "found");
    let body: Value = serde_json::from_str(first_text(&json)).expect("JSON body");
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["value"]["error"], "this is user data", "{body}");
}

#[tokio::test]
async fn single_refused_host_operation_is_an_unmistakable_failure() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools =
        stel_surface_env::EnvVarGuard::set("SYMFORGE_TOOLS", "code_search,code_execute,status");
    let (_dir, server) = build_server_fixture();
    // The script finishes with an ordinary scalar, so only the result contract
    // can show that its one host operation was refused.
    let code = "r = index_folder(path='/definitely-missing/for/issue-1014', add=False)\nlen(r)";

    let lean = call_code(&server, code, false).await;
    assert_eq!(lean.is_error, Some(true), "{}", first_text(&lean));
    assert!(
        matches!(outcome_class(&lean), "internal_failure" | "invalid_request"),
        "refused host operation must carry an error outcome class, got {}",
        outcome_class(&lean)
    );
    assert_eq!(execute_meta(&lean)["calls"], 1);
    let lean_text = first_text(&lean);
    assert_clear_failure_wording(lean_text, "single refused operation, lean");
    assert!(
        lean_text.contains("SYMFORGE_TOOLS") || lean_text.contains("restricts indexing"),
        "refusal must preserve the complete recovery action:\n{lean_text}"
    );
    let notes = meta_notes(&lean);
    assert!(
        notes.iter().any(|note| note.contains("operator_policy")),
        "metadata notes must name the refusal: {notes:?}"
    );

    let json = call_code(&server, code, true).await;
    assert_eq!(json.is_error, Some(true), "{}", first_text(&json));
    assert!(
        matches!(outcome_class(&json), "internal_failure" | "invalid_request"),
        "refused host operation must carry an error outcome class, got {}",
        outcome_class(&json)
    );
    assert_eq!(execute_meta(&json)["calls"], 1);
    let body: Value = serde_json::from_str(first_text(&json)).expect("JSON body");
    assert_ne!(
        body["status"], "ok",
        "JSON body must not report script success when the only host call was refused: {body}"
    );
    assert!(body.to_string().contains("operator_policy"), "{body}");
    assert!(
        body.to_string().contains("SYMFORGE_TOOLS")
            || body.to_string().contains("restricts indexing"),
        "JSON body must preserve the complete recovery action: {body}"
    );
    let notes = meta_notes(&json);
    assert!(
        notes.iter().any(|note| note.contains("operator_policy")),
        "metadata notes must name the refusal: {notes:?}"
    );
}

#[tokio::test]
async fn pending_read_is_unavailable_not_a_completed_empty_answer() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let (_pending_dir, pending) = build_pending_read_server();
    let (_ready_dir, ready) = build_server_fixture();
    let pending_code = "search_symbols(query='add_pair')";
    let empty_code = "search_symbols(query='definitely_absent_symbol_xyz')";

    // Completed zero-match search: a real, successful empty answer.
    let empty = call_code(&ready, empty_code, false).await;
    assert_eq!(empty.is_error, Some(false), "{}", first_text(&empty));
    assert_eq!(outcome_class(&empty), "empty_result");
    assert_eq!(execute_meta(&empty)["calls"], 1);
    assert!(!has_notes(&empty), "{:?}", meta_notes(&empty));
    let empty_text = first_text(&empty);
    assert_eq!(lean_value(empty_text), "[]", "{empty_text}");
    assert_no_failure_wording(empty_text, "zero-match search");

    let empty_json = call_code(&ready, empty_code, true).await;
    assert_eq!(
        empty_json.is_error,
        Some(false),
        "{}",
        first_text(&empty_json)
    );
    assert_eq!(outcome_class(&empty_json), "empty_result");
    let empty_body: Value = serde_json::from_str(first_text(&empty_json)).expect("JSON body");
    assert_eq!(empty_body["status"], "ok", "{empty_body}");
    assert_eq!(empty_body["value"], json!([]), "{empty_body}");
    assert!(
        empty_body
            .get("notes")
            .is_none_or(|notes| notes.as_array().is_some_and(Vec::is_empty)),
        "{empty_body}"
    );

    // Pending/unavailable read: same empty list shape internally, but the
    // contract must not present it as a completed zero-match result.
    let pending_res = call_code(&pending, pending_code, false).await;
    assert_eq!(
        pending_res.is_error,
        Some(true),
        "{}",
        first_text(&pending_res)
    );
    assert_eq!(outcome_class(&pending_res), "internal_failure");
    assert_eq!(execute_meta(&pending_res)["calls"], 1);
    let pending_text = first_text(&pending_res);
    assert_clear_failure_wording(
        before_receipts(pending_text),
        "pending read, lean (excluding receipt prose)",
    );
    let notes = meta_notes(&pending_res);
    assert!(
        notes.iter().any(|note| has_recovery_instruction(note)),
        "pending read must keep its recovery instruction: {notes:?}"
    );

    let pending_json = call_code(&pending, pending_code, true).await;
    assert_eq!(
        pending_json.is_error,
        Some(true),
        "{}",
        first_text(&pending_json)
    );
    assert_eq!(outcome_class(&pending_json), "internal_failure");
    let body: Value = serde_json::from_str(first_text(&pending_json)).expect("JSON body");
    assert_ne!(
        body["status"], "ok",
        "JSON body must not report success for a pending read: {body}"
    );
    let notes = meta_notes(&pending_json);
    assert!(
        notes.iter().any(|note| has_recovery_instruction(note)),
        "pending read must keep its recovery instruction: {notes:?}"
    );
}

#[tokio::test]
async fn recovery_instruction_survives_the_output_limit_for_a_pending_read() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let (_dir, pending) = build_pending_read_server();
    let code = format!("_ = search_symbols(query='add_pair')\n{BIG_ROWS}");

    let lean = call_code(&pending, &code, false).await;
    assert_eq!(lean.is_error, Some(true), "{}", first_text(&lean));
    assert_eq!(outcome_class(&lean), "internal_failure");
    let text = first_text(&lean);
    assert!(
        text.contains("of 3000 rows shown"),
        "test fixture must reach the lean output limit:\n{text}"
    );
    assert_clear_failure_wording(
        before_receipts(text),
        "pending read at output limit, lean (excluding receipt prose)",
    );
    let notes = meta_notes(&lean);
    assert!(
        notes.iter().any(|note| has_recovery_instruction(note)),
        "recovery instruction must survive the output limit: {notes:?}"
    );
    assert!(
        notes.iter().any(|note| note.contains("of 3000 rows shown")),
        "cut notice must also be present: {notes:?}"
    );

    let json = call_code(&pending, &code, true).await;
    assert_eq!(json.is_error, Some(true), "{}", first_text(&json));
    assert_eq!(outcome_class(&json), "internal_failure");
    let body: Value = serde_json::from_str(first_text(&json)).expect("JSON body");
    assert_ne!(body["status"], "ok", "{body}");
    assert_eq!(body["truncated"], true, "{body}");
    let body_notes: Vec<&str> = body["notes"]
        .as_array()
        .expect("notes array at the output limit")
        .iter()
        .map(|note| note.as_str().expect("note string"))
        .collect();
    assert!(
        body_notes.iter().any(|note| has_recovery_instruction(note)),
        "JSON notes must preserve the recovery instruction at the output limit: {body_notes:?}"
    );
    assert!(
        body_notes
            .iter()
            .any(|note| note.contains("of 3000 rows shown")),
        "JSON notes must carry the cut notice: {body_notes:?}"
    );
}

#[tokio::test]
async fn handled_host_error_with_useful_result_stays_found_and_keeps_partial_notice() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let (_dir, server) = build_server_fixture();
    let code = format!(
        "failed = file_content(path='src/missing.rs')\n\
         hits = search_symbols(query='add_pair', kind='fn')\n\
         {{'handled': failed['error'], 'count': len(hits), 'name': hits[0]['name'], 'rows': {BIG_ROWS}}}"
    );

    for json_output in [false, true] {
        let res = call_code(&server, &code, json_output).await;
        assert_eq!(
            res.is_error,
            Some(false),
            "handled error must stay a successful script result: {}",
            first_text(&res)
        );
        assert_eq!(outcome_class(&res), "found");
        assert_eq!(execute_meta(&res)["calls"], 2);
        let text = first_text(&res);
        assert!(
            text.contains("src/missing.rs") && text.contains("not_found"),
            "partial-result note must name the handled failure:\n{text}"
        );
        assert!(
            text.contains("add_pair"),
            "useful result must be preserved:\n{text}"
        );
        let notes = meta_notes(&res);
        assert!(
            notes
                .iter()
                .any(|note| note.contains("file_content") && note.contains("not_found")),
            "metadata notes must record the handled host failure: {notes:?}"
        );
        assert!(
            notes.iter().any(|note| note.contains("of 3000 rows shown")),
            "output-limit cut notice must be present: {notes:?}"
        );

        if json_output {
            let body: Value = serde_json::from_str(text).expect("JSON body");
            assert!(
                body["status"] == "ok" || body["status"] == "partial",
                "handled error must not turn the script into a total failure: {body}"
            );
            assert_eq!(body["value"]["handled"], "not_found", "{body}");
            assert_eq!(body["value"]["name"], "add_pair", "{body}");
            assert_eq!(body["truncated"], true, "{body}");
            let body_notes: Vec<&str> = body["notes"]
                .as_array()
                .expect("notes array")
                .iter()
                .map(|note| note.as_str().expect("note string"))
                .collect();
            assert!(
                body_notes
                    .iter()
                    .any(|note| note.contains("file_content") && note.contains("not_found")),
                "JSON body notes must record the handled failure: {body_notes:?}"
            );
        } else {
            assert!(
                text.contains("of 3000 rows shown"),
                "lean output must reach the output limit:\n{text}"
            );
            assert!(
                text.contains("handled: not_found") && text.contains("name: add_pair"),
                "lean output must preserve handled data:\n{text}"
            );
        }
    }
}

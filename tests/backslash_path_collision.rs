//! #1056: on Unix a backslash is a legal filename byte, not a separator.
//! On Windows the two paths below cannot name distinct files in one directory,
//! so this collision test is Unix-only; Windows separator handling is covered
//! by the existing path tests.
#![cfg(all(feature = "server", unix))]

use serde_json::{Value, json};
use symforge::codemode::{CodeBackendError, CodeReadBackend, CodeReadOp, LocalCodeBackend};
use symforge::domain::{RootCandidateSource, RootRequestMode, RootResolution};
use symforge::live_index::LiveIndex;
use symforge::protocol::SymForgeServer;
use tempfile::TempDir;

const BACKSLASH_PATH: &str = "src/weird\\name.rs";
const SLASH_PATH: &str = "src/weird/name.rs";
const BACKSLASH_BODY: &str = "BACKSLASH_ONLY_BODY_1056";
const SLASH_BODY: &str = "SLASH_SIBLING_ONLY_BODY_1056";

fn render_outcome(result: &Result<Value, CodeBackendError>) -> String {
    match result {
        Ok(value) => value.to_string(),
        Err(error) => format!("{error:?}"),
    }
}

#[test]
fn backslash_path_with_slash_sibling_reads_its_own_file_not_sibling() {
    let root = TempDir::new().expect("fixture");
    std::fs::create_dir_all(root.path().join("src/weird")).expect("create slash directory");
    std::fs::write(
        root.path().join(BACKSLASH_PATH),
        format!("pub fn backslash_symbol() -> &'static str {{ \"{BACKSLASH_BODY}\" }}\n"),
    )
    .expect("write backslash file");
    std::fs::write(
        root.path().join(SLASH_PATH),
        format!("pub fn slash_symbol() -> &'static str {{ \"{SLASH_BODY}\" }}\n"),
    )
    .expect("write slash file");

    let backend = LocalCodeBackend::open_read_only(root.path()).expect("open fixture index");

    let content = backend.execute_op(
        CodeReadOp::FileContent,
        json!({"path": BACKSLASH_PATH}).as_object().unwrap().clone(),
    );
    let content_text = render_outcome(&content);
    assert!(
        !content_text.contains(SLASH_BODY),
        "file_content at backslash path read the slash sibling: {content_text}"
    );
    assert!(
        content.is_err() || content_text.contains(BACKSLASH_BODY),
        "file_content at backslash path neither read the backslash file nor refused: {content_text}"
    );

    let slash_symbol = backend.execute_op(
        CodeReadOp::GetSymbol,
        json!({"path": BACKSLASH_PATH, "name": "slash_symbol"})
            .as_object()
            .unwrap()
            .clone(),
    );
    let slash_symbol_text = render_outcome(&slash_symbol);
    assert!(
        !slash_symbol_text.contains(SLASH_BODY),
        "get_symbol at backslash path returned the slash sibling's symbol: {slash_symbol_text}"
    );

    let backslash_symbol = backend.execute_op(
        CodeReadOp::GetSymbol,
        json!({"path": BACKSLASH_PATH, "name": "backslash_symbol"})
            .as_object()
            .unwrap()
            .clone(),
    );
    let backslash_symbol_text = render_outcome(&backslash_symbol);
    assert!(
        !backslash_symbol_text.contains(SLASH_BODY),
        "get_symbol at backslash path read the slash sibling: {backslash_symbol_text}"
    );
    assert!(
        backslash_symbol.is_err() || backslash_symbol_text.contains(BACKSLASH_BODY),
        "get_symbol at backslash path neither found the backslash symbol nor refused: {backslash_symbol_text}"
    );
}

#[tokio::test]
async fn backslash_path_search_edit_and_embed_remove_keep_slash_sibling_intact() {
    let root = TempDir::new().expect("fixture");
    std::fs::create_dir_all(root.path().join("src/weird")).expect("create slash directory");
    let backslash_source =
        format!("pub fn backslash_symbol() -> &'static str {{ \"{BACKSLASH_BODY}\" }}\n");
    let slash_source = format!("pub fn slash_symbol() -> &'static str {{ \"{SLASH_BODY}\" }}\n");
    std::fs::write(root.path().join(BACKSLASH_PATH), &backslash_source)
        .expect("write backslash file");
    std::fs::write(root.path().join(SLASH_PATH), &slash_source).expect("write slash file");

    // search_files must rank the literal backslash path first, not its slash sibling.
    let backend = LocalCodeBackend::open_read_only(root.path()).expect("open fixture index");
    let rows = backend
        .execute_op(
            CodeReadOp::SearchFiles,
            json!({"query": BACKSLASH_PATH, "limit": 20})
                .as_object()
                .unwrap()
                .clone(),
        )
        .expect("search_files");
    let rows = rows.as_array().expect("search_files rows");
    let backslash_row = rows
        .iter()
        .find(|row| row["path"] == BACKSLASH_PATH)
        .unwrap_or_else(|| panic!("backslash path missing from search_files rows: {rows:?}"));
    assert_eq!(
        backslash_row["tier"], "strong_path",
        "literal backslash path must rank strong_path: {rows:?}"
    );
    assert!(
        !rows
            .iter()
            .any(|row| row["path"] == SLASH_PATH && row["tier"] == "strong_path"),
        "slash sibling must not outrank the literal backslash path: {rows:?}"
    );

    // An edit through the write path must land on the backslash file, not the sibling.
    let RootResolution::Bound(binding) = symforge::discovery::resolve_root_candidate(
        root.path(),
        RootCandidateSource::LaunchCwd,
        RootRequestMode::Automatic,
    ) else {
        panic!("fixture root must bind");
    };
    let canonical_root = binding.canonical_root.clone();
    let placement = symforge::discovery::resolve_state_placement(&binding);
    let shared = LiveIndex::load_for_state_placement(&canonical_root, &placement)
        .expect("load fixture for edit");
    let server = SymForgeServer::new_with_state_placement(
        shared,
        "backslash_collision".to_string(),
        std::sync::Arc::new(parking_lot::Mutex::new(
            symforge::watcher::WatcherInfo::default(),
        )),
        Some(canonical_root.clone()),
        Some(placement),
        None,
    );
    let reply = server
        .dispatch_tool_for_tests(
            "batch_edit",
            json!({
                "rewrite": {
                    "pattern": "pub fn $N() -> &'static str { $BODY }",
                    "template": "pub fn $N() -> &'static str { \"BACKSLASH_EDITED_1056\" }",
                    "path_prefix": BACKSLASH_PATH,
                    "language": "rust"
                },
                "dry_run": false,
                "idempotency_key": "edit-backslash-path-1056"
            }),
        )
        .await;
    assert!(
        !reply.starts_with("Error"),
        "structural edit scoped to the backslash directory must succeed: {reply}"
    );
    let backslash_after =
        std::fs::read_to_string(root.path().join(BACKSLASH_PATH)).expect("read backslash file");
    let slash_after =
        std::fs::read_to_string(root.path().join(SLASH_PATH)).expect("read slash file");
    assert!(
        backslash_after.contains("BACKSLASH_EDITED_1056"),
        "edit must land on the backslash file: {backslash_after}"
    );
    assert_eq!(
        slash_after, slash_source,
        "edit through backslash path must not modify the slash sibling"
    );

    // Embed remove_file must drop the backslash entry, leaving the slash sibling.
    let removable = LiveIndex::load(root.path()).expect("load fixture for remove");
    assert!(
        removable.read().get_file(BACKSLASH_PATH).is_some(),
        "fixture index must contain the literal backslash path"
    );
    assert!(
        removable.read().get_file(SLASH_PATH).is_some(),
        "fixture index must contain the slash sibling"
    );
    assert!(
        symforge::live_index::single_file::remove_file(&removable, BACKSLASH_PATH),
        "removing the backslash path must apply"
    );
    assert!(
        removable.read().get_file(BACKSLASH_PATH).is_none(),
        "backslash path must be removed from the index"
    );
    assert!(
        removable.read().get_file(SLASH_PATH).is_some(),
        "removing the backslash path must leave the slash sibling indexed"
    );
}

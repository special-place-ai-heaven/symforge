//! #1056: on Unix a backslash is a legal filename byte, not a separator.
//! On Windows the two paths below cannot name distinct files in one directory,
//! so this collision test is Unix-only; Windows separator handling is covered
//! by the existing path tests.
#![cfg(all(feature = "server", unix))]

use serde_json::{Value, json};
use symforge::codemode::{CodeBackendError, CodeReadBackend, CodeReadOp, LocalCodeBackend};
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

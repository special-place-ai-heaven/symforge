#![cfg(feature = "server")]

use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::codemode::{CodeReadBackend, CodeReadOp, LocalCodeBackend};
use symforge::live_index::{LiveIndex, SharedIndex};
use symforge::protocol::SymForgeServer;
use symforge::protocol::format::{symbol_detail_from_indexed_file_with, symbol_detail_view};
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;

fn fixture(path: &str, source: &str) -> (TempDir, SharedIndex) {
    let root = TempDir::new().unwrap();
    std::fs::write(root.path().join(path), source).unwrap();
    let index = LiveIndex::load(root.path()).unwrap();
    (root, index)
}

fn read(backend: &LocalCodeBackend, args: Value) -> Value {
    backend
        .execute_op(CodeReadOp::GetSymbol, args.as_object().unwrap().clone())
        .unwrap()
}

#[test]
fn javascript_family_returns_complete_declarations_without_moving_selectors() {
    for path in ["shapes.js", "shapes.ts", "shapes.tsx"] {
        let source = "// unrelated\n/** Render a tile. */\nexport /*\n*/ function tile() {}\n\n/** Size in cells. */\nexport const cells = 4;\nconst local = 2;\n";
        let (root, index) = fixture(path, source);
        let (file, view) = {
            let guard = index.read();
            (
                guard.capture_shared_file(path).unwrap(),
                guard.capture_symbol_detail_view(path).unwrap(),
            )
        };
        let backend = LocalCodeBackend::new(index, Some(root.path().into()), "symbol-spans", None);
        let rows = read(
            &backend,
            json!({"targets": [
                {"path": path, "name": "tile", "symbol_line": 4},
                {"path": path, "name": "cells", "symbol_line": 7},
                {"path": path, "name": "local", "symbol_line": 8}
            ]}),
        );
        for (row, name, kind, selector, start, end, expected) in [
            (
                0,
                "tile",
                "fn",
                4,
                2,
                4,
                "/** Render a tile. */\nexport /*\n*/ function tile() {}",
            ),
            (
                1,
                "cells",
                "const",
                7,
                6,
                7,
                "/** Size in cells. */\nexport const cells = 4;",
            ),
            (2, "local", "const", 8, 8, 8, "const local = 2;"),
        ] {
            assert_eq!(rows[row]["source"], expected, "{path}: {name}");
            assert_eq!(rows[row]["start_line"], start);
            assert_eq!(rows[row]["end_line"], end);
            assert_eq!(rows[row]["symbol_line"], selector);
            let footer = format!("[{kind}, lines {start}-{end}, {} bytes]", expected.len());
            let classic = format!("{expected}\n{footer}");
            assert_eq!(
                symbol_detail_from_indexed_file_with(
                    &file,
                    name,
                    None,
                    Some(selector),
                    Some(false)
                ),
                classic,
                "{path}: {name}",
            );
            assert_eq!(
                symbol_detail_view(&view, name, None),
                classic,
                "{path}: {name}"
            );

            let numbered = expected
                .lines()
                .zip(start..=end)
                .map(|(line, number)| format!("{number}: {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                symbol_detail_from_indexed_file_with(&file, name, None, Some(selector), Some(true)),
                format!("{numbered}\n{footer}"),
                "{path}: {name}",
            );
        }
        let cells = file.symbols.iter().find(|sym| sym.name == "cells").unwrap();
        let (start, end) = cells.core_range();
        assert_eq!(&source[start as usize..end as usize], "const cells = 4;");
    }
}

#[test]
fn classic_footer_uses_clamped_source_bytes_and_excludes_phantom_line_at_eof() {
    let path = "shapes.rs";
    let source = "\r\nfn tile() { /* 🦀 */ }\r\n";
    let (_root, index) = fixture(path, source);
    let mut view = index.read().capture_symbol_detail_view(path).unwrap();
    let symbol = view
        .symbols
        .iter_mut()
        .find(|sym| sym.name == "tile")
        .unwrap();
    // The renderer clamps stored offsets to the actual bytes it can return.
    symbol.byte_range.1 = u32::MAX;
    let body = &source[2..];
    assert_eq!(
        symbol_detail_view(&view, "tile", None),
        format!("{body}\n[fn, lines 2-2, {} bytes]", body.len()),
    );
}

#[tokio::test]
async fn multi_declarator_display_does_not_widen_edit_within_to_sibling() {
    let path = "palette.ts";
    let declaration = "/** Two colors. */\nexport const first = 'red',\n    second = 'blue';";
    let source = format!("{declaration}\n");
    for (name, selector, own_text, sibling_text, shown) in [
        ("first", 2, "red", "blue", "first = 'red'"),
        ("second", 3, "blue", "red", "second = 'blue'"),
    ] {
        let (root, index) = fixture(path, &source);
        let view = index.read().capture_symbol_detail_view(path).unwrap();
        let server = SymForgeServer::new(
            index.clone(),
            "symbol-spans".to_owned(),
            Arc::new(Mutex::new(WatcherInfo::default())),
            Some(root.path().into()),
            None,
        );
        let backend = LocalCodeBackend::new(index, Some(root.path().into()), "symbol-spans", None);
        let rows = read(&backend, json!({"path": path, "name": name}));
        let row = &rows[0];
        assert_eq!(row["source"], shown);
        assert_eq!(row["start_line"], selector);
        assert_eq!(row["end_line"], selector);
        assert_eq!(row["symbol_line"], selector);
        assert_eq!(
            symbol_detail_view(&view, name, None),
            format!(
                "{shown}\n[const, lines {selector}-{selector}, {} bytes]",
                shown.len()
            ),
        );

        let edit_args = |old_text| json!({"path": path, "name": name, "symbol_line": row["symbol_line"], "old_text": old_text, "new_text": "green"});
        let rejected = server
            .dispatch_tool_result_for_tests("edit_within_symbol", edit_args(sibling_text))
            .await
            .unwrap();
        assert_eq!(rejected.is_error, Some(true), "{name}: {rejected:?}");
        assert!(
            rejected.content[0]
                .as_text()
                .unwrap()
                .text
                .contains(&format!(
                    "`{sibling_text}` not found within symbol `{name}`"
                )),
            "{rejected:?}",
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join(path)).unwrap(),
            source
        );

        let accepted = server
            .dispatch_tool_result_for_tests("edit_within_symbol", edit_args(own_text))
            .await
            .unwrap();
        assert_ne!(accepted.is_error, Some(true), "{name}: {accepted:?}");
        assert_eq!(
            std::fs::read_to_string(root.path().join(path)).unwrap(),
            source.replace(own_text, "green"),
        );
    }
}

#[test]
fn symbol_and_raw_slice_report_returned_line_span_and_utf8_truncation() {
    let path = "shapes.rs";
    let source = "\n/// 🦀 shape docs\nfn tile() {\n    let _size = 3;\n}\n";
    let (root, index) = fixture(path, source);
    let backend = LocalCodeBackend::new(index, Some(root.path().into()), "symbol-spans", None);
    let targets = json!([
        {"path": path, "name": "tile", "symbol_line": 3},
        {"path": path, "start_byte": 1},
    ]);
    let below_minimum = json!({"targets": targets, "max_tokens": 0});
    let raised = backend
        .execute_op_with_completeness(
            CodeReadOp::GetSymbol,
            below_minimum.as_object().unwrap().clone(),
            &std::collections::BTreeSet::new(),
        )
        .unwrap();
    assert_eq!(
        raised.notes,
        vec![r#""max_tokens" = 0 is below its minimum of 1; the default was used."#.to_owned()]
    );

    let rows = read(&backend, json!({"targets": targets}));
    assert_eq!(raised.value, rows);
    assert_eq!(rows[0]["source"], source[1..].trim_end_matches('\n'));
    assert_eq!(rows[1]["source"], &source[1..]);
    assert_eq!(rows[0]["symbol_line"], 3);
    assert!(rows[1].get("symbol_line").is_none());
    for row in rows.as_array().unwrap() {
        assert_eq!(row["start_line"], 2);
        assert_eq!(row["end_line"], 5);
        assert!(row.get("truncated").is_none());
    }
    let rows = read(&backend, json!({"targets": targets, "max_tokens": 1}));
    assert_eq!(rows[0]["symbol_line"], 3);
    assert!(rows[1].get("symbol_line").is_none());
    for row in rows.as_array().unwrap() {
        assert_eq!(row["source"], "/// ");
        assert_eq!(row["start_line"], 2);
        assert_eq!(row["end_line"], 2);
        assert_eq!(row["truncated"], true);
    }
    let rows = read(&backend, json!({"targets": targets, "max_tokens": 2}));
    for row in rows.as_array().unwrap() {
        assert_eq!(row["source"], "/// 🦀");
        assert_eq!(row["end_line"], 2);
    }
    let rows = read(
        &backend,
        json!({"targets": [{"path": path, "start_byte": 0, "end_byte": 1}]}),
    );
    assert_eq!(rows[0]["source"], "\n");
    assert_eq!(rows[0]["start_line"], 1);
    assert_eq!(rows[0]["end_line"], 1);

    let missing = read(&backend, json!({"path": path, "name": "missing"}));
    assert_eq!(missing[0]["refusal"], "not_found");
    assert!(missing[0].get("symbol_line").is_none());
}

const TS_ITEMS: &str = "/** Adds one. */\nexport function addOne(n: number): number {\n    return n + 1;\n}\n\nexport const alpha = (n: number): number => {\n    return n * 2;\n};\n\nconst plain = 3;\n\n/** Two values. */\nexport const beta = 1, gamma = (n: number) => n * 20;\n\nexport class Box {\n    size(): number {\n        return 1;\n    }\n}\n";
const JS_ITEMS: &str = "/** Adds one. */\nexport function addOne(n) {\n    return n + 1;\n}\n\nexport const alpha = (n) => {\n    return n * 2;\n};\n\nconst plain = 3;\n\n/** Two values. */\nexport const beta = 1, gamma = (n) => n * 20;\n\nexport class Box {\n    size() {\n        return 1;\n    }\n}\n";

fn item_server(root: &TempDir, index: &SharedIndex) -> SymForgeServer {
    SymForgeServer::new(
        index.clone(),
        "symbol-spans".to_owned(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(root.path().into()),
        None,
    )
}

async fn call(server: &SymForgeServer, tool: &str, args: Value) -> (bool, String) {
    let result = server
        .dispatch_tool_result_for_tests(tool, args)
        .await
        .unwrap();
    let text = result
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|text| text.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    (result.is_error == Some(true), text)
}

#[tokio::test]
async fn displayed_js_items_paste_back_into_replace_unchanged() {
    for (path, source) in [("items.ts", TS_ITEMS), ("items.js", JS_ITEMS)] {
        for (name, shown_start, shown_end) in [
            (
                "addOne",
                "/** Adds one. */\nexport function addOne",
                "return n + 1;\n}",
            ),
            ("alpha", "export const alpha", "return n * 2;\n};"),
            ("plain", "const plain = 3;", "const plain = 3;"),
            ("beta", "beta = 1", "beta = 1"),
            ("gamma", "gamma = (n", "n * 20"),
            ("size", "size()", "return 1;\n    }"),
        ] {
            let (root, index) = fixture(path, source);
            let backend = LocalCodeBackend::new(
                index.clone(),
                Some(root.path().into()),
                "symbol-spans",
                None,
            );
            let rows = read(&backend, json!({"path": path, "name": name}));
            let shown = rows[0]["source"].as_str().unwrap().to_owned();
            assert!(
                shown.starts_with(shown_start) && shown.ends_with(shown_end),
                "{path} {name}: {shown:?}"
            );
            let server = item_server(&root, &index);
            let (error, text) = call(
                &server,
                "symforge_edit",
                json!({"path": path, "symbol": name, "op": "replace", "body": shown, "apply": true}),
            )
            .await;
            assert!(!error, "{path} {name}: {text}");
            assert_eq!(
                std::fs::read_to_string(root.path().join(path)).unwrap(),
                source,
                "{path} {name}: {text}"
            );
        }
    }
}

#[tokio::test]
async fn edits_to_one_declarator_never_touch_its_sibling() {
    for (path, source) in [("items.ts", TS_ITEMS), ("items.js", JS_ITEMS)] {
        let gamma = if path.ends_with(".ts") {
            "gamma = (n: number) => n * 20"
        } else {
            "gamma = (n) => n * 20"
        };
        let cases = [
            (
                "symforge_edit",
                json!({"path": path, "symbol": "beta", "op": "replace", "body": "beta = 2", "apply": true}),
                source.replacen("beta = 1", "beta = 2", 1),
            ),
            (
                "symforge_edit",
                json!({"path": path, "symbol": "gamma", "op": "replace", "body": gamma.replace("20", "30"), "apply": true}),
                source.replacen("n * 20", "n * 30", 1),
            ),
            (
                "delete_symbol",
                json!({"path": path, "name": "beta"}),
                source.replacen("beta = 1, ", "", 1),
            ),
            (
                "delete_symbol",
                json!({"path": path, "name": "gamma"}),
                source.replacen(&format!(", {gamma}"), "", 1),
            ),
            (
                "insert_symbol",
                json!({"path": path, "name": "beta", "position": "after", "content": "const extra = 1;"}),
                source.to_owned(),
            ),
        ];
        for (tool, args, expected) in cases {
            let (root, index) = fixture(path, source);
            let server = item_server(&root, &index);
            let (_, text) = call(&server, tool, args.clone()).await;
            assert_eq!(
                std::fs::read_to_string(root.path().join(path)).unwrap(),
                expected,
                "{path} {tool} {args}: {text}"
            );
        }
    }
}

#[tokio::test]
async fn insert_after_a_sole_declarator_lands_after_its_semicolon() {
    for (path, source) in [("items.ts", TS_ITEMS), ("items.js", JS_ITEMS)] {
        let (root, index) = fixture(path, source);
        let server = item_server(&root, &index);
        let (error, text) = call(
            &server,
            "insert_symbol",
            json!({"path": path, "name": "alpha", "position": "after", "content": "const extra = 1;"}),
        )
        .await;
        assert!(!error, "{path}: {text}");
        let written = std::fs::read_to_string(root.path().join(path)).unwrap();
        let alpha_end =
            written.find("    return n * 2;\n};").unwrap() + "    return n * 2;\n};".len();
        let extra = written.find("const extra = 1;").unwrap();
        assert!(extra > alpha_end, "{path}: {written}");
        assert_eq!(written.matches(";;").count(), 0, "{path}: {written}");
    }
}

#[tokio::test]
async fn an_edit_that_breaks_the_syntax_is_refused_and_not_written() {
    for (path, source) in [("items.ts", TS_ITEMS), ("items.js", JS_ITEMS)] {
        for (tool, args) in [
            (
                "symforge_edit",
                json!({"path": path, "symbol": "alpha", "op": "replace", "body": "export const alpha = (;", "apply": true}),
            ),
            (
                "edit_within_symbol",
                json!({"path": path, "name": "plain", "old_text": "= 3", "new_text": "= (3"}),
            ),
            (
                "insert_symbol",
                json!({"path": path, "name": "plain", "position": "after", "content": "const broken = ;"}),
            ),
        ] {
            let (root, index) = fixture(path, source);
            let server = item_server(&root, &index);
            let (_, text) = call(&server, tool, args.clone()).await;
            assert_eq!(
                std::fs::read_to_string(root.path().join(path)).unwrap(),
                source,
                "{path} {tool}: {text}"
            );
            assert!(
                text.contains("syntax error at line ")
                    && text.contains("nothing was written")
                    && !text.contains("Write mode: committed"),
                "{path} {tool}: {text}"
            );
        }
    }
}

#[tokio::test]
async fn declarator_siblings_come_from_the_parse_in_every_mcp_path() {
    let comma_first = "const a = 1\n  , b = 2;\n";
    let commented = "const a = 1 /* x */, b = 2;\n";
    let doc_second = "const a = 1, /** d */ b = 2;\n";
    let split = "export const a = 1,\n    b = 2;\n";
    let replace = |name: &str, body: &str| json!({"name": name, "op": "replace", "body": body});
    let cases: Vec<(&str, &str, Value, String)> = vec![
        (
            comma_first,
            "symforge_edit",
            replace("a", "a = 9"),
            "const a = 9\n  , b = 2;\n".into(),
        ),
        (
            comma_first,
            "delete_symbol",
            json!({"name": "a"}),
            "const b = 2;\n".into(),
        ),
        (
            comma_first,
            "delete_symbol",
            json!({"name": "b"}),
            "const a = 1;\n".into(),
        ),
        (
            comma_first,
            "insert_symbol",
            json!({"name": "a", "position": "after", "content": "let z = 0;"}),
            comma_first.into(),
        ),
        (
            commented,
            "symforge_edit",
            replace("a", "a = 9"),
            "const a = 9 /* x */, b = 2;\n".into(),
        ),
        (
            commented,
            "delete_symbol",
            json!({"name": "a"}),
            "const b = 2;\n".into(),
        ),
        (
            commented,
            "delete_symbol",
            json!({"name": "b"}),
            "const a = 1 /* x */;\n".into(),
        ),
        (
            doc_second,
            "delete_symbol",
            json!({"name": "b"}),
            "const a = 1;\n".into(),
        ),
        (
            doc_second,
            "symforge_edit",
            replace("b", "/** d */ b = 3"),
            "const a = 1, /** d */ b = 3;\n".into(),
        ),
        (
            doc_second,
            "symforge_edit",
            replace("b", "b = 4"),
            "const a = 1, /** d */ b = 4;\n".into(),
        ),
        (
            doc_second,
            "batch_edit",
            json!({"edits": [{"name": "b", "operation": {"type": "replace", "new_body": "b = 4"}}]}),
            "const a = 1, /** d */ b = 4;\n".into(),
        ),
        (
            split,
            "delete_symbol",
            json!({"name": "b"}),
            "export const a = 1;\n".into(),
        ),
        (
            split,
            "delete_symbol",
            json!({"name": "a"}),
            "export const b = 2;\n".into(),
        ),
        (
            split,
            "insert_symbol",
            json!({"name": "b", "position": "before", "content": "let z = 0;"}),
            split.into(),
        ),
        (
            split,
            "batch_edit",
            json!({"edits": [{"name": "b", "operation": {"type": "delete"}}]}),
            "export const a = 1;\n".into(),
        ),
        (
            comma_first,
            "batch_edit",
            json!({"edits": [{"name": "a", "operation": {"type": "replace", "new_body": "a = 9"}}]}),
            "const a = 9\n  , b = 2;\n".into(),
        ),
        (
            split,
            "batch_insert",
            json!({"position": "before", "content": "let z = 0;", "targets": [{"name": "b"}]}),
            split.into(),
        ),
    ];
    for path in ["shapes.ts", "shapes.js"] {
        for (source, tool, args, expected) in &cases {
            let mut args = args.clone();
            if tool == &"symforge_edit" {
                args["path"] = json!(path);
                args["symbol"] = args["name"].take();
                args.as_object_mut().unwrap().remove("name");
                args["apply"] = json!(true);
            } else if tool == &"batch_edit" {
                args["edits"][0]["path"] = json!(path);
            } else if tool == &"batch_insert" {
                args["targets"][0]["path"] = json!(path);
            } else {
                args["path"] = json!(path);
            }
            let (root, index) = fixture(path, source);
            let server = item_server(&root, &index);
            let (_, text) = call(&server, tool, args.clone()).await;
            assert_eq!(
                &std::fs::read_to_string(root.path().join(path)).unwrap(),
                expected,
                "{path} {tool} {args}: {text}"
            );
        }
    }
}

#[tokio::test]
async fn the_syntax_check_names_the_error_and_spares_broken_files() {
    let cases = [
        (
            "lib.rs",
            "fn alpha() -> u32 {\n    1\n}\n\nfn beta() {}\n",
            "fn alpha() -> u32 {\n    (1\n}",
            "fn alpha() -> u32 {\n    2\n}",
            "fn beta() {}",
            "fn beta( {}",
        ),
        (
            "lib.py",
            "def alpha():\n    return 1\n\n\ndef beta():\n    return 2\n",
            "def alpha():\n    return (1",
            "def alpha():\n    return 3",
            "def beta():\n    return 2\n",
            "def beta(:\n    return 2\n",
        ),
        (
            "lib.ts",
            "function alpha(): number {\n    return 1;\n}\n\nfunction beta() {}\n",
            "function alpha(): number {\n    return (1;\n}",
            "function alpha(): number {\n    return 2;\n}",
            "function beta() {}",
            "function beta( {}",
        ),
    ];
    for (path, source, broken, fixed, from, to) in cases {
        let (root, index) = fixture(path, source);
        let server = item_server(&root, &index);
        let replace = |body: &str, dry_run: bool| json!({"path": path, "name": "alpha", "new_body": body, "dry_run": dry_run});
        let (_, preview) = call(&server, "replace_symbol_body", replace(broken, true)).await;
        let (_, refused) = call(&server, "replace_symbol_body", replace(broken, false)).await;
        for text in [&preview, &refused] {
            assert!(
                text.contains("parser reports a syntax error at line ")
                    && text.contains("after this edit and none before; nothing was written")
                    && text.contains("plain text edit"),
                "{path}: {text}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(root.path().join(path)).unwrap(),
            source
        );
        let (_, preview) = call(&server, "replace_symbol_body", replace(fixed, true)).await;
        let (error, applied) = call(&server, "replace_symbol_body", replace(fixed, false)).await;
        assert!(!error, "{path}: {applied}");
        for text in [&preview, &applied] {
            assert!(
                text.contains("\nSyntax check: passed\n")
                    || text.ends_with("\nSyntax check: passed"),
                "{path}: {text}"
            );
        }
        assert!(
            std::fs::read_to_string(root.path().join(path))
                .unwrap()
                .contains(fixed),
            "{path}: {applied}"
        );

        let broken_source = source.replacen(from, to, 1);
        let (root, index) = fixture(path, &broken_source);
        let server = item_server(&root, &index);
        let (_, preview) = call(&server, "replace_symbol_body", replace(fixed, true)).await;
        let (error, applied) = call(&server, "replace_symbol_body", replace(fixed, false)).await;
        assert!(!error, "{path}: {applied}");
        for text in [&preview, &applied] {
            assert!(
                text.contains("Syntax check: not run (the file already had syntax errors)"),
                "{path}: {text}"
            );
        }
        assert!(
            std::fs::read_to_string(root.path().join(path))
                .unwrap()
                .contains(fixed),
            "{path}: {applied}"
        );
    }
}

#[tokio::test]
async fn a_delete_whose_span_would_break_the_file_is_refused_with_its_own_reason() {
    let path = "loop.ts";
    let source = "function f(): void {\n    for (let i = 0;\n        i < 3; i++) {}\n}\n";
    let (root, index) = fixture(path, source);
    let server = item_server(&root, &index);
    for dry_run in [true, false] {
        let (_, text) = call(
            &server,
            "delete_symbol",
            json!({"path": path, "name": "i", "dry_run": dry_run}),
        )
        .await;
        assert!(
            text.contains("after deleting `i` and none before")
                && text.contains("the span SymForge computed for this deletion would break")
                && text.contains("Delete it with a plain text edit"),
            "{dry_run}: {text}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(root.path().join(path)).unwrap(),
        source
    );
}

fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            if entry.file_name() != ".symforge" {
                std::fs::create_dir_all(&target).unwrap();
                copy_tree(&entry.path(), &target);
            }
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[tokio::test]
async fn identity_replace_of_every_fixture_symbol_is_never_refused() {
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut checked = 0;
    let mut refused = Vec::new();
    let mut verdicts: std::collections::BTreeMap<String, [usize; 3]> = Default::default();
    for name in [
        "phase0-corpus",
        "compression_ratio",
        "cbm_impact",
        "reliability",
        "ruby",
        "swift",
        "kotlin",
        "perl",
        "rust",
    ] {
        let root = TempDir::new().unwrap();
        copy_tree(&fixtures.join(name), root.path());
        let index = LiveIndex::load(root.path()).unwrap();
        let targets: Vec<(String, String, u32)> = index
            .read()
            .all_files()
            .flat_map(|(path, file)| {
                file.symbols
                    .iter()
                    .map(move |symbol| (path.clone(), symbol.name.clone(), symbol.line_range.0 + 1))
            })
            .collect();
        let backend = LocalCodeBackend::new(
            index.clone(),
            Some(root.path().into()),
            "symbol-spans",
            None,
        );
        let server = item_server(&root, &index);
        for (path, symbol, line) in targets {
            let rows = backend.execute_op(
                CodeReadOp::GetSymbol,
                json!({"path": path, "name": symbol, "symbol_line": line})
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            let Some(shown) = rows
                .ok()
                .and_then(|rows| rows[0]["source"].as_str().map(str::to_owned))
            else {
                continue;
            };
            let (_, text) = call(
                &server,
                "replace_symbol_body",
                json!({"path": path, "name": symbol, "symbol_line": line, "new_body": shown, "dry_run": true}),
            )
            .await;
            checked += 1;
            let extension = std::path::Path::new(&path)
                .extension()
                .map_or("(none)".to_string(), |ext| {
                    ext.to_string_lossy().into_owned()
                });
            let slot = if text.contains("Syntax check: passed") {
                0
            } else if text.contains("Syntax check: not run (") {
                1
            } else {
                2
            };
            verdicts.entry(extension).or_default()[slot] += 1;
            if text.contains("parser reports a syntax error") {
                refused.push(format!("{name}/{path}:{line} {symbol}: {text}"));
            }
        }
    }
    let table = verdicts
        .iter()
        .map(|(ext, [passed, not_run, other])| {
            format!(".{ext}: passed {passed}, not run {not_run}, no verdict line {other}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    eprintln!("identity sweep, {checked} dry runs:\n{table}");
    assert!(checked > 100, "only {checked} symbols checked\n{table}");
    assert!(
        refused.is_empty(),
        "{checked} checked:\n{table}\n{}",
        refused.join("\n")
    );
}

#[tokio::test]
async fn doc_commented_members_paste_back_unchanged_at_any_depth() {
    let cases: &[(&str, &str)] = &[
        (
            "box.ts",
            "export class Box {\n  /** Size doc. */\n  size(): number {\n    return 1;\n  }\n\n  other(): number {\n    return 2;\n  }\n}\n",
        ),
        (
            "outer.ts",
            "export namespace Outer {\n  export class Box {\n    /** Size doc. */\n    size(): number {\n      return 1;\n    }\n  }\n}\n",
        ),
        (
            "nodoc.ts",
            "export class Box {\n  size(): number {\n    return 1;\n  }\n\n  other(): number {\n    return 2;\n  }\n}\n",
        ),
        (
            "line.ts",
            "export class Box {\n  // Size line comment.\n  size(): number {\n    return 1;\n  }\n\n  other(): number {\n    return 2;\n  }\n}\n",
        ),
        (
            "tabs.ts",
            "export class Box {\r\n\t/** Size doc. */\r\n\tsize(): number {\r\n\t\treturn 1;\r\n\t}\r\n}\r\n",
        ),
        (
            "box.js",
            "export class Box {\n  /** Size doc. */\n  size() {\n    return 1;\n  }\n\n  other() {\n    return 2;\n  }\n}\n",
        ),
        (
            "make.js",
            "export function make() {\n  class Box {\n    /** Size doc. */\n    size() {\n      return 1;\n    }\n  }\n  return Box;\n}\n",
        ),
        (
            "box.rs",
            "pub struct Boxy;\n\nimpl Boxy {\n    /// Size doc.\n    pub fn size(&self) -> u32 {\n        1\n    }\n\n    pub fn other(&self) -> u32 {\n        2\n    }\n}\n",
        ),
        (
            "inner.rs",
            "pub mod inner {\n    pub struct Boxy;\n\n    impl Boxy {\n        /// Size doc.\n        pub fn size(&self) -> u32 {\n            1\n        }\n    }\n}\n",
        ),
        (
            "box.kt",
            "class Box {\n    /** Size doc. */\n    fun size(): Int {\n        return 1\n    }\n}\n",
        ),
        (
            "outer.kt",
            "class Outer {\n    class Box {\n        /** Size doc. */\n        fun size(): Int {\n            return 1\n        }\n    }\n}\n",
        ),
        (
            "box.py",
            "class Box:\n    @staticmethod\n    def size():\n        return 1\n\n    def other(self):\n        return 2\n",
        ),
        (
            "outer.py",
            "class Outer:\n    class Box:\n        @staticmethod\n        def size():\n            return 1\n",
        ),
        (
            "comment.py",
            "class Box:\n    # Size comment.\n    def size(self):\n        \"\"\"Size doc.\"\"\"\n        return 1\n\n    def other(self):\n        return 2\n",
        ),
    ];
    let mut wrong = Vec::new();
    for &(path, source) in cases {
        let (root, index) = fixture(path, source);
        let backend = LocalCodeBackend::new(
            index.clone(),
            Some(root.path().into()),
            "symbol-spans",
            None,
        );
        let rows = read(&backend, json!({"path": path, "name": "size"}));
        let shown = rows[0]["source"].as_str().unwrap_or_default().to_owned();
        let server = item_server(&root, &index);
        let (_, facade) = call(
            &server,
            "symforge_edit",
            json!({"path": path, "symbol": "size", "op": "replace", "body": shown, "apply": true}),
        )
        .await;
        let (_, direct) = call(
            &server,
            "replace_symbol_body",
            json!({"path": path, "name": "size", "new_body": shown}),
        )
        .await;
        let after = std::fs::read_to_string(root.path().join(path)).unwrap();
        if after != source || !facade.contains("Write mode: already_applied") {
            wrong.push(format!(
                "{path}: shown {shown:?}\nfacade: {facade}\ndirect: {direct}\nafter: {after:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

#[tokio::test]
async fn doc_commented_member_bodies_land_with_single_indentation() {
    let path = "box.ts";
    let source =
        "export class Box {\n  /** Size doc. */\n  size(): number {\n    return 1;\n  }\n}\n";
    for (body, expected) in [
        (
            "/** Size doc. */\n  size(): number {\n    return 2;\n  }",
            "export class Box {\n  /** Size doc. */\n  size(): number {\n    return 2;\n  }\n}\n",
        ),
        (
            "/** Size doc. */\nsize(): number {\n  return 3;\n}",
            "export class Box {\n  /** Size doc. */\n  size(): number {\n    return 3;\n  }\n}\n",
        ),
        (
            "size(): number {\n  return 4;\n}",
            "export class Box {\n  /** Size doc. */\n  size(): number {\n    return 4;\n  }\n}\n",
        ),
    ] {
        let (root, index) = fixture(path, source);
        let server = item_server(&root, &index);
        let (error, text) = call(
            &server,
            "replace_symbol_body",
            json!({"path": path, "name": "size", "new_body": body}),
        )
        .await;
        assert!(!error, "{body:?}: {text}");
        assert_eq!(
            std::fs::read_to_string(root.path().join(path)).unwrap(),
            expected,
            "{body:?}"
        );
    }
}

#[tokio::test]
async fn rust_doc_display_and_raw_if_match_guards_round_trip_and_reject_stale_docs() {
    let path = "documented.rs";
    let doc = "/// Size documentation.\n";
    let raw = |value: u32| format!("pub fn documented() -> u32 {{\n    {value}\n}}");
    let source = format!("{doc}{}\n", raw(1));
    let (root, index) = fixture(path, &source);
    let backend = LocalCodeBackend::new(
        index.clone(),
        Some(root.path().into()),
        "symbol-spans",
        None,
    );
    let server = item_server(&root, &index);
    let initial_shown = read(&backend, json!({"path": path, "name": "documented"}))[0]["source"]
        .as_str()
        .expect("get_symbol source")
        .to_owned();
    assert_eq!(initial_shown, format!("{doc}{}", raw(1)));

    let (_, facade_displayed) = call(
        &server,
        "symforge_edit",
        json!({"path": path, "symbol": "documented", "op": "replace", "body": raw(2), "if_match": initial_shown, "apply": true}),
    )
    .await;
    let expected = format!("{doc}{}\n", raw(2));
    assert_eq!(
        std::fs::read_to_string(root.path().join(path)).unwrap(),
        expected
    );
    assert_eq!(expected.matches("/// Size documentation.").count(), 1);
    assert!(
        facade_displayed.contains("Write semantics:"),
        "{facade_displayed}"
    );

    let (direct_error, direct_raw) = call(
        &server,
        "replace_symbol_body",
        json!({"path": path, "name": "documented", "new_body": raw(3), "if_match": raw(2)}),
    )
    .await;
    assert!(!direct_error, "{direct_raw}");
    let expected = format!("{doc}{}\n", raw(3));
    assert_eq!(
        std::fs::read_to_string(root.path().join(path)).unwrap(),
        expected
    );
    assert_eq!(expected.matches("/// Size documentation.").count(), 1);

    let (_, facade_raw) = call(
        &server,
        "symforge_edit",
        json!({"path": path, "symbol": "documented", "op": "replace", "body": raw(4), "if_match": raw(3), "apply": true}),
    )
    .await;
    let expected = format!("{doc}{}\n", raw(4));
    assert_eq!(
        std::fs::read_to_string(root.path().join(path)).unwrap(),
        expected
    );
    assert_eq!(expected.matches("/// Size documentation.").count(), 1);
    assert!(facade_raw.contains("Write semantics:"), "{facade_raw}");

    let current_shown = format!("{doc}{}", raw(4));
    let (direct_error, direct_displayed) = call(
        &server,
        "replace_symbol_body",
        json!({"path": path, "name": "documented", "new_body": raw(5), "if_match": current_shown}),
    )
    .await;
    assert!(
        !direct_error,
        "{direct_displayed}; if_match={current_shown:?}; disk={:?}",
        std::fs::read_to_string(root.path().join(path)).unwrap()
    );
    let expected = format!("{doc}{}\n", raw(5));
    assert_eq!(
        std::fs::read_to_string(root.path().join(path)).unwrap(),
        expected
    );
    assert_eq!(expected.matches("/// Size documentation.").count(), 1);

    let post_edit_index = LiveIndex::load(root.path()).unwrap();
    let post_edit_backend = LocalCodeBackend::new(
        post_edit_index,
        Some(root.path().into()),
        "symbol-spans",
        None,
    );
    let post_edit_shown = read(
        &post_edit_backend,
        json!({"path": path, "name": "documented"}),
    )[0]["source"]
        .as_str()
        .expect("get_symbol source after last accepted edit")
        .to_owned();
    assert_eq!(post_edit_shown, format!("{doc}{}", raw(5)));
    let changed_docs = format!("/// Updated documentation.\n{}\n", raw(5));
    assert_eq!(
        post_edit_shown
            .split_once('\n')
            .expect("displayed docs and body")
            .1,
        changed_docs
            .split_once('\n')
            .expect("updated docs and body")
            .1
            .trim_end_matches('\n')
    );
    let (stale_root, stale_index) = fixture(path, &changed_docs);
    let stale_server = item_server(&stale_root, &stale_index);
    let (is_error, stale) = call(
        &stale_server,
        "symforge_edit",
        json!({"path": path, "symbol": "documented", "op": "replace", "body": raw(6), "if_match": post_edit_shown, "apply": true}),
    )
    .await;
    assert!(
        is_error || stale.contains("if_match does not match"),
        "{stale}"
    );
    assert_eq!(
        std::fs::read_to_string(stale_root.path().join(path)).unwrap(),
        changed_docs
    );
}

#[tokio::test]
async fn bodies_outside_the_shown_style_keep_the_previous_indentation() {
    let ts = "export class Box {\n  size(): number {\n    return 1;\n  }\n}\n";
    let rs =
        "pub struct Boxy;\n\nimpl Boxy {\n    pub fn size(&self) -> u32 {\n        1\n    }\n}\n";
    let py = "class Box:\n    def size(self):\n        return 1\n";
    let decorated = "class Box:\n    @staticmethod\n    def size():\n        return 1\n";
    let data_class = "class Outer:\n    @dataclass\n    class Point:\n        x: int = 0\n";
    let cases: &[(&str, &str, &str, &str, &str)] = &[
        (
            "box.ts",
            ts,
            "size",
            "  size(): number {\n    return 2;\n  }",
            "export class Box {\n  size(): number {\n    return 2;\n  }\n}\n",
        ),
        (
            "box.rs",
            rs,
            "size",
            "    pub fn size(&self) -> u32 {\n        2\n    }",
            "pub struct Boxy;\n\nimpl Boxy {\n    pub fn size(&self) -> u32 {\n        2\n    }\n}\n",
        ),
        (
            "box.py",
            py,
            "size",
            "    def size(self):\n        return 2",
            "class Box:\n    def size(self):\n        return 2\n",
        ),
        (
            "deco.py",
            decorated,
            "size",
            "@staticmethod\ndef size():\n    return 2",
            "class Box:\n    @staticmethod\n    def size():\n        return 2\n",
        ),
        (
            "deco2.py",
            decorated,
            "size",
            "def size():\n    return 3",
            "class Box:\n    def size():\n        return 3\n",
        ),
        (
            "point.py",
            data_class,
            "Point",
            "@dataclass\nclass Point:\n    x: int = 1",
            "class Outer:\n    @dataclass\n    class Point:\n        x: int = 1\n",
        ),
        (
            "point2.py",
            data_class,
            "Point",
            "class Point:\n    x: int = 2",
            "class Outer:\n    class Point:\n        x: int = 2\n",
        ),
    ];
    let mut wrong = Vec::new();
    for &(path, source, name, body, expected) in cases {
        let (root, index) = fixture(path, source);
        let server = item_server(&root, &index);
        let (_, text) = call(
            &server,
            "replace_symbol_body",
            json!({"path": path, "name": name, "new_body": body}),
        )
        .await;
        let after = std::fs::read_to_string(root.path().join(path)).unwrap();
        if after != expected {
            wrong.push(format!(
                "{path}: {body:?}\nafter {after:?}\nexpected {expected:?}\n{text}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

#[tokio::test]
async fn a_sole_exported_declarator_pasted_as_shown_is_already_applied() {
    let path = "alpha.js";
    let source = "export const alpha = () => {\n  return 1;\n};\n";
    let (root, index) = fixture(path, source);
    let backend = LocalCodeBackend::new(
        index.clone(),
        Some(root.path().into()),
        "symbol-spans",
        None,
    );
    let rows = read(&backend, json!({"path": path, "name": "alpha"}));
    let shown = rows[0]["source"].as_str().unwrap().to_owned();
    assert_eq!(shown, source.trim_end());
    let server = item_server(&root, &index);
    let (_, text) = call(
        &server,
        "symforge_edit",
        json!({"path": path, "symbol": "alpha", "op": "replace", "body": shown, "apply": true}),
    )
    .await;
    assert!(text.contains("Write mode: already_applied"), "{text}");
    assert_eq!(
        std::fs::read_to_string(root.path().join(path)).unwrap(),
        source
    );
}

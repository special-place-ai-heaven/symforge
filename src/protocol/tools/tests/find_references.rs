use super::{
    make_file, make_file_with_refs, make_live_index_ready, make_ref, make_server, make_symbol,
};
use crate::domain::{ReferenceKind, SymbolKind};
use rmcp::handler::server::wrapper::Parameters;

#[tokio::test]
async fn qualified_call_via_full_path_returned() {
    let target = make_file(
        "src/module.rs",
        b"pub struct TypeA;\nimpl TypeA { pub fn new() -> Self { Self } }\n",
        vec![make_symbol("TypeA", SymbolKind::Struct, 1, 1)],
    );
    let caller = make_file(
        "src/caller.rs",
        b"fn build() { let _ = crate::module::TypeA::new(); }\n",
        vec![make_symbol("build", SymbolKind::Function, 1, 1)],
    );
    let server = make_server(make_live_index_ready(vec![target, caller]));

    let result = server
        .find_references(Parameters(super::super::FindReferencesInput {
            name: "TypeA".to_string(),
            kind: None,
            path: None,
            symbol_kind: None,
            symbol_line: None,
            limit: None,
            max_per_file: None,
            include_tests: None,
            compact: None,
            mode: None,
            direction: None,
            estimate: None,
            max_tokens: None,
            project: None,
            projects: None,
        }))
        .await;

    assert!(
        result.contains("src/caller.rs"),
        "expected fully-qualified TypeA usage in caller file: {result}"
    );
    assert!(
        result.contains("crate::module::TypeA::new()"),
        "expected call-site context in output: {result}"
    );
    assert!(
        result.contains("[qualified-path scan: confident]"),
        "expected confidence label for byte-scanned hit: {result}"
    );
}

#[tokio::test]
async fn include_tests_false_drops_test_file_references_and_the_default_keeps_them() {
    let target = make_file(
        "src/db.rs",
        b"pub fn connect() {}
pub trait Pool {}
",
        vec![
            make_symbol("connect", SymbolKind::Function, 1, 1),
            make_symbol("Pool", SymbolKind::Trait, 2, 2),
        ],
    );
    let refs = || {
        vec![
            make_ref("db", Some("crate::db"), ReferenceKind::Import, 0, None),
            make_ref(
                "connect",
                Some("crate::db::connect"),
                ReferenceKind::Call,
                1,
                Some(0),
            ),
        ]
    };
    let production = make_file_with_refs(
        "src/service.rs",
        b"use crate::db::connect;
fn run() { connect(); }
",
        vec![make_symbol("run", SymbolKind::Function, 2, 2)],
        refs(),
    );
    let mut test_refs = refs();
    test_refs.push(make_ref(
        "Pool",
        Some("MockPool"),
        ReferenceKind::Implements,
        2,
        None,
    ));
    let test = make_file_with_refs(
        "tests/service_test.rs",
        b"use crate::db::connect;
fn check() { connect(); }
impl Pool for MockPool {}
",
        vec![make_symbol("check", SymbolKind::Function, 2, 2)],
        test_refs,
    );
    let server = make_server(make_live_index_ready(vec![target, production, test]));
    let run = |input: super::super::FindReferencesInput| server.find_references(Parameters(input));
    let input =
        |include_tests: Option<bool>, path: Option<&str>| super::super::FindReferencesInput {
            name: "connect".to_string(),
            kind: Some("call".to_string()),
            path: path.map(str::to_string),
            include_tests,
            ..Default::default()
        };

    for path in [None, Some("src/db.rs")] {
        let default = run(input(None, path)).await;
        assert!(default.contains("src/service.rs"), "{path:?}: {default}");
        assert!(
            default.contains("tests/service_test.rs"),
            "{path:?}: {default}"
        );
        assert!(
            !default.contains("test files excluded"),
            "{path:?}: {default}"
        );

        let filtered = run(input(Some(false), path)).await;
        assert!(filtered.contains("src/service.rs"), "{path:?}: {filtered}");
        assert!(
            !filtered.contains("tests/service_test.rs"),
            "{path:?}: {filtered}"
        );
        assert!(
            filtered.contains("test files excluded"),
            "{path:?}: {filtered}"
        );
    }

    let implementations = |include_tests| super::super::FindReferencesInput {
        name: "Pool".to_string(),
        mode: Some("implementations".to_string()),
        include_tests,
        ..Default::default()
    };
    let default = run(implementations(None)).await;
    assert!(default.contains("MockPool"), "{default}");
    let filtered = run(implementations(Some(false))).await;
    assert!(!filtered.contains("MockPool"), "{filtered}");
}

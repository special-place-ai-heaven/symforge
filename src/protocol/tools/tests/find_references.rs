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

#[tokio::test]
async fn include_tests_false_names_the_exclusion_when_every_reference_is_in_test_files() {
    let target = make_file(
        "src/db.rs",
        b"pub fn connect() {}
pub trait Pool {}
pub struct Widget;
pub fn idle() {}
pub struct Plain;
",
        vec![
            make_symbol("connect", SymbolKind::Function, 1, 1),
            make_symbol("Pool", SymbolKind::Trait, 2, 2),
            make_symbol("Widget", SymbolKind::Struct, 3, 3),
            make_symbol("idle", SymbolKind::Function, 4, 4),
            make_symbol("Plain", SymbolKind::Struct, 5, 5),
        ],
    );
    let test = make_file_with_refs(
        "tests/db_test.rs",
        b"use crate::db::connect;
fn check() { connect(); }
impl Pool for Widget {}
",
        vec![make_symbol("check", SymbolKind::Function, 2, 2)],
        vec![
            make_ref("db", Some("crate::db"), ReferenceKind::Import, 0, None),
            make_ref(
                "connect",
                Some("crate::db::connect"),
                ReferenceKind::Call,
                1,
                Some(0),
            ),
            make_ref("Pool", Some("Widget"), ReferenceKind::Implements, 2, None),
        ],
    );
    let server = make_server(make_live_index_ready(vec![target, test]));
    let run = |input: super::super::FindReferencesInput| server.find_references(Parameters(input));

    for path in [None, Some("src/db.rs")] {
        for compact in [None, Some(true)] {
            let filtered = run(super::super::FindReferencesInput {
                name: "connect".to_string(),
                kind: Some("call".to_string()),
                path: path.map(str::to_string),
                compact,
                include_tests: Some(false),
                ..Default::default()
            })
            .await;
            assert!(
                filtered.contains(
                    "No references found for \"connect\" outside test files (include_tests=false dropped 1 test-file reference)."
                ),
                "{path:?} {compact:?}: {filtered}"
            );
            assert!(
                !filtered.contains("dead code"),
                "{path:?} {compact:?}: {filtered}"
            );
        }
    }

    let unscoped = |include_tests| super::super::FindReferencesInput {
        name: "connect".to_string(),
        include_tests,
        ..Default::default()
    };
    let default = run(unscoped(None)).await;
    let default_total = default
        .lines()
        .find_map(|line| line.split_once(" references in ")?.0.parse::<usize>().ok())
        .unwrap_or_else(|| panic!("default reference count: {default}"));
    assert!(default_total >= 2, "{default}");
    let filtered = run(unscoped(Some(false))).await;
    assert!(
        filtered.contains(&format!(
            "No references found for \"connect\" outside test files (include_tests=false dropped {default_total} test-file references)."
        )),
        "{filtered}"
    );
    assert!(!filtered.contains("dead code"), "{filtered}");
    assert!(
        !filtered.contains("no indexed references found,"),
        "{filtered}"
    );

    for name in ["Pool", "Widget"] {
        let filtered = run(super::super::FindReferencesInput {
            name: name.to_string(),
            mode: Some("implementations".to_string()),
            include_tests: Some(false),
            ..Default::default()
        })
        .await;
        assert!(
            filtered.contains(&format!(
                "No implementations found for \"{name}\" outside test files (include_tests=false dropped 1 test-file implementation)"
            )),
            "{name}: {filtered}"
        );
        assert!(!filtered.contains("class/struct"), "{name}: {filtered}");
    }

    let nothing_dropped = run(super::super::FindReferencesInput {
        name: "idle".to_string(),
        include_tests: Some(false),
        ..Default::default()
    })
    .await;
    assert!(
        nothing_dropped.contains(
            "No references found for \"idle\" outside test files (include_tests=false dropped 0 test-file references). Either the name is misspelled"
        ),
        "{nothing_dropped}"
    );
    let plain = run(super::super::FindReferencesInput {
        name: "Plain".to_string(),
        mode: Some("implementations".to_string()),
        include_tests: Some(false),
        ..Default::default()
    })
    .await;
    assert!(
        plain.contains(
            "No implementations found for \"Plain\" outside test files (include_tests=false dropped 0 test-file implementations) — it is a class/struct"
        ),
        "{plain}"
    );
}

#[tokio::test]
async fn path_scoped_references_name_the_uses_they_could_not_tie() {
    let target = make_file(
        "src/db.rs",
        b"pub fn connect() {}\n",
        vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
    );
    let user = make_file_with_refs(
        "src/user.rs",
        b"fn run() {\n    prelude::connect();\n}\n",
        vec![make_symbol("run", SymbolKind::Function, 1, 3)],
        vec![make_ref(
            "connect",
            Some("prelude::connect"),
            ReferenceKind::Call,
            1,
            Some(0),
        )],
    );
    let server = make_server(make_live_index_ready(vec![target, user]));
    for (path, noted) in [(Some("src/db.rs"), true), (None, false)] {
        let result = server
            .find_references(Parameters(super::super::FindReferencesInput {
                name: "connect".to_string(),
                path: path.map(str::to_string),
                ..Default::default()
            }))
            .await;
        assert!(result.contains("src/user.rs"), "{result}");
        assert_eq!(
            result.contains("could not be tied to this definition")
                && result.contains("src/user.rs:2"),
            noted,
            "{result}"
        );
    }
}

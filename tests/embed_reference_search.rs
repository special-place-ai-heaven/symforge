#![cfg(feature = "embed")]

use std::{
    fs,
    time::{Duration, Instant},
};
use symforge::embed::parity::reference::{DependentSearchRequest, ReferenceSearchRequest};
use symforge::embed::parity::{QueryLimits, QueryOutput, QueryRefusalKind, QueryRequest};
use symforge::embed::{
    EmbeddedSourceHandle, EmbeddedSourceSpec, ProcessIndexRuntime, SourceRuntimePhase,
};

#[test]
fn reference_query_row_budget_includes_nested_callsite_evidence() {
    let root = tempfile::tempdir().unwrap();
    let calls = (0..24)
        .map(|_| "    external_call();\n")
        .collect::<String>();
    fs::write(
        root.path().join("lib.rs"),
        format!("pub fn caller() {{\n{calls}}}\n"),
    )
    .unwrap();
    let runtime = ProcessIndexRuntime::acquire().unwrap();
    let handle = open(&runtime, root.path());
    let claim = handle
        .query(
            &QueryRequest::ReferenceSearch(ReferenceSearchRequest {
                name: "external_call".into(),
                kind: Some("call".into()),
                max_per_file: Some(50),
                ..Default::default()
            }),
            QueryLimits {
                max_results: 3,
                max_bytes: 65536,
            },
        )
        .unwrap();
    let QueryOutput::ReferenceSearch(result) = claim.value() else {
        panic!("references")
    };
    let records = result
        .files
        .iter()
        .map(|file| file.hits.len() + file.caller_declarations.len())
        .sum::<usize>()
        + result.target_candidates.len()
        + result.implementations.len();
    assert!(
        records <= 3,
        "nested evidence records exceed the aggregate row bound"
    );
    assert!(claim.truncated());
    assert!(claim.usage().rows <= 3);
}

fn open(runtime: &ProcessIndexRuntime, root: &std::path::Path) -> EmbeddedSourceHandle {
    let handle = runtime
        .open_embedded_source(EmbeddedSourceSpec::current_worktree(root.to_path_buf()))
        .unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while handle.runtime_view().phase != SourceRuntimePhase::Current {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    handle
}

#[test]
fn implementation_estimate_does_not_spend_budget_on_unreturned_evidence() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("lib.rs"),
        "pub trait Contract {}\npub struct Item;\nimpl Contract for Item {}\n",
    )
    .unwrap();
    let runtime = ProcessIndexRuntime::acquire().unwrap();
    let handle = open(&runtime, root.path());
    let claim = handle
        .query(
            &QueryRequest::ReferenceSearch(ReferenceSearchRequest {
                name: "Contract".into(),
                mode: Some("implementations".into()),
                estimate: Some(true),
                ..Default::default()
            }),
            QueryLimits {
                max_results: 1,
                max_bytes: 4096,
            },
        )
        .unwrap();
    let QueryOutput::ReferenceSearch(result) = claim.value() else {
        panic!("estimate")
    };
    assert!(result.estimated_tokens.unwrap() > 0);
    assert!(result.implementations.is_empty());
    assert_eq!(claim.usage().rows, 1);
    assert!(!claim.truncated());
}

#[test]
fn reference_search_keeps_caller_declarations_scoping_limits_and_implementations() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("lib.rs"), "pub fn target() {}\npub fn caller() { target(); target(); }\npub trait Contract { fn work(&self); }\npub struct Item;\nimpl Contract for Item { fn work(&self) {} }\n").unwrap();
    fs::write(
        root.path().join("other.rs"),
        "pub fn target() {}\npub fn unrelated() { target(); }\n",
    )
    .unwrap();
    let runtime = ProcessIndexRuntime::acquire().unwrap();
    let handle = open(&runtime, root.path());
    let result = handle
        .query(
            &QueryRequest::ReferenceSearch(ReferenceSearchRequest {
                name: "target".into(),
                path: Some("lib.rs".into()),
                symbol_kind: Some("fn".into()),
                symbol_line: Some(1),
                kind: Some("call".into()),
                max_per_file: Some(1),
                ..Default::default()
            }),
            QueryLimits::default(),
        )
        .unwrap();
    let QueryOutput::ReferenceSearch(result) = result.value() else {
        panic!("references")
    };
    assert!(result.files.iter().any(|file| file.path == "lib.rs"));
    assert!(!result.files.iter().any(|file| file.path == "other.rs"));
    assert!(result.files.iter().all(|file| file.hits.len() <= 1));
    assert!(
        result
            .files
            .iter()
            .flat_map(|file| &file.caller_declarations)
            .any(|declaration| declaration.text.contains("caller"))
    );
    let implementations = handle
        .query(
            &QueryRequest::ReferenceSearch(ReferenceSearchRequest {
                name: "Contract".into(),
                mode: Some("implementations".into()),
                direction: Some("trait".into()),
                ..Default::default()
            }),
            QueryLimits::default(),
        )
        .unwrap();
    let QueryOutput::ReferenceSearch(implementations) = implementations.value() else {
        panic!("implementations")
    };
    assert!(
        implementations
            .implementations
            .iter()
            .any(|entry| entry.implementor == "Item" && entry.trait_name == "Contract")
    );
    let invalid = handle
        .query(
            &QueryRequest::ReferenceSearch(ReferenceSearchRequest {
                name: "target".into(),
                mode: Some("unsupported".into()),
                ..Default::default()
            }),
            QueryLimits::default(),
        )
        .unwrap_err();
    // Refused by the shared value table, with MCP's text and the kind hosts match on.
    assert_eq!(invalid.kind(), QueryRefusalKind::UnsupportedOption);
    assert!(
        invalid
            .message()
            .is_some_and(|text| text.contains("\"mode\". Valid values: \"references\"")),
        "{:?}",
        invalid.message()
    );
}

#[test]
fn dependent_search_preserves_file_graph_formats_and_symbol_redirect() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("provider.rs"),
        "pub struct Target;\npub fn target() {}\n",
    )
    .unwrap();
    fs::write(root.path().join("consumer.rs"), "use crate::provider::Target;\nuse crate::provider::target;\npub fn caller() { target(); }\n").unwrap();
    let runtime = ProcessIndexRuntime::acquire().unwrap();
    let handle = open(&runtime, root.path());
    for format in ["text", "mermaid", "dot"] {
        let result = handle
            .query(
                &QueryRequest::DependentSearch(DependentSearchRequest {
                    path: "provider.rs".into(),
                    format: Some(format.into()),
                    ..Default::default()
                }),
                QueryLimits::default(),
            )
            .unwrap();
        let QueryOutput::DependentSearch(result) = result.value() else {
            panic!("dependents")
        };
        assert!(result.files.iter().any(|file| file.path == "consumer.rs"));
        match format {
            "mermaid" => {
                assert!(result.rendered.contains("graph") || result.rendered.contains("flowchart"))
            }
            "dot" => assert!(result.rendered.contains("digraph")),
            _ => assert!(result.rendered.contains("consumer.rs")),
        }
    }
    let redirected = handle
        .query(
            &QueryRequest::DependentSearch(DependentSearchRequest {
                path: "provider.rs".into(),
                name: Some("target".into()),
                ..Default::default()
            }),
            QueryLimits::default(),
        )
        .unwrap();
    let QueryOutput::DependentSearch(redirected) = redirected.value() else {
        panic!("redirect")
    };
    assert!(redirected.references.is_some());
    assert!(
        serde_json::from_str::<ReferenceSearchRequest>(r#"{"name":"target","ignored":true}"#)
            .is_err()
    );
}

#[test]
fn reference_search_include_tests_false_drops_test_file_rows_and_the_default_keeps_them() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("lib.rs"),
        "pub trait Shape {}\npub struct Real;\nimpl Shape for Real {}\npub fn target() {}\npub fn caller() { target(); }\n",
    )
    .unwrap();
    fs::create_dir_all(root.path().join("tests")).unwrap();
    fs::write(
        root.path().join("tests/shape_test.rs"),
        "struct Mock;\nimpl Shape for Mock {}\nfn check() { target(); }\n",
    )
    .unwrap();
    let runtime = ProcessIndexRuntime::acquire().unwrap();
    let handle = open(&runtime, root.path());
    let references = |include_tests: Option<bool>| {
        let claim = handle
            .query(
                &QueryRequest::ReferenceSearch(ReferenceSearchRequest {
                    name: "target".into(),
                    include_tests,
                    ..Default::default()
                }),
                QueryLimits::default(),
            )
            .unwrap();
        let QueryOutput::ReferenceSearch(result) = claim.value() else {
            panic!("references")
        };
        let mut paths: Vec<String> = result.files.iter().map(|file| file.path.clone()).collect();
        paths.sort();
        (paths, result.rendered.contains("test files excluded"))
    };
    assert_eq!(
        references(None),
        (
            vec!["lib.rs".to_string(), "tests/shape_test.rs".to_string()],
            false
        )
    );
    assert_eq!(references(Some(false)), (vec!["lib.rs".to_string()], true));
    let implementors = |include_tests: Option<bool>| {
        let claim = handle
            .query(
                &QueryRequest::ReferenceSearch(ReferenceSearchRequest {
                    name: "Shape".into(),
                    mode: Some("implementations".into()),
                    include_tests,
                    ..Default::default()
                }),
                QueryLimits::default(),
            )
            .unwrap();
        let QueryOutput::ReferenceSearch(result) = claim.value() else {
            panic!("implementations")
        };
        let mut names: Vec<String> = result
            .implementations
            .iter()
            .map(|entry| entry.implementor.clone())
            .collect();
        names.sort();
        names
    };
    assert_eq!(implementors(None), vec!["Mock", "Real"]);
    assert_eq!(implementors(Some(false)), vec!["Real"]);
}

#[test]
fn reference_search_include_tests_false_names_the_exclusion_when_every_reference_is_in_test_files()
{
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("lib.rs"),
        "pub trait Probe {}\npub struct Gadget;\npub fn only_tested() {}\n",
    )
    .unwrap();
    fs::create_dir_all(root.path().join("tests")).unwrap();
    fs::write(
        root.path().join("tests/probe_test.rs"),
        "impl Probe for Gadget {}\nfn check() { only_tested(); }\n",
    )
    .unwrap();
    let runtime = ProcessIndexRuntime::acquire().unwrap();
    let handle = open(&runtime, root.path());
    let search = |request: ReferenceSearchRequest| {
        let claim = handle
            .query(
                &QueryRequest::ReferenceSearch(request),
                QueryLimits::default(),
            )
            .unwrap();
        let QueryOutput::ReferenceSearch(result) = claim.value() else {
            panic!("reference search")
        };
        result.clone()
    };
    let default = search(ReferenceSearchRequest {
        name: "only_tested".into(),
        ..Default::default()
    });
    assert_eq!(default.total_references, 1, "{}", default.rendered);
    for compact in [None, Some(true)] {
        let filtered = search(ReferenceSearchRequest {
            name: "only_tested".into(),
            compact,
            include_tests: Some(false),
            ..Default::default()
        });
        assert_eq!(filtered.total_references, 0, "{}", filtered.rendered);
        assert!(
            filtered.rendered.contains(
                "No references found for \"only_tested\" outside test files (include_tests=false dropped 1 test-file reference)."
            ),
            "{compact:?}: {}",
            filtered.rendered
        );
        assert!(
            !filtered.rendered.contains("dead code"),
            "{compact:?}: {}",
            filtered.rendered
        );
    }
    for name in ["Probe", "Gadget"] {
        let filtered = search(ReferenceSearchRequest {
            name: name.into(),
            mode: Some("implementations".into()),
            include_tests: Some(false),
            ..Default::default()
        });
        assert!(filtered.implementations.is_empty(), "{}", filtered.rendered);
        assert!(
            filtered.rendered.contains(&format!(
                "No implementations found for \"{name}\" outside test files (include_tests=false dropped 1 test-file implementation)"
            )),
            "{name}: {}",
            filtered.rendered
        );
    }
}

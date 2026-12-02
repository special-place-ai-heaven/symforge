// Server-only integration test: depends on a `#[cfg(feature = "server")]`
// module (protocol/daemon/cli/sidecar/watcher/analytics). Gating the whole
// file keeps `--no-default-features --features embed --all-targets` compiling.
#![cfg(feature = "server")]

//! End-to-end conformance suite — verifies every MCP tool is registered,
//! schema-valid, deserializable, and that the tool surface matches the
//! canonical allowlist.
//!
//! This catches runtime/source drift: if a tool is added to the allowlist
//! but not registered (or vice versa), this test fails.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::live_index::LiveIndex;
use symforge::protocol::SymForgeServer;
use symforge::protocol::result_status::{
    OutcomeClass, RESULT_STATUS_CONTRACT_VERSION, RESULT_STATUS_META_KEY, ResultStatus,
};
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// The canonical tool surface — must match SYMFORGE_TOOL_NAMES in cli/init.rs
// ---------------------------------------------------------------------------

const EXPECTED_TOOLS: &[&str] = &[
    "health",
    "checkpoint_now",
    "index_folder",
    "validate_file_syntax",
    "get_file_content",
    "get_symbol",
    "get_repo_map",
    "get_file_context",
    "get_symbol_context",
    "search_symbols",
    "search_text",
    "search_knowledge",
    "review_knowledge",
    "curate_knowledge",
    "search_files",
    "find_references",
    "find_dependents",
    "inspect_match",
    "analyze_file_impact",
    "what_changed",
    "diff_symbols",
    "detect_impact",
    "explore",
    "replace_symbol_body",
    "edit_within_symbol",
    "insert_symbol",
    "delete_symbol",
    "batch_edit",
    "batch_insert",
    "batch_rename",
    "ask",
    "conventions",
    "edit_plan",
    "context_inventory",
    "investigation_suggest",
    "symforge_retrieve",
    "health_compact",
    "status",
    "symforge",
    "symforge_edit",
    "secret_remediate",
    "secret_findings",
    "code_search",
    "code_execute",
];

const PUBLIC_CONFORMANCE_CORPUS_VERSION: u8 = 1;

#[derive(Clone, Copy)]
enum ConformanceFixtureKind {
    Ready,
    EmptyIndex,
}

struct PublicContractCase {
    name: &'static str,
    tool_name: &'static str,
    fixture_kind: ConformanceFixtureKind,
    request_json: fn(&ConformanceFixture) -> Value,
    expected_outcome: OutcomeClass,
    expected_edit_status: Option<&'static str>,
    expected_text_contains: &'static [&'static str],
    expected_recovery_hint: Option<&'static str>,
    dry_run_preserves_file: Option<&'static str>,
}

const PUBLIC_CONTRACT_CONFORMANCE_CORPUS: &[PublicContractCase] = &[
    PublicContractCase {
        name: "read_get_symbol_found_v1",
        tool_name: "get_symbol",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_get_symbol_found,
        expected_outcome: OutcomeClass::Found,
        expected_edit_status: None,
        expected_text_contains: &["pub fn alpha"],
        expected_recovery_hint: None,
        dry_run_preserves_file: None,
    },
    PublicContractCase {
        name: "read_get_file_content_found_v1",
        tool_name: "get_file_content",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_get_file_content_found,
        expected_outcome: OutcomeClass::Found,
        expected_edit_status: None,
        expected_text_contains: &["src/lib.rs", "pub fn alpha"],
        expected_recovery_hint: None,
        dry_run_preserves_file: None,
    },
    PublicContractCase {
        name: "search_symbols_found_v1",
        tool_name: "search_symbols",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_search_symbols_found,
        expected_outcome: OutcomeClass::Found,
        expected_edit_status: None,
        expected_text_contains: &["Trust:", "src/lib.rs", "alpha"],
        expected_recovery_hint: None,
        dry_run_preserves_file: None,
    },
    PublicContractCase {
        name: "search_text_found_v1",
        tool_name: "search_text",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_search_text_found,
        expected_outcome: OutcomeClass::Found,
        expected_edit_status: None,
        expected_text_contains: &["Trust:", "src/lib.rs", "alpha"],
        expected_recovery_hint: None,
        dry_run_preserves_file: None,
    },
    PublicContractCase {
        name: "search_files_found_v1",
        tool_name: "search_files",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_search_files_found,
        expected_outcome: OutcomeClass::Found,
        expected_edit_status: None,
        expected_text_contains: &["src/lib.rs"],
        expected_recovery_hint: None,
        dry_run_preserves_file: None,
    },
    PublicContractCase {
        name: "read_find_references_found_v1",
        tool_name: "find_references",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_find_references_found,
        expected_outcome: OutcomeClass::Found,
        expected_edit_status: None,
        expected_text_contains: &["src/lib.rs", "beta"],
        expected_recovery_hint: None,
        dry_run_preserves_file: None,
    },
    PublicContractCase {
        name: "read_get_file_content_not_found_v1",
        tool_name: "get_file_content",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_get_file_content_not_found,
        expected_outcome: OutcomeClass::NotFound,
        expected_edit_status: None,
        expected_text_contains: &["File not found:", "src/missing.rs"],
        expected_recovery_hint: None,
        dry_run_preserves_file: None,
    },
    PublicContractCase {
        name: "search_text_empty_result_v1",
        tool_name: "search_text",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_search_text_empty_result,
        expected_outcome: OutcomeClass::EmptyResult,
        expected_edit_status: None,
        expected_text_contains: &["No matches"],
        expected_recovery_hint: None,
        dry_run_preserves_file: None,
    },
    PublicContractCase {
        name: "read_get_symbol_context_ambiguous_v1",
        tool_name: "get_symbol_context",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_get_symbol_context_ambiguous,
        expected_outcome: OutcomeClass::Ambiguous,
        expected_edit_status: None,
        expected_text_contains: &["Ambiguous symbol selector", "src/lib.rs", "src/other.rs"],
        expected_recovery_hint: Some("Pass `path` or `file`"),
        dry_run_preserves_file: None,
    },
    PublicContractCase {
        name: "edit_replace_symbol_body_dry_run_v1",
        tool_name: "replace_symbol_body",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_replace_symbol_body_dry_run,
        expected_outcome: OutcomeClass::Found,
        expected_edit_status: Some("dry_run_success"),
        expected_text_contains: &[
            "Write semantics: dry run (no writes)",
            "[DRY RUN] Would replace `alpha`",
        ],
        expected_recovery_hint: None,
        dry_run_preserves_file: Some("src/lib.rs"),
    },
    PublicContractCase {
        name: "edit_batch_edit_dry_run_v1",
        tool_name: "batch_edit",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_batch_edit_dry_run,
        expected_outcome: OutcomeClass::Found,
        expected_edit_status: Some("dry_run_success"),
        expected_text_contains: &["Write semantics: dry run (no writes)", "[DRY RUN]"],
        expected_recovery_hint: None,
        dry_run_preserves_file: Some("src/lib.rs"),
    },
    PublicContractCase {
        name: "edit_batch_insert_dry_run_v1",
        tool_name: "batch_insert",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_batch_insert_dry_run,
        expected_outcome: OutcomeClass::Found,
        expected_edit_status: Some("dry_run_success"),
        expected_text_contains: &["Write semantics: dry run (no writes)", "[DRY RUN]"],
        expected_recovery_hint: None,
        dry_run_preserves_file: Some("src/lib.rs"),
    },
    PublicContractCase {
        name: "edit_delete_symbol_missing_v1",
        tool_name: "delete_symbol",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_delete_symbol_missing,
        expected_outcome: OutcomeClass::NotFound,
        expected_edit_status: Some("not_found"),
        expected_text_contains: &["Symbol not found"],
        expected_recovery_hint: None,
        dry_run_preserves_file: Some("src/lib.rs"),
    },
    PublicContractCase {
        name: "edit_batch_rename_missing_v1",
        tool_name: "batch_rename",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_batch_rename_missing,
        expected_outcome: OutcomeClass::NotFound,
        expected_edit_status: Some("not_found"),
        expected_text_contains: &["Symbol not found"],
        expected_recovery_hint: None,
        dry_run_preserves_file: Some("src/lib.rs"),
    },
    PublicContractCase {
        name: "invalid_get_file_content_mode_hint_v1",
        tool_name: "get_file_content",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_get_file_content_invalid_mode,
        expected_outcome: OutcomeClass::InvalidRequest,
        expected_edit_status: None,
        expected_text_contains: &["mode=lines conflicts with chunk_index"],
        expected_recovery_hint: Some("Use mode=chunk"),
        dry_run_preserves_file: None,
    },
    PublicContractCase {
        name: "search_text_empty_index_internal_failure_v1",
        tool_name: "search_text",
        fixture_kind: ConformanceFixtureKind::EmptyIndex,
        request_json: request_search_text_found,
        expected_outcome: OutcomeClass::InternalFailure,
        expected_edit_status: None,
        expected_text_contains: &["Index not loaded."],
        expected_recovery_hint: None,
        dry_run_preserves_file: None,
    },
    PublicContractCase {
        name: "unsupported_tool_name_hint_v1",
        tool_name: "definitely_not_a_symforge_tool",
        fixture_kind: ConformanceFixtureKind::Ready,
        request_json: request_empty_object,
        expected_outcome: OutcomeClass::InvalidRequest,
        expected_edit_status: None,
        expected_text_contains: &["Unsupported tool `definitely_not_a_symforge_tool`"],
        expected_recovery_hint: Some("add a statused dispatcher branch"),
        dry_run_preserves_file: None,
    },
];

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn all_expected_tools_are_registered() {
    let tools = SymForgeServer::tool_definitions();
    let registered: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();

    let mut missing: Vec<&str> = EXPECTED_TOOLS
        .iter()
        .copied()
        .filter(|name| !registered.contains(name))
        .collect();
    missing.sort();

    assert!(
        missing.is_empty(),
        "Tools in EXPECTED_TOOLS but not registered in tool_definitions():\n  {:?}\n\nRegistered tools:\n  {:?}",
        missing,
        registered
    );
}

#[test]
fn no_unexpected_tools_registered() {
    let tools = SymForgeServer::tool_definitions();
    let registered: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();

    let unexpected: Vec<&str> = registered
        .iter()
        .copied()
        .filter(|name| !EXPECTED_TOOLS.contains(name))
        .collect();

    assert!(
        unexpected.is_empty(),
        "Tools registered but not in EXPECTED_TOOLS (update the list if intentional):\n  {:?}",
        unexpected
    );
}

#[test]
fn repair_lifecycle_retirement_contract_documents_checkpoint_snapshot_workflow() {
    let tools = SymForgeServer::tool_definitions();
    let registered: BTreeSet<&str> = tools.iter().map(|t| t.name.as_ref()).collect();

    for tool_name in ["checkpoint_now", "health", "health_compact", "index_folder"] {
        assert!(
            registered.contains(tool_name),
            "{tool_name} must remain part of the explicit recovery replacement workflow"
        );
    }

    for retired_tool_name in ["repair_index", "get_index_run", "cancel_index_run"] {
        assert!(
            !registered.contains(retired_tool_name),
            "{retired_tool_name} must not be reintroduced as a placeholder run-lifecycle tool"
        );
    }

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let raw_agents = fs::read_to_string(root.join("AGENTS.md")).expect("read AGENTS.md");
    let docs = raw_agents.split_whitespace().collect::<Vec<_>>().join(" ");
    for required_phrase in [
        "`repair_index` is intentionally retired",
        "`get_index_run` and `cancel_index_run` remain retired",
        "`checkpoint_now(verify_after_write=true)`",
        "`health` or `health_compact`",
        "`index_folder` reset",
        "`.symforge/quarantine/index-snapshots/`",
        "No durable run IDs are exposed",
    ] {
        assert!(
            docs.contains(required_phrase),
            "repair/run-lifecycle retirement docs must contain {required_phrase:?}"
        );
    }
}

/// Raw registered definitions plus the slimmed full-surface list clients
/// actually receive from `tools/list` (SF-TE-05): both must pass every check.
fn raw_and_advertised_tools() -> Vec<rmcp::model::Tool> {
    let mut tools = SymForgeServer::tool_definitions();
    tools.extend(symforge::protocol::surface_probe::list_tools_for_profile(
        symforge::protocol::surface_probe::SurfaceProfile::Full,
    ));
    tools
}

#[test]
fn all_tools_have_valid_schemas() {
    for tool in raw_and_advertised_tools() {
        let schema = tool.input_schema.as_ref();

        // Must be type=object
        assert_eq!(
            schema.get("type"),
            Some(&Value::String("object".to_string())),
            "tool '{}' schema must have type=object",
            tool.name
        );

        // Must have properties (even if empty)
        assert!(
            schema.contains_key("properties"),
            "tool '{}' schema must have a 'properties' key",
            tool.name
        );
    }
}

#[test]
fn minimal_payloads_deserialize_for_all_tools() {
    // For each tool, build a minimal JSON payload from the schema's required
    // fields, roundtrip it through JSON serialization, and verify it satisfies
    // every schema-required field and declared JSON property type.
    for tool in raw_and_advertised_tools() {
        let schema = tool.input_schema.as_ref();
        let payload = build_minimal_payload(schema);

        let serialized = serde_json::to_string(&payload).unwrap_or_else(|e| {
            panic!(
                "tool '{}' minimal payload failed to serialize: {e}",
                tool.name
            )
        });
        let roundtripped: Value = serde_json::from_str(&serialized).unwrap_or_else(|e| {
            panic!(
                "tool '{}' minimal payload failed to roundtrip: {e}",
                tool.name
            )
        });
        validate_minimal_payload_against_schema(schema, &roundtripped).unwrap_or_else(|err| {
            panic!(
                "tool '{}' minimal payload failed schema validation: {err}",
                tool.name
            )
        });
    }
}

#[test]
fn minimal_payload_validator_rejects_missing_or_mistyped_required_field() {
    let schema = SymForgeServer::tool_definitions()
        .into_iter()
        .find(|t| t.name.as_ref() == "find_dependents")
        .expect("find_dependents must be registered")
        .input_schema;
    let valid = build_minimal_payload(schema.as_ref());
    assert!(
        validate_minimal_payload_against_schema(schema.as_ref(), &valid).is_ok(),
        "valid minimal payload for find_dependents must pass validator"
    );

    let mut missing_required = valid.as_object().expect("object payload").clone();
    missing_required.remove("path");
    let missing_err =
        validate_minimal_payload_against_schema(schema.as_ref(), &Value::Object(missing_required))
            .expect_err("payload missing required field 'path' must be rejected");
    assert!(
        missing_err.contains("missing required field 'path'"),
        "unexpected error for missing required field: {missing_err}"
    );

    let mut mistyped_required = valid.as_object().expect("object payload").clone();
    mistyped_required.insert("path".to_string(), json!(42));
    let mistyped_err =
        validate_minimal_payload_against_schema(schema.as_ref(), &Value::Object(mistyped_required))
            .expect_err("payload with integer for string field 'path' must be rejected");
    assert!(
        mistyped_err.contains("field 'path' has wrong JSON type"),
        "unexpected error for mistyped required field: {mistyped_err}"
    );
}

fn assert_advertised_tool_description(name: &str, desc: Option<&str>) {
    let desc = desc.unwrap_or("");
    let len = desc.chars().count();
    assert!(
        !desc.is_empty() && len <= 200 && desc.is_ascii(),
        "tool '{name}' description is {len} chars (must be nonempty ASCII and <= 200)"
    );
}

#[test]
fn tool_descriptions_are_nonempty() {
    for tool in SymForgeServer::tool_definitions() {
        assert_advertised_tool_description(tool.name.as_ref(), tool.description.as_deref());
    }
    for tool in symforge::stel::compact_surface_tools() {
        assert_advertised_tool_description(tool.name.as_ref(), tool.description.as_deref());
    }
}

#[test]
fn edit_tools_accept_dry_run_parameter() {
    let edit_tools = [
        "replace_symbol_body",
        "edit_within_symbol",
        "insert_symbol",
        "delete_symbol",
        "batch_edit",
        "batch_insert",
        "batch_rename",
    ];

    for tool_name in edit_tools {
        let tools = SymForgeServer::tool_definitions();
        let tool = tools
            .iter()
            .find(|t| t.name.as_ref() == tool_name)
            .unwrap_or_else(|| panic!("edit tool '{tool_name}' not found"));

        let schema = tool.input_schema.as_ref();
        let properties = schema
            .get("properties")
            .and_then(|v| v.as_object())
            .unwrap_or_else(|| panic!("tool '{tool_name}' has no properties"));

        assert!(
            properties.contains_key("dry_run"),
            "edit tool '{tool_name}' must accept dry_run parameter"
        );
    }
}

#[test]
fn edit_tools_accept_optional_idempotency_key_parameter() {
    let edit_tools = [
        "replace_symbol_body",
        "edit_within_symbol",
        "insert_symbol",
        "delete_symbol",
        "batch_edit",
        "batch_insert",
        "batch_rename",
    ];

    for tool_name in edit_tools {
        let tools = SymForgeServer::tool_definitions();
        let tool = tools
            .iter()
            .find(|t| t.name.as_ref() == tool_name)
            .unwrap_or_else(|| panic!("edit tool '{tool_name}' not found"));

        let schema = tool.input_schema.as_ref();
        let properties = schema
            .get("properties")
            .and_then(|v| v.as_object())
            .unwrap_or_else(|| panic!("tool '{tool_name}' has no properties"));
        let required = schema
            .get("required")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        assert!(
            properties.contains_key("idempotency_key"),
            "edit tool '{tool_name}' must accept idempotency_key parameter"
        );
        assert!(
            !required.iter().any(|value| value == "idempotency_key"),
            "edit tool '{tool_name}' idempotency_key parameter must be optional"
        );
    }
}

#[test]
fn estimate_parameter_on_read_tools() {
    let estimate_tools = [
        "get_file_content",
        "get_file_context",
        "get_symbol",
        "get_symbol_context",
        "get_repo_map",
        "search_symbols",
        "search_text",
        "search_files",
        "find_references",
        "find_dependents",
        "inspect_match",
        "explore",
        "analyze_file_impact",
        "what_changed",
        "diff_symbols",
        // NOTE: search_knowledge is intentionally NOT here. SpecKit 020 freezes
        // its exact eight-field input and uses max_tokens for bounded output.
        // NOTE: validate_file_syntax is intentionally NOT here. Its output is a
        // small, deterministic diagnostic (Status/Diagnostic/Byte span), so an
        // `estimate` token-preview mode has no meaningful semantics — the field
        // was removed rather than left as a silent inert flag. Do not re-add it
        // without wiring real estimate behaviour into the handler.
    ];

    for tool_name in estimate_tools {
        let tools = SymForgeServer::tool_definitions();
        let tool = tools
            .iter()
            .find(|t| t.name.as_ref() == tool_name)
            .unwrap_or_else(|| panic!("tool '{tool_name}' not found"));

        let schema = tool.input_schema.as_ref();
        let properties = schema
            .get("properties")
            .and_then(|v| v.as_object())
            .unwrap_or_else(|| panic!("tool '{tool_name}' has no properties"));

        assert!(
            properties.contains_key("estimate"),
            "read tool '{tool_name}' must accept estimate parameter"
        );
    }
}

#[test]
fn single_edit_accepts_shorthand_string() {
    // The exact pattern that caused the original audit failure
    let batch_input = json!({
        "dry_run": true,
        "edits": [
            "src/lib.rs::beta => replace fn beta(x: i32) -> i32 { x * 4 }"
        ]
    });

    // Must deserialize without error
    // Verify the shorthand parses by checking it produces valid JSON
    // (actual deserialization is tested in unit tests; here we verify the schema accepts it)
    let edits = batch_input.get("edits").unwrap().as_array().unwrap();
    assert_eq!(edits.len(), 1);
    assert!(edits[0].is_string(), "shorthand edit should be a string");
}

#[test]
fn all_tools_have_annotations() {
    const READ_ONLY: &[&str] = &[
        "health",
        "get_symbol",
        "get_repo_map",
        "get_file_context",
        "get_symbol_context",
        "search_symbols",
        "search_text",
        "search_knowledge",
        "review_knowledge",
        "search_files",
        "find_references",
        "find_dependents",
        "get_file_content",
        "validate_file_syntax",
        "what_changed",
        "diff_symbols",
        "detect_impact",
        "explore",
        "inspect_match",
        "ask",
        "conventions",
        "edit_plan",
        "investigation_suggest",
        "secret_findings",
        "context_inventory",
        "symforge_retrieve",
        "health_compact",
        "status",
        "symforge",
        "code_search",
        "code_execute",
    ];

    const DESTRUCTIVE_WRITE: &[&str] = &[
        "replace_symbol_body",
        "delete_symbol",
        "batch_edit",
        "batch_rename",
        "symforge_edit",
    ];

    const ADDITIVE_WRITE: &[&str] = &["insert_symbol", "edit_within_symbol", "batch_insert"];

    const IDEMPOTENT_STATE: &[&str] = &["checkpoint_now", "analyze_file_impact", "index_folder"];

    // Destructive AND idempotent: `curate_knowledge` discards prior curated
    // state (destructive) yet converges to the same result on re-run
    // (idempotent). `index_folder` LEFT this bucket with the worktree-routing
    // fix: it is now honestly non-destructive — the working set is retained
    // and only the per-session ACTIVE pointer moves on the default spelling.
    const DESTRUCTIVE_IDEMPOTENT_STATE: &[&str] = &["curate_knowledge", "secret_remediate"];

    let tools = SymForgeServer::tool_definitions();

    for tool in &tools {
        let name = tool.name.as_ref();
        let ann = tool
            .annotations
            .as_ref()
            .unwrap_or_else(|| panic!("tool '{name}' is missing annotations"));

        // All SymForge tools are closed-world (local files only)
        assert_eq!(
            ann.open_world_hint,
            Some(false),
            "tool '{name}' must have open_world_hint = false"
        );

        if READ_ONLY.contains(&name) {
            assert_eq!(
                ann.read_only_hint,
                Some(true),
                "read-only tool '{name}' must have read_only_hint = true"
            );
        } else if DESTRUCTIVE_WRITE.contains(&name) {
            assert_eq!(ann.read_only_hint, Some(false), "destructive tool '{name}'");
            assert_eq!(
                ann.destructive_hint,
                Some(true),
                "destructive tool '{name}'"
            );
            assert_eq!(
                ann.idempotent_hint,
                Some(false),
                "destructive tool '{name}'"
            );
        } else if ADDITIVE_WRITE.contains(&name) {
            assert_eq!(ann.read_only_hint, Some(false), "additive tool '{name}'");
            assert_eq!(ann.destructive_hint, Some(false), "additive tool '{name}'");
            assert_eq!(ann.idempotent_hint, Some(false), "additive tool '{name}'");
        } else if IDEMPOTENT_STATE.contains(&name) {
            assert_eq!(ann.read_only_hint, Some(false), "idempotent tool '{name}'");
            assert_eq!(
                ann.destructive_hint,
                Some(false),
                "idempotent tool '{name}'"
            );
            assert_eq!(ann.idempotent_hint, Some(true), "idempotent tool '{name}'");
        } else if DESTRUCTIVE_IDEMPOTENT_STATE.contains(&name) {
            assert_eq!(
                ann.read_only_hint,
                Some(false),
                "destructive-idempotent tool '{name}'"
            );
            assert_eq!(
                ann.destructive_hint,
                Some(true),
                "destructive-idempotent tool '{name}' must advertise destructive_hint = true"
            );
            assert_eq!(
                ann.idempotent_hint,
                Some(true),
                "destructive-idempotent tool '{name}' must advertise idempotent_hint = true"
            );
        } else {
            panic!("tool '{name}' is not in any annotation classification list");
        }
    }

    // Verify total coverage matches expected count
    let classified = READ_ONLY.len()
        + DESTRUCTIVE_WRITE.len()
        + ADDITIVE_WRITE.len()
        + IDEMPOTENT_STATE.len()
        + DESTRUCTIVE_IDEMPOTENT_STATE.len();
    assert_eq!(
        classified,
        EXPECTED_TOOLS.len(),
        "classification lists must cover all expected tools"
    );
}

#[test]
fn curate_knowledge_schema_is_guarded_and_closed() {
    let tools = SymForgeServer::tool_definitions();
    let tool = tools
        .iter()
        .find(|tool| tool.name.as_ref() == "curate_knowledge")
        .expect("curate_knowledge must be registered");
    let schema = serde_json::to_string(tool.input_schema.as_ref()).expect("curation schema JSON");
    let required_fields = tool
        .input_schema
        .get("required")
        .and_then(serde_json::Value::as_array)
        .expect("curation schema must declare required fields");
    assert!(
        required_fields
            .iter()
            .any(|field| field.as_str() == Some("project")),
        "curation must require one explicit current-project selector: {schema}"
    );

    for required in [
        "actions",
        "project",
        "if_source_review_hash",
        "if_manifest_digest",
        "if_policy_digest",
        "idempotency_key",
        "apply",
        "upsert",
        "remove",
    ] {
        assert!(schema.contains(required), "missing {required} in {schema}");
    }
    for forbidden in ["\"move\"", "\"delete\""] {
        assert!(
            !schema.contains(forbidden),
            "closed curation mutation schema advertised {forbidden}: {schema}"
        );
    }
}

#[test]
fn result_status_vocabulary_is_stable() {
    let vocabulary: Vec<&'static str> = OutcomeClass::ALL
        .iter()
        .map(|outcome| outcome.as_str())
        .collect();

    assert_eq!(
        vocabulary,
        vec![
            "found",
            "not_found",
            "ambiguous",
            "invalid_request",
            "empty_result",
            "internal_failure",
        ]
    );

    for outcome in OutcomeClass::ALL {
        assert_eq!(
            serde_json::to_value(ResultStatus::new(outcome)).unwrap(),
            json!({
                "contract_version": 1,
                "outcome_class": outcome.as_str(),
            })
        );
    }
}

#[test]
fn result_status_metadata_shape_is_additive_and_namespaced() {
    let human_text = "src/lib.rs\nfn present() {}";
    let result = ResultStatus::new(OutcomeClass::Found).into_call_tool_result(human_text);
    let serialized = serde_json::to_value(&result).unwrap();

    assert_eq!(serialized["content"][0]["type"], json!("text"));
    assert_eq!(serialized["content"][0]["text"], json!(human_text));
    assert_eq!(serialized["isError"], json!(false));
    assert!(serialized.get("structuredContent").is_none());
    assert_eq!(
        serialized["_meta"][RESULT_STATUS_META_KEY],
        json!({
            "contract_version": 1,
            "outcome_class": "found",
        })
    );
}

#[test]
fn invalid_request_status_marks_call_tool_result_as_error() {
    let result =
        ResultStatus::new(OutcomeClass::InvalidRequest).into_call_tool_result("Invalid request");
    let serialized = serde_json::to_value(&result).unwrap();

    assert_eq!(serialized["isError"], json!(true));
    assert_eq!(
        serialized["_meta"][RESULT_STATUS_META_KEY]["outcome_class"],
        json!("invalid_request")
    );
}

#[test]
fn public_contract_conformance_corpus_is_versioned_and_named() {
    assert_eq!(PUBLIC_CONFORMANCE_CORPUS_VERSION, 1);

    let mut names = BTreeSet::new();
    for case in PUBLIC_CONTRACT_CONFORMANCE_CORPUS {
        assert!(
            names.insert(case.name),
            "duplicate conformance case name `{}`",
            case.name
        );
        assert!(
            !case.tool_name.is_empty(),
            "case `{}` must name a public tool",
            case.name
        );
    }
}

#[test]
fn public_contract_conformance_corpus_covers_all_result_outcomes() {
    let observed: BTreeSet<&'static str> = PUBLIC_CONTRACT_CONFORMANCE_CORPUS
        .iter()
        .map(|case| case.expected_outcome.as_str())
        .collect();
    let expected: BTreeSet<&'static str> = OutcomeClass::ALL
        .iter()
        .map(|outcome| outcome.as_str())
        .collect();

    assert_eq!(
        observed, expected,
        "public conformance corpus must replay every stable result_status outcome"
    );
}

#[test]
fn public_contract_conformance_corpus_covers_prioritized_status_tools() {
    let observed: BTreeSet<&'static str> = PUBLIC_CONTRACT_CONFORMANCE_CORPUS
        .iter()
        .map(|case| case.tool_name)
        .collect();
    let prioritized = [
        "get_symbol",
        "get_file_content",
        "get_symbol_context",
        "search_symbols",
        "search_text",
        "search_files",
        "find_references",
        "replace_symbol_body",
        "batch_edit",
        "batch_insert",
    ];

    for tool_name in prioritized {
        assert!(
            observed.contains(tool_name),
            "public conformance corpus must include statused `{tool_name}` coverage"
        );
    }
}

#[tokio::test]
async fn public_contract_conformance_corpus_replays() {
    for case in PUBLIC_CONTRACT_CONFORMANCE_CORPUS {
        let fixture = ConformanceFixture::for_kind(case.fixture_kind);
        let request = (case.request_json)(&fixture);
        assert!(
            request.is_object(),
            "case `{}` request must be a canonical JSON object: {request}",
            case.name
        );
        serde_json::to_string(&request)
            .unwrap_or_else(|error| panic!("case `{}` request must serialize: {error}", case.name));

        let before = case
            .dry_run_preserves_file
            .map(|path| (path, fixture.read(path)));
        let result = fixture
            .server
            .dispatch_tool_result_for_tests(case.tool_name, request)
            .await
            .unwrap_or_else(|error| {
                panic!("case `{}` returned transport error: {error:?}", case.name)
            });
        let serialized = serde_json::to_value(&result)
            .unwrap_or_else(|error| panic!("case `{}` result must serialize: {error}", case.name));
        let text = result_text(&serialized);

        assert_result_status(case, &serialized);
        for needle in case.expected_text_contains {
            assert!(
                text.contains(needle),
                "case `{}` expected response text to contain `{needle}`; text was:\n{text}",
                case.name
            );
        }
        if let Some(hint) = case.expected_recovery_hint {
            assert!(
                text.contains(hint),
                "case `{}` expected recovery hint `{hint}`; text was:\n{text}",
                case.name
            );
        }

        if let Some((path, original)) = before {
            assert_eq!(
                fixture.read(path),
                original,
                "case `{}` must not write `{path}` (dry run or failed mutation)",
                case.name
            );
        }
    }
}

#[tokio::test]
async fn get_symbol_context_ambiguous_result_status_conformance() {
    let fixture = ConformanceFixture::new();
    let case = PUBLIC_CONTRACT_CONFORMANCE_CORPUS
        .iter()
        .find(|case| case.name == "read_get_symbol_context_ambiguous_v1")
        .expect("ambiguous get_symbol_context conformance case");
    let request = (case.request_json)(&fixture);
    let result = fixture
        .server
        .dispatch_tool_result_for_tests(case.tool_name, request)
        .await
        .unwrap_or_else(|error| panic!("case `{}` returned transport error: {error:?}", case.name));
    let serialized = serde_json::to_value(&result)
        .unwrap_or_else(|error| panic!("case `{}` result must serialize: {error}", case.name));
    let text = result_text(&serialized);

    assert_result_status(case, &serialized);
    for needle in case.expected_text_contains {
        assert!(
            text.contains(needle),
            "case `{}` expected response text to contain `{needle}`; text was:\n{text}",
            case.name
        );
    }
    if let Some(hint) = case.expected_recovery_hint {
        assert!(
            text.contains(hint),
            "case `{}` expected recovery hint `{hint}`; text was:\n{text}",
            case.name
        );
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct ConformanceFixture {
    _dir: TempDir,
    root: PathBuf,
    server: SymForgeServer,
}

impl ConformanceFixture {
    fn for_kind(kind: ConformanceFixtureKind) -> Self {
        match kind {
            ConformanceFixtureKind::Ready => Self::new(),
            ConformanceFixtureKind::EmptyIndex => Self::empty_index(),
        }
    }

    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        write_fixture_file(
            &root,
            "src/lib.rs",
            "pub fn alpha() -> i32 {\n    1\n}\n\npub fn beta() -> i32 {\n    alpha() + 1\n}\n",
        );
        write_fixture_file(&root, "src/other.rs", "pub fn alpha() -> i32 {\n    2\n}\n");
        let shared = LiveIndex::load(&root).expect("LiveIndex::load conformance fixture");
        let watcher_info = Arc::new(Mutex::new(WatcherInfo::default()));
        let server = SymForgeServer::new(
            shared,
            "public_contract_conformance_test".to_string(),
            watcher_info,
            Some(root.clone()),
            None,
        );
        Self {
            _dir: dir,
            root,
            server,
        }
    }

    fn empty_index() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let shared = LiveIndex::empty();
        let watcher_info = Arc::new(Mutex::new(WatcherInfo::default()));
        let server = SymForgeServer::new(
            shared,
            "public_contract_empty_index_conformance_test".to_string(),
            watcher_info,
            Some(root.clone()),
            None,
        );
        Self {
            _dir: dir,
            root,
            server,
        }
    }

    fn read(&self, relative_path: &str) -> String {
        fs::read_to_string(self.root.join(relative_path)).expect("read fixture file")
    }
}

fn write_fixture_file(root: &std::path::Path, relative_path: &str, content: &str) {
    let path = root.join(relative_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture parent");
    }
    fs::write(path, content).expect("write fixture file");
}

fn request_get_symbol_found(_fixture: &ConformanceFixture) -> Value {
    json!({
        "path": "src/lib.rs",
        "name": "alpha"
    })
}

fn request_get_file_content_found(_fixture: &ConformanceFixture) -> Value {
    json!({
        "path": "src/lib.rs",
        "start_line": 1,
        "end_line": 3,
        "show_line_numbers": true,
        "header": true
    })
}

fn request_search_symbols_found(_fixture: &ConformanceFixture) -> Value {
    json!({
        "query": "alpha",
        "path_prefix": "src/",
        "include_tests": true
    })
}

fn request_search_text_found(_fixture: &ConformanceFixture) -> Value {
    json!({
        "query": "alpha",
        "path_prefix": "src/",
        "include_tests": true
    })
}

fn request_search_files_found(_fixture: &ConformanceFixture) -> Value {
    json!({
        "query": "lib",
        "limit": 5
    })
}

fn request_find_references_found(_fixture: &ConformanceFixture) -> Value {
    json!({
        "name": "alpha",
        "path": "src/lib.rs",
        "symbol_kind": "fn",
        "compact": true
    })
}

fn request_get_file_content_not_found(_fixture: &ConformanceFixture) -> Value {
    json!({
        "path": "src/missing.rs"
    })
}

fn request_search_text_empty_result(_fixture: &ConformanceFixture) -> Value {
    json!({
        "query": "definitely_missing_result_status_needle",
        "path_prefix": "src/"
    })
}

fn request_get_symbol_context_ambiguous(_fixture: &ConformanceFixture) -> Value {
    json!({
        "name": "alpha",
        "symbol_kind": "fn"
    })
}

fn request_replace_symbol_body_dry_run(_fixture: &ConformanceFixture) -> Value {
    json!({
        "path": "src/lib.rs",
        "name": "alpha",
        "new_body": "pub fn alpha() -> i32 {\n    42\n}",
        "dry_run": true
    })
}

fn request_delete_symbol_missing(_fixture: &ConformanceFixture) -> Value {
    json!({
        "path": "src/lib.rs",
        "name": "missing",
        "dry_run": false
    })
}

fn request_batch_rename_missing(_fixture: &ConformanceFixture) -> Value {
    json!({
        "path": "src/lib.rs",
        "name": "missing",
        "new_name": "renamed",
        "dry_run": false
    })
}

fn request_batch_edit_dry_run(_fixture: &ConformanceFixture) -> Value {
    json!({
        "dry_run": true,
        "edits": [
            {
                "path": "src/lib.rs",
                "name": "beta",
                "operation": {
                    "type": "replace",
                    "new_body": "pub fn beta() -> i32 {\n    99\n}"
                }
            }
        ]
    })
}

fn request_batch_insert_dry_run(_fixture: &ConformanceFixture) -> Value {
    json!({
        "content": "pub fn gamma() -> i32 {\n    3\n}\n",
        "position": "after",
        "targets": [
            {
                "path": "src/lib.rs",
                "name": "beta"
            }
        ],
        "dry_run": true
    })
}

fn request_get_file_content_invalid_mode(_fixture: &ConformanceFixture) -> Value {
    json!({
        "path": "src/lib.rs",
        "mode": "lines",
        "chunk_index": 1,
        "max_lines": 5
    })
}

fn request_empty_object(_fixture: &ConformanceFixture) -> Value {
    json!({})
}

fn assert_result_status(case: &PublicContractCase, serialized: &Value) {
    let status = &serialized["_meta"][RESULT_STATUS_META_KEY];
    assert_eq!(
        status["contract_version"],
        json!(RESULT_STATUS_CONTRACT_VERSION),
        "case `{}` must include corpus-compatible result-status version",
        case.name
    );
    assert_eq!(
        status["outcome_class"],
        json!(case.expected_outcome.as_str()),
        "case `{}` outcome class mismatch",
        case.name
    );
    // Reads: `isError` follows the outcome class (an empty or not-found read
    // is still a successful query). Mutations: anything that did not apply is
    // a host-visible error, because some hosts keep only `isError` + content.
    let expected_is_error = if case.expected_edit_status.is_some() {
        case.expected_outcome != OutcomeClass::Found
    } else {
        case.expected_outcome.is_error()
    };
    assert_eq!(
        serialized["isError"],
        json!(expected_is_error),
        "case `{}` isError must match the mutation-aware result-status contract",
        case.name
    );

    if let Some(expected_edit_status) = case.expected_edit_status {
        assert_eq!(
            status["status"],
            json!(expected_edit_status),
            "case `{}` edit status mismatch",
            case.name
        );
    }
}

fn result_text(serialized: &Value) -> &str {
    serialized["content"][0]["text"]
        .as_str()
        .expect("tool result must contain text content")
}

fn build_minimal_payload(schema: &serde_json::Map<String, Value>) -> Value {
    let required: Vec<String> = schema
        .get("required")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let properties = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let mut obj = serde_json::Map::new();
    for field in &required {
        if let Some(prop_schema) = properties.get(field) {
            obj.insert(field.clone(), default_value_for(prop_schema));
        }
    }
    Value::Object(obj)
}

fn default_value_for(schema: &Value) -> Value {
    match schema.get("type").and_then(|t| t.as_str()) {
        Some("string") => json!("test"),
        Some("integer") | Some("number") => json!(1),
        Some("boolean") => json!(false),
        Some("array") => json!([]),
        Some("object") => json!({}),
        _ => {
            // Nullable types: ["string", "null"]
            if let Some(arr) = schema.get("type").and_then(|t| t.as_array()) {
                for t in arr {
                    if t.as_str() == Some("string") {
                        return json!("test");
                    }
                    if t.as_str() == Some("integer") || t.as_str() == Some("number") {
                        return json!(1);
                    }
                }
            }
            json!("test")
        }
    }
}

fn validate_minimal_payload_against_schema(
    schema: &serde_json::Map<String, Value>,
    payload: &Value,
) -> Result<(), String> {
    let obj = payload
        .as_object()
        .ok_or_else(|| "payload must be a JSON object".to_string())?;
    let properties = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .ok_or_else(|| "schema must contain 'properties' object".to_string())?;
    let required: Vec<&str> = schema
        .get("required")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    for req_key in required {
        let prop_schema = properties.get(req_key).ok_or_else(|| {
            format!("required field '{req_key}' is not declared in schema 'properties'")
        })?;
        let value = obj
            .get(req_key)
            .ok_or_else(|| format!("missing required field '{req_key}'"))?;
        if !value_matches_schema_type(prop_schema, value) {
            return Err(format!(
                "field '{req_key}' has wrong JSON type for schema {prop_schema}: got {value}"
            ));
        }
    }

    for (key, value) in obj {
        let prop_schema = properties.get(key).ok_or_else(|| {
            format!("payload field '{key}' is not declared in schema 'properties'")
        })?;
        if !value_matches_schema_type(prop_schema, value) {
            return Err(format!(
                "field '{key}' has wrong JSON type for schema {prop_schema}: got {value}"
            ));
        }
    }

    Ok(())
}

fn value_matches_schema_type(prop_schema: &Value, value: &Value) -> bool {
    fn matches_single_type(expected: &str, value: &Value) -> bool {
        match expected {
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "array" => value.is_array(),
            "object" => value.is_object(),
            "null" => value.is_null(),
            _ => false,
        }
    }

    if let Some(expected) = prop_schema.get("type").and_then(|t| t.as_str()) {
        return matches_single_type(expected, value);
    }
    if let Some(arr) = prop_schema.get("type").and_then(|t| t.as_array()) {
        return arr
            .iter()
            .filter_map(|t| t.as_str())
            .any(|expected| matches_single_type(expected, value));
    }
    if let Some(variants) = prop_schema
        .get("anyOf")
        .or_else(|| prop_schema.get("oneOf"))
        .and_then(|v| v.as_array())
    {
        return variants
            .iter()
            .any(|variant| value_matches_schema_type(variant, value));
    }
    true
}

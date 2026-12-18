// Server-only integration test: depends on `#[cfg(feature = "server")]`
// surface machinery. Gating the whole file keeps
// `--no-default-features --features embed --all-targets` compiling.
#![cfg(feature = "server")]

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::collections::BTreeSet;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::live_index::LiveIndex;
use symforge::protocol::SymForgeServer;
use symforge::protocol::surface_probe::{
    SurfaceProfile, enforce_compact_surface, list_tools_for_profile, surface_profile_from_env,
};
use symforge::stel::{CODE_TOOL_NAMES, COMPACT_TOOL_NAMES, compact_surface_tools};
use symforge::watcher::WatcherInfo;

/// Names from the PRODUCTION compact `tools/list` source (`compact_surface_tools`).
fn production_compact_names() -> BTreeSet<String> {
    compact_surface_tools()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect()
}

fn advertised_names(profile: SurfaceProfile) -> BTreeSet<String> {
    list_tools_for_profile(profile)
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect()
}

fn code_names() -> BTreeSet<String> {
    CODE_TOOL_NAMES.into_iter().map(String::from).collect()
}

#[tokio::test]
async fn unset_surface_resolves_code_and_advertises_code_surface() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::clear_symforge_surface();

    let profile = surface_profile_from_env();
    assert_eq!(
        profile,
        SurfaceProfile::Code,
        "unset SYMFORGE_SURFACE must resolve to Code Mode"
    );

    assert_eq!(advertised_names(profile), code_names());
    assert!(enforce_compact_surface("search_text").is_err());
}

#[tokio::test]
async fn surface_compact_resolves_compact_and_advertises_three_tools() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("compact");

    let profile = surface_profile_from_env();
    assert_eq!(
        profile,
        SurfaceProfile::Compact,
        "SYMFORGE_SURFACE=compact must resolve to the compact-3 opt-in surface"
    );

    // Assert through the PRODUCTION list source, not the measurement probe.
    let names = production_compact_names();
    let expected: BTreeSet<String> = COMPACT_TOOL_NAMES.iter().map(|n| n.to_string()).collect();
    assert_eq!(
        names, expected,
        "production compact tools/list must advertise exactly the compact-3 surface"
    );
    assert_eq!(names.len(), 3, "compact opt-in must expose exactly 3 tools");
}

#[tokio::test]
async fn surface_full_advertises_code_mode() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");

    let profile = surface_profile_from_env();
    assert_eq!(
        profile,
        SurfaceProfile::Full,
        "SYMFORGE_SURFACE=full must retain its explicit compatibility profile"
    );

    assert_eq!(advertised_names(profile), code_names());
}

/// P1-A: on the compact opt-in surface, `tools/call` for a legacy tool is
/// REJECTED by the production dispatch gate — hiding it from `tools/list` is not
/// enough.
#[tokio::test]
async fn compact_surface_rejects_legacy_tool_call_at_dispatch() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("compact");

    assert_eq!(
        surface_profile_from_env(),
        SurfaceProfile::Compact,
        "SYMFORGE_SURFACE=compact must resolve to the compact surface"
    );

    // A representative legacy tool that is hidden from compact `tools/list`.
    let rejected = enforce_compact_surface("search_text");
    let err = rejected.expect_err(
        "compact surface must REJECT a legacy `tools/call` at dispatch, not just hide it from \
         tools/list",
    );
    assert!(
        err.message.contains("compact surface"),
        "rejection must name the compact-surface policy; got: {}",
        err.message
    );
    assert!(
        err.message.contains("code_search"),
        "rejection must point at code_search; got: {}",
        err.message
    );

    // The three advertised compact tools are NOT gated.
    for name in COMPACT_TOOL_NAMES {
        assert!(
            enforce_compact_surface(name).is_ok(),
            "advertised compact tool `{name}` must be allowed on the compact surface"
        );
    }
}

#[tokio::test]
async fn explicit_full_accepts_legacy_direct_calls() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");

    assert_eq!(
        surface_profile_from_env(),
        SurfaceProfile::Full,
        "explicit SYMFORGE_SURFACE=full must resolve to its compatibility profile"
    );

    assert!(
        enforce_compact_surface("search_text").is_ok(),
        "explicit full must allow a legacy `tools/call`"
    );
    // Compact facades are still callable on full (handlers gate them internally).
    for name in COMPACT_TOOL_NAMES {
        assert!(
            enforce_compact_surface(name).is_ok(),
            "tool `{name}` must not be dispatch-gated on the full surface"
        );
    }
}

fn core_names() -> BTreeSet<String> {
    symforge::stel::CORE_TOOL_NAMES
        .iter()
        .map(|n| n.to_string())
        .collect()
}

#[tokio::test]
async fn surface_core_resolves_core_and_advertises_core_tools() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("CORE");
    let profile = surface_profile_from_env();
    assert_eq!(profile, SurfaceProfile::Core);
    assert_eq!(advertised_names(profile), core_names());
}

#[tokio::test]
async fn unknown_surface_value_resolves_code() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("everything");
    assert_eq!(surface_profile_from_env(), SurfaceProfile::Code);
}

#[tokio::test]
async fn core_tools_are_registered() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let core = advertised_names(SurfaceProfile::Core);
    assert_eq!(
        core,
        core_names(),
        "every core name must be a registered tool"
    );
    let registered: BTreeSet<_> = SymForgeServer::tool_definitions()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert!(core.is_subset(&registered));
}

/// Listing only: on core every full-surface tool outside the core list passes
/// the production dispatch gate. The compact `symforge` facade is not one of
/// them: its own handler refuses it off compact (asserted over HTTP in
/// `serve_http_attach.rs`).
#[tokio::test]
async fn core_still_dispatches_unlisted_tools() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("core");
    assert_eq!(surface_profile_from_env(), SurfaceProfile::Core);

    let core = advertised_names(SurfaceProfile::Core);
    let unlisted: Vec<String> = SymForgeServer::tool_definitions()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .filter(|name| !core.contains(name))
        .collect();
    assert!(unlisted.contains(&"detect_impact".to_string()));
    for name in unlisted.iter().map(String::as_str) {
        assert!(
            enforce_compact_surface(name).is_ok(),
            "core profile must not refuse unlisted tool `{name}`"
        );
    }
}

// ---- #874: operator tool allow-list (`SYMFORGE_TOOLS`) ----

use stel_surface_env::EnvVarGuard;
use symforge::protocol::surface_probe::{
    TOOL_GROUPS, advertised_tools, check_tool_allow_list, connection_instructions,
    server_instructions,
};

fn allow_list(value: &str) -> (EnvVarGuard, EnvVarGuard) {
    (
        EnvVarGuard::set("SYMFORGE_TOOLS", value),
        EnvVarGuard::unset("SYMFORGE_SURFACE"),
    )
}

fn advertised_now() -> Vec<String> {
    advertised_tools()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect()
}

#[tokio::test]
async fn code_mode_entry_points_can_be_allowed_with_only_selected_legacy_tools() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _env = allow_list("code_search,code_execute,batch_edit");
    let names: BTreeSet<_> = advertised_now().into_iter().collect();
    assert_eq!(
        names,
        ["batch_edit", "code_execute", "code_search"]
            .into_iter()
            .map(String::from)
            .collect()
    );
    assert!(check_tool_allow_list().unwrap().is_empty());
    assert!(enforce_compact_surface("code_execute").is_ok());
    assert!(enforce_compact_surface("batch_edit").is_ok());
    assert!(enforce_compact_surface("batch_rename").is_err());
}

#[tokio::test]
async fn direct_index_guidance_respects_the_connection_tool_list() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    for (tools, allowed) in [
        ("status,index_folder", true),
        ("status,search_symbols", false),
    ] {
        let _env = allow_list(tools);
        let intro = connection_instructions().unwrap();
        let hint = symforge::protocol::format::empty_guard_message();
        assert_eq!(intro.contains("reindex"), allowed, "{intro}");
        assert_eq!(hint.contains("index_folder"), allowed, "{hint}");
        assert!(!hint.contains("code_execute"), "{hint}");
        if allowed {
            let tool = advertised_tools()
                .into_iter()
                .find(|t| t.name == "index_folder")
                .unwrap();
            assert!(tool.description.unwrap().contains("no API fees"));
        }
    }
}

#[tokio::test]
async fn allow_list_of_three_lists_registered_schemas() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _env = allow_list("get_symbol, SEARCH_TEXT,what_changed");

    let registered = SymForgeServer::tool_definitions();
    let listed = advertised_tools();
    let names: BTreeSet<String> = listed.iter().map(|t| t.name.to_string()).collect();
    let expected: BTreeSet<String> = ["get_symbol", "search_text", "what_changed"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(names, expected);
    for tool in listed {
        let raw = registered.iter().find(|raw| raw.name == tool.name).unwrap();
        assert_eq!(
            tool.input_schema.get("required"),
            raw.input_schema.get("required")
        );
    }
}

#[tokio::test]
async fn allow_list_refuses_any_other_tool_with_a_recoverable_message() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _env = allow_list("get_symbol,search_text,what_changed");

    for name in ["get_symbol", "search_text", "what_changed"] {
        assert!(enforce_compact_surface(name).is_ok(), "`{name}` is listed");
    }
    let err = enforce_compact_surface("status").expect_err("unlisted tool must be refused");
    assert!(err.message.contains("'status'"), "{}", err.message);
    assert!(err.message.contains("SYMFORGE_TOOLS"), "{}", err.message);
    assert!(
        err.message
            .contains("get_symbol, search_text, what_changed"),
        "the refusal lists what is callable: {}",
        err.message
    );
}

#[tokio::test]
async fn unset_or_blank_allow_list_changes_nothing() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    for value in [None, Some(" ")] {
        let _tools = match value {
            Some(v) => EnvVarGuard::set("SYMFORGE_TOOLS", v),
            None => EnvVarGuard::unset("SYMFORGE_TOOLS"),
        };
        let _surface = EnvVarGuard::set("SYMFORGE_SURFACE", "full");
        let names: BTreeSet<String> = advertised_now().into_iter().collect();
        assert_eq!(names, advertised_names(SurfaceProfile::Full));
        assert_eq!(names, code_names());
        assert_eq!(
            connection_instructions().as_deref(),
            server_instructions(SurfaceProfile::Full)
        );
        assert!(check_tool_allow_list().unwrap().is_empty());
    }
}

#[tokio::test]
async fn allow_list_groups_expand_and_mixed_lists_deduplicate() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _env = allow_list("impact, what_changed ,IMPACT,status");
    let names = advertised_now();
    let mut expected: Vec<&str> = TOOL_GROUPS
        .iter()
        .find(|(group, _)| *group == "impact")
        .unwrap()
        .1
        .to_vec();
    expected.push("status");
    let got: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    assert_eq!(got, expected.iter().copied().collect::<BTreeSet<_>>());
    assert_eq!(names.len(), expected.len(), "no duplicates: {names:?}");
}

#[tokio::test]
async fn every_legacy_allow_list_tool_is_in_exactly_one_group() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let grouped: Vec<&str> = TOOL_GROUPS
        .iter()
        .flat_map(|(_, members)| members.iter().copied())
        .collect();
    let legacy: BTreeSet<_> = SymForgeServer::tool_definitions()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .filter(|name| !matches!(name.as_str(), "symforge" | "code_search" | "code_execute"))
        .collect();
    let grouped_set: BTreeSet<String> = grouped.iter().map(|n| n.to_string()).collect();
    assert_eq!(grouped.len(), grouped_set.len(), "a tool is in two groups");
    assert_eq!(
        grouped_set, legacy,
        "groups must partition allow-listed tools"
    );
    for (group, _) in TOOL_GROUPS {
        assert!(
            !legacy.contains(group),
            "group `{group}` equals a tool name"
        );
    }
}

#[tokio::test]
async fn unknown_names_and_surface_conflicts_are_reported_not_dropped() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = EnvVarGuard::set("SYMFORGE_TOOLS", "get_symbol,bogus,symforge");
    let _surface = EnvVarGuard::set("SYMFORGE_SURFACE", "compact");

    // The allow-list wins and filters the full surface...
    assert_eq!(surface_profile_from_env(), SurfaceProfile::Full);
    assert_eq!(advertised_now(), vec!["get_symbol".to_string()]);
    // ...and every problem is reported.
    let problems = check_tool_allow_list()
        .expect("a valid name remains")
        .join("\n");
    assert!(problems.contains("bogus"), "{problems}");
    assert!(problems.contains("symforge (compact-only"), "{problems}");
    assert!(
        problems.contains("SYMFORGE_SURFACE=compact is ignored"),
        "{problems}"
    );
    let instructions = connection_instructions().unwrap();
    assert!(instructions.contains("get_symbol"), "{instructions}");
    assert!(instructions.contains("bogus"), "{instructions}");
    assert!(
        instructions.contains("SYMFORGE_SURFACE=compact"),
        "{instructions}"
    );

    let _tools = EnvVarGuard::set("SYMFORGE_TOOLS", "bogus");
    let fatal = check_tool_allow_list().expect_err("no valid name remains");
    assert!(
        fatal.contains("names no available tool") && fatal.contains("read"),
        "{fatal}"
    );
}

#[tokio::test]
async fn default_code_mode_discovers_and_executes_guidance_functions_over_mcp() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = EnvVarGuard::unset("SYMFORGE_SURFACE");
    let _tools = EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    let dir = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("src")).expect("mkdir src");
    std::fs::write(
        dir.path().join("src/math.rs"),
        "pub fn add_pair(a: i32, b: i32) -> i32 { a + b }\n",
    )
    .expect("write source");
    let root = dir.path().canonicalize().expect("canonical root");
    let index = LiveIndex::load(&root).expect("load index");
    let server = SymForgeServer::new(
        index,
        "default-surface-guidance-test".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(root),
        None,
    );

    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let server_task = tokio::spawn(async move {
        let service = rmcp::serve_server(server, server_io).await.unwrap();
        service.waiting().await.unwrap();
    });
    let (reader, mut writer) = tokio::io::split(client_io);
    let mut lines = BufReader::new(reader).lines();
    let script = "edit = edit_plan(target=\"add_pair\")\ninvestigation = investigation_suggest(focus=\"add_pair\")\n{\"edit\": edit, \"investigation\": investigation}";
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "default-guidance-test", "version": "0.1.0"},
        }}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
            "name": "code_search", "arguments": {"query": "edit_plan"},
        }}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
            "name": "code_search", "arguments": {"query": "investigation_suggest"},
        }}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {
            "name": "code_execute", "arguments": {"code": script},
        }}),
    ];
    let mut list = Value::Null;
    let mut edit_search = Value::Null;
    let mut investigation_search = Value::Null;
    let mut execute = Value::Null;
    for request in requests {
        writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("write request");
        if let Some(id) = request["id"].as_u64() {
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                .await
                .expect("response timeout")
                .expect("read response")
                .expect("response line");
            let response: Value = serde_json::from_str(&line).expect("response JSON");
            assert_eq!(response["id"], id);
            match id {
                2 => list = response,
                3 => edit_search = response,
                4 => investigation_search = response,
                5 => execute = response,
                _ => {}
            }
        }
    }
    writer.shutdown().await.expect("close client");
    drop(writer);
    drop(lines);
    server_task.await.expect("server task");

    let tool_names: BTreeSet<_> = list["result"]["tools"]
        .as_array()
        .expect("tools list")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(tool_names.contains("code_search"));
    assert!(tool_names.contains("code_execute"));
    let edit_search_text = edit_search["result"]["content"][0]["text"]
        .as_str()
        .expect("code_search text");
    assert!(
        edit_search_text.contains("def edit_plan("),
        "{edit_search_text}"
    );
    let investigation_search_text = investigation_search["result"]["content"][0]["text"]
        .as_str()
        .expect("code_search text");
    assert!(
        investigation_search_text.contains("def investigation_suggest("),
        "{investigation_search_text}"
    );
    assert_eq!(execute["result"]["isError"], false);
    let outcome: Value = serde_json::from_str(
        execute["result"]["content"][0]["text"]
            .as_str()
            .expect("code_execute text"),
    )
    .expect("code_execute JSON");
    let value = &outcome["value"];
    let edit = value["edit"].as_str().expect("edit plan rendered string");
    assert!(edit.contains("── Edit Plan ──"), "{edit}");
    assert!(!edit.contains("Outside code_execute"), "{edit}");
    let investigation = value["investigation"]
        .as_str()
        .expect("investigation rendered string");
    assert!(
        investigation.contains("── Investigation Suggestions ──"),
        "{investigation}"
    );
    assert!(
        !investigation.contains("Outside code_execute"),
        "{investigation}"
    );
}

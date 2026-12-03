//! Spec 025 (rmcp 3.x migration) — PR-B protocol-enablement battery.
//!
//! Covers, over the REAL `/mcp` Streamable HTTP path (`build_mcp_router` +
//! `apply_bearer_auth`, the same construction `serve::run` uses):
//!
//! * **SC-310** — `initialize` negotiation: 2026-07-28 is not a handshake
//!   revision in rmcp 3.3 (discover-first / per-request `_meta` only), so
//!   initialize falls back to the newest legacy version (2025-11-25);
//!   2025-06-18 still negotiates 2025-06-18.
//! * **SC-311** — discover-FIRST lifecycle: an authenticated, version-headered
//!   `server/discover` as literally the first request, then the full service
//!   surface (`tools/list`, `tools/call`, `prompts/list`, `resources/list`,
//!   `resources/read`) on the same connection, with zero handshake. The test
//!   sends no `initialize` and no `notifications/initialized` by construction
//!   and asserts it explicitly from its own request log; `on_initialized`
//!   never ran (the server stays on its startup binding throughout).
//! * **SC-312** — modern workspace binding per rung of the fallback chain
//!   (`SYMFORGE_WORKSPACE_ROOT` > `index_folder` > CWD walk) without any
//!   `notifications/initialized`; plus the structural assertion that
//!   `Peer::list_roots` is solicited only from `on_initialized`.
//! * **SC-313** — SEP-2549 cache hints on all five surfaces (`Public` + 1h on
//!   the four static lists, `Private` + 0 on `resources/read`) and
//!   deterministic `tools/list` ordering.
//! * **SC-314** — strict-metadata mixed endpoint behind bearer auth: modern
//!   negative cases (missing `_meta`, header/`_meta` disagreement,
//!   `Mcp-Method` body disagreement) rejected; a correctly formed modern
//!   request accepted; header-less legacy requests keep HTTP-200 JSON-RPC
//!   semantics (FR-309 posture pinned in `mcp_http.rs`).
//! * **SC-315** — compact-surface gate through the REAL dispatch path
//!   (HTTP `tools/call`), the binding INV-2 tripwire (FR-320).
//! * **SC-316** — FR-319 binding-evidence disclosure: statused tool,
//!   plain-`String` tool (`health`), `resources/read`, the foreign-binding
//!   negative, and the unbound disclosure.
//! * **FR-A6 / owner tests 1-2** — version-aware `resultType`: present for a
//!   modern-headered request, stripped for a header-less legacy request.
#![cfg(feature = "server")]

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::net::SocketAddr;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::live_index::LiveIndex;
use symforge::protocol::SymForgeServer;
use symforge::server::{
    AuthConfig, AuthLayerState, ServerRuntime, apply_bearer_auth, mcp_http::build_mcp_router,
};
use symforge::sidecar::governor::RequestGovernor;
use symforge::watcher::WatcherInfo;

/// Local copy of the crate's pub(crate) root normalizer: dunce-canonicalize
/// with an identity fallback for paths that do not exist.
fn normalize_root(root: &std::path::Path) -> std::path::PathBuf {
    dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

const TEST_KEY: &str = "sf_rmcp3_key";
const MODERN_VERSION: &str = "2026-07-28";
const EVIDENCE_KEY: &str = "symforge/project_evidence";

fn test_runtime() -> ServerRuntime {
    let index = LiveIndex::empty();
    let watcher_info = Arc::new(Mutex::new(WatcherInfo::default()));
    let protocol = Arc::new(SymForgeServer::new(
        Arc::clone(&index),
        "rmcp3-protocol-test".to_string(),
        watcher_info,
        None,
        None,
    ));
    let governor = Arc::new(RequestGovernor::new());
    ServerRuntime::build_runtime(
        index,
        protocol,
        governor,
        AuthConfig::new(Some(TEST_KEY.to_string())),
        None,
    )
}

struct TestServer {
    addr: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl TestServer {
    fn mcp_url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = self.join.await;
    }
}

async fn start_server(runtime: ServerRuntime) -> TestServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral loopback");
    let addr = listener.local_addr().expect("local_addr");

    let router = build_mcp_router(&runtime, addr);
    let auth_state = AuthLayerState::new(runtime.auth().clone(), true);
    let app = apply_bearer_auth(router, auth_state);

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let join = tokio::spawn(async move {
        let shutdown = async {
            let _ = rx.await;
        };
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await;
    });

    TestServer {
        addr,
        shutdown: Some(tx),
        join,
    }
}

/// A `/mcp` client that records every JSON-RPC method it sends, so SC-311 can
/// assert from the log (not just by construction) that no handshake happened.
struct McpHttpClient {
    url: String,
    client: reqwest::Client,
    next_id: u32,
    sent_methods: Vec<String>,
}

/// Extra HTTP headers for one request: `(name, value)` pairs.
type Headers<'a> = &'a [(&'a str, &'a str)];

impl McpHttpClient {
    fn new(url: String) -> Self {
        Self {
            url,
            client: reqwest::Client::new(),
            next_id: 1,
            sent_methods: Vec::new(),
        }
    }

    /// POST one JSON-RPC request; returns `(http_status, body_json)`. Never
    /// asserts success — SC-314's negative cases need the raw outcome.
    async fn call_raw(
        &mut self,
        method: &str,
        params: Value,
        headers: Headers<'_>,
    ) -> (reqwest::StatusCode, Value) {
        let id = self.next_id;
        self.next_id += 1;
        self.sent_methods.push(method.to_string());
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut request = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("Authorization", format!("Bearer {TEST_KEY}"))
            .json(&body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let resp = request.send().await.expect("request sent");
        let status = resp.status();
        let body = resp.json::<Value>().await.expect("JSON-RPC body");
        (status, body)
    }

    /// POST expecting success; returns the JSON-RPC `result`.
    async fn call(&mut self, method: &str, params: Value, headers: Headers<'_>) -> Value {
        let (status, body) = self.call_raw(method, params, headers).await;
        assert!(
            status.is_success(),
            "{method} should succeed, got {status}: {body}"
        );
        assert!(
            body.get("error").is_none(),
            "{method} should not error: {body}"
        );
        body["result"].clone()
    }
}

/// `_meta` carrying the 2026-07-28 required per-request metadata.
fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_VERSION,
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// Merge the modern `_meta` into `params`.
fn with_modern_meta(mut params: Value) -> Value {
    params["_meta"] = modern_meta();
    params
}

/// A correctly formed modern request needs the version header plus the
/// SEP-2243 standard headers agreeing with the body.
fn modern_headers(method: &str) -> Vec<(&str, &str)> {
    vec![
        ("MCP-Protocol-Version", MODERN_VERSION),
        ("Mcp-Method", method),
    ]
}

fn evidence_of(result: &Value) -> &Value {
    result
        .get("_meta")
        .and_then(|meta| meta.get(EVIDENCE_KEY))
        .unwrap_or_else(|| panic!("result must carry {EVIDENCE_KEY}: {result}"))
}

#[tokio::test]
async fn ledger_mcp_4_legacy_confirmations_block_large_work_when_declined() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let workspace = tempfile::tempdir().unwrap();
    let source = workspace.path().join("lib.rs");
    let original = "pub fn target() {}\n";
    std::fs::write(&source, original).unwrap();
    let large_root = tempfile::tempdir().unwrap();
    for n in 0..1_001 {
        std::fs::write(large_root.path().join(format!("source{n}.rs")), original).unwrap();
    }

    let insertion = format!(
        "pub fn inserted() {{\n{}}}\n",
        "    let _ = 1;\n".repeat(201)
    );
    for supports_form in [true, false] {
        let server = SymForgeServer::new(
            LiveIndex::empty(),
            "confirmation-test".to_string(),
            Arc::new(Mutex::new(WatcherInfo::default())),
            None,
            None,
        );
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let running = rmcp::serve_server(server, server_io).await.unwrap();
            let _ = running.waiting().await;
        });
        let (reader, mut writer) = tokio::io::split(client_io);
        let mut lines = BufReader::new(reader).lines();
        let mut capabilities = json!({});
        if supports_form {
            capabilities["elicitation"] = json!({});
        }
        let mut calls = vec![
            (
                1,
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "clientInfo": {"name": "confirmation-test", "version": "0.1.0"},
                    "capabilities": capabilities
                }),
                false,
            ),
            (
                2,
                "tools/call",
                json!({
                    "name": "index_folder", "arguments": {"path": workspace.path()}
                }),
                false,
            ),
            (
                3,
                "tools/call",
                json!({
                    "name": "insert_symbol", "arguments": {
                        "path": "lib.rs", "name": "target", "content": insertion,
                        "dry_run": "true"
                    }
                }),
                false,
            ),
            (
                4,
                "tools/call",
                json!({
                    "name": "insert_symbol", "arguments": {
                        "path": "lib.rs", "name": "target", "content": insertion
                    }
                }),
                supports_form,
            ),
        ];
        if supports_form {
            calls.push((
                5,
                "tools/call",
                json!({
                    "name": "index_folder", "arguments": {"path": large_root.path()}
                }),
                true,
            ));
        }
        for (id, method, params, expect_prompt) in calls {
            let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            writer
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            let mut saw_prompt = false;
            loop {
                let line =
                    tokio::time::timeout(std::time::Duration::from_secs(8), lines.next_line())
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                if frame["method"] == "elicitation/create" {
                    assert!(expect_prompt, "{frame}");
                    assert!(!saw_prompt);
                    saw_prompt = true;
                    assert_eq!(std::fs::read_to_string(&source).unwrap(), original);
                    let decline = json!({
                        "jsonrpc": "2.0", "id": frame["id"], "result": {"action": "decline"}
                    });
                    writer
                        .write_all(format!("{decline}\n").as_bytes())
                        .await
                        .unwrap();
                    continue;
                }
                if frame["id"] == id {
                    assert_eq!(
                        saw_prompt, expect_prompt,
                        "unexpected confirmation for request {id}: {frame}"
                    );
                    if expect_prompt {
                        assert_eq!(frame["result"]["isError"], true, "{frame}");
                        assert!(
                            frame["result"]["content"][0]["text"]
                                .as_str()
                                .is_some_and(|text| text.contains("Confirmation was declined")),
                            "{frame}"
                        );
                    } else {
                        assert!(frame["error"].is_null(), "{frame}");
                        assert_ne!(frame["result"]["isError"], true, "{frame}");
                    }
                    break;
                }
            }
            if id == 1 {
                writer
                    .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
                    .await
                    .unwrap();
            }
        }
        assert_eq!(
            std::fs::read_to_string(&source)
                .unwrap()
                .contains("fn inserted"),
            !supports_form
        );
        assert!(!large_root.path().join(".symforge").exists());
        drop(writer);
        drop(lines);
        server_task.await.unwrap();
    }
}

#[tokio::test]
async fn ledger_mcp_4_modern_confirmation_is_bound_to_the_original_edit_and_single_use() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let workspace = tempfile::tempdir().unwrap();
    let source = workspace.path().join("lib.rs");
    let original = format!(
        "pub fn target() {{}}\npub fn callers() {{\n{}}}\n",
        "    target();\n".repeat(21)
    );
    std::fs::write(&source, &original).unwrap();
    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());
    let mut headers = modern_headers("tools/call");
    headers.push(("Mcp-Name", "index_folder"));
    let indexed = client
        .call(
            "tools/call",
            with_modern_meta(json!({
                "name": "index_folder", "arguments": {"path": workspace.path()},
            })),
            &headers,
        )
        .await;
    assert_ne!(indexed["isError"], true, "{indexed}");
    let mut rename_headers = modern_headers("tools/call");
    rename_headers.push(("Mcp-Name", "batch_rename"));
    let mut rename = with_modern_meta(json!({
        "name": "batch_rename",
        "arguments": {"path": "lib.rs", "name": "target", "new_name": "renamed"},
    }));
    rename["_meta"]["io.modelcontextprotocol/clientCapabilities"] =
        json!({"elicitation": {"form": {}}});
    let rename_prompt = client.call("tools/call", rename, &rename_headers).await;
    assert_eq!(
        rename_prompt["resultType"], "input_required",
        "{rename_prompt}"
    );
    assert_eq!(std::fs::read_to_string(&source).unwrap(), original);

    let mut headers = modern_headers("tools/call");
    headers.push(("Mcp-Name", "symforge_edit"));
    let body = format!(
        "pub fn inserted() {{\n{}}}\n",
        "    let _ = 1;\n".repeat(201)
    );
    let mut request = with_modern_meta(json!({
        "name": "symforge_edit",
        "arguments": {
            "path": "lib.rs", "symbol": "target", "op": "insert_after",
            "body": body, "apply": false,
        },
    }));
    request["_meta"]["io.modelcontextprotocol/clientCapabilities"] = json!({
        "elicitation": {"form": {}},
    });
    let preview = client.call("tools/call", request.clone(), &headers).await;
    assert_eq!(preview["resultType"], "complete", "{preview}");
    assert_ne!(preview["isError"], true, "{preview}");
    assert_eq!(std::fs::read_to_string(&source).unwrap(), original);

    request["arguments"]["apply"] = json!(true);
    let prompt = client.call("tools/call", request.clone(), &headers).await;
    assert_eq!(prompt["resultType"], "input_required", "{prompt}");
    assert_eq!(
        prompt["inputRequests"]["confirm"]["method"], "elicitation/create",
        "{prompt}"
    );
    assert_eq!(std::fs::read_to_string(&source).unwrap(), original);

    request["requestState"] = prompt["requestState"].clone();
    request["inputResponses"] = json!({"confirm": {"action": "accept"}});
    let mut without_capability = request.clone();
    without_capability["_meta"]["io.modelcontextprotocol/clientCapabilities"] = json!({});
    let refusal = client
        .call("tools/call", without_capability, &headers)
        .await;
    assert_eq!(refusal["isError"], true, "{refusal}");
    let mut changed = request.clone();
    changed["arguments"]["body"] = json!("pub fn different() {}");
    let refusal = client.call("tools/call", changed, &headers).await;
    assert_eq!(refusal["isError"], true, "{refusal}");
    assert_eq!(std::fs::read_to_string(&source).unwrap(), original);

    let applied = client.call("tools/call", request.clone(), &headers).await;
    assert_eq!(applied["resultType"], "complete", "{applied}");
    assert_ne!(applied["isError"], true, "{applied}");
    let after = std::fs::read_to_string(&source).unwrap();
    assert_eq!(after.matches("fn inserted").count(), 1);
    let replay = client.call("tools/call", request, &headers).await;
    assert_eq!(replay["isError"], true, "{replay}");
    assert_eq!(std::fs::read_to_string(&source).unwrap(), after);

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// SC-310 — negotiation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn negotiation_modern_and_legacy_versions() {
    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());

    let modern = client
        .call(
            "initialize",
            json!({
                "protocolVersion": MODERN_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "sc310", "version": "0.0.0"},
            }),
            &[],
        )
        .await;
    assert_eq!(
        modern["protocolVersion"], "2025-11-25",
        "2026-07-28 has no initialize handshake; rmcp 3.3 falls back to the newest legacy version"
    );

    let legacy = client
        .call(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "sc310", "version": "0.0.0"},
            }),
            &[],
        )
        .await;
    assert_eq!(
        legacy["protocolVersion"], "2025-06-18",
        "requested 2025-06-18 must negotiate 2025-06-18"
    );

    server.shutdown().await;
}

/// SF-ADOPT-04: `initialize` carries the surface's routing instructions on the
/// wire, within the byte cap.
#[tokio::test]
async fn initialize_carries_surface_instructions_within_cap() {
    use symforge::protocol::surface_probe;
    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());
    let result = client
        .call(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "adopt04", "version": "0.0.0"},
            }),
            &[],
        )
        .await;
    let expected = surface_probe::server_instructions(surface_probe::surface_profile_from_env())
        .expect("full and compact surfaces carry instructions");
    let text = result["instructions"]
        .as_str()
        .expect("initialize result must carry instructions");
    assert_eq!(text, expected);
    assert!(text.len() <= surface_probe::SERVER_INSTRUCTIONS_MAX_BYTES);
    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// SC-311 — discover-first full surface, zero handshake
// ---------------------------------------------------------------------------

#[tokio::test]
async fn discover_first_serves_full_surface_without_handshake() {
    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());

    // Literally the FIRST request on the connection: server/discover,
    // version-headered and carrying the modern request metadata.
    let discover = client
        .call(
            "server/discover",
            json!({"_meta": modern_meta()}),
            &modern_headers("server/discover"),
        )
        .await;
    // The identity travels in `_meta` under the spec'd serverInfo key.
    assert_eq!(
        discover["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "symforge"
    );
    // SF-ADOPT-04: discover-first clients get the same routing instructions.
    assert_eq!(
        discover["instructions"].as_str(),
        symforge::protocol::surface_probe::server_instructions(
            symforge::protocol::surface_probe::surface_profile_from_env()
        )
    );
    let versions: Vec<&str> = discover["supportedVersions"]
        .as_array()
        .expect("discover lists protocolVersions")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    // FR-307: the advertised set is the frozen allow-list, exactly; an rmcp bump
    // must not widen or reorder it.
    assert_eq!(
        versions,
        [
            "2024-11-05",
            "2025-03-26",
            "2025-06-18",
            "2025-11-25",
            MODERN_VERSION
        ],
        "discover must advertise exactly the frozen allow-list"
    );

    // Then the full service surface on the same connection.
    let tools = client
        .call(
            "tools/list",
            with_modern_meta(json!({})),
            &modern_headers("tools/list"),
        )
        .await;
    assert!(!tools["tools"].as_array().expect("tools array").is_empty());

    let mut call_headers = modern_headers("tools/call");
    call_headers.push(("Mcp-Name", "status"));
    let call = client
        .call(
            "tools/call",
            with_modern_meta(json!({"name": "status", "arguments": {}})),
            &call_headers,
        )
        .await;
    assert!(call["content"][0]["text"].is_string());

    let prompts = client
        .call(
            "prompts/list",
            with_modern_meta(json!({})),
            &modern_headers("prompts/list"),
        )
        .await;
    assert!(prompts["prompts"].is_array());

    let resources = client
        .call(
            "resources/list",
            with_modern_meta(json!({})),
            &modern_headers("resources/list"),
        )
        .await;
    assert!(
        !resources["resources"]
            .as_array()
            .expect("resources array")
            .is_empty()
    );

    let mut read_headers = modern_headers("resources/read");
    read_headers.push(("Mcp-Name", "symforge://glossary"));
    let read = client
        .call(
            "resources/read",
            with_modern_meta(json!({"uri": "symforge://glossary"})),
            &read_headers,
        )
        .await;
    assert!(read["contents"][0]["text"].is_string());

    // Explicit round-3 asserts: no initialize, no notifications/initialized —
    // therefore `on_initialized` (the only roots-binding trigger) never ran.
    assert!(
        !client
            .sent_methods
            .iter()
            .any(|m| m == "initialize" || m == "notifications/initialized"),
        "SC-311 must complete with zero handshake, sent: {:?}",
        client.sent_methods
    );

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// SC-312 — modern binding, per rung, no handshake
// ---------------------------------------------------------------------------

/// Rung 1: `SYMFORGE_WORKSPACE_ROOT` wins, validated through the same
/// forbidden-root guard as CWD discovery.
#[tokio::test]
async fn binding_rung_env_override() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical tempdir");
    let guard = stel_surface_env::EnvVarGuard::set(
        "SYMFORGE_WORKSPACE_ROOT",
        root.to_str().expect("utf8 root"),
    );
    let resolved = symforge::discovery::find_project_root().expect("env rung binds");
    assert_eq!(normalize_root(&resolved), normalize_root(&root),);
    drop(guard);
}

/// Rung 2: `index_folder` binds an unbound server through the real dispatch
/// path — a modern client that never sent `notifications/initialized`.
#[tokio::test]
async fn binding_rung_index_folder_over_modern_dispatch() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full"); // granular tools
    let dir = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(dir.path().join("lib.rs"), "pub fn seeded() {}\n").expect("seed file");

    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());

    let mut call_headers = modern_headers("tools/call");
    call_headers.push(("Mcp-Name", "index_folder"));
    let path = dir.path().to_str().expect("utf8 tempdir").to_string();
    client
        .call(
            "tools/call",
            with_modern_meta(json!({"name": "index_folder", "arguments": {"path": path}})),
            &call_headers,
        )
        .await;

    // The next call's evidence discloses the bound root (FR-319 channel).
    let mut status_headers = modern_headers("tools/call");
    status_headers.push(("Mcp-Name", "status"));
    let status = client
        .call(
            "tools/call",
            with_modern_meta(json!({"name": "status", "arguments": {}})),
            &status_headers,
        )
        .await;
    let bound_root = evidence_of(&status)["canonical_root"]
        .as_str()
        .expect("bound root disclosed")
        .to_string();
    let expected = dir
        .path()
        .canonicalize()
        .expect("canonical tempdir")
        .to_string_lossy()
        .replace('\\', "/");
    assert!(
        normalize_root(std::path::Path::new(&bound_root))
            == normalize_root(std::path::Path::new(&expected)),
        "index_folder rung must bind {expected}, evidence says {bound_root}"
    );
    assert!(
        !client
            .sent_methods
            .iter()
            .any(|m| m == "initialize" || m == "notifications/initialized"),
        "binding must not require a handshake"
    );

    server.shutdown().await;
}

/// Mutation truth at a real transport seam: over serialized JSON-RPC, a
/// mutation that applied nothing must arrive as `isError:true`, and a dry run
/// that previewed one must not. Some hosts keep only `isError` + content, so
/// `_meta` alone cannot carry this contract.
#[tokio::test]
async fn mutation_no_apply_is_error_over_http_transport() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full"); // granular tools
    let dir = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("src")).expect("src dir");
    std::fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn present() {}\npub fn other() {}\n",
    )
    .expect("seed file");

    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());
    let path = dir.path().to_str().expect("utf8 tempdir").to_string();

    let mut index_headers = modern_headers("tools/call");
    index_headers.push(("Mcp-Name", "index_folder"));
    client
        .call(
            "tools/call",
            with_modern_meta(json!({"name": "index_folder", "arguments": {"path": path}})),
            &index_headers,
        )
        .await;

    let mut edit_headers = modern_headers("tools/call");
    edit_headers.push(("Mcp-Name", "delete_symbol"));
    let missing = client
        .call(
            "tools/call",
            with_modern_meta(json!({
                "name": "delete_symbol",
                "arguments": {"path": "src/lib.rs", "name": "missing", "dry_run": false}
            })),
            &edit_headers,
        )
        .await;
    assert_eq!(
        missing["isError"],
        json!(true),
        "a delete that found nothing to delete must be a transport-visible error: {missing}"
    );
    assert_eq!(
        missing["_meta"]["symforge/result_status"]["status"],
        json!("not_found"),
        "{missing}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/lib.rs")).expect("read back"),
        "pub fn present() {}\npub fn other() {}\n",
        "a failed mutation must not touch the file"
    );

    let preview = client
        .call(
            "tools/call",
            with_modern_meta(json!({
                "name": "delete_symbol",
                "arguments": {"path": "src/lib.rs", "name": "other", "dry_run": true}
            })),
            &edit_headers,
        )
        .await;
    assert_eq!(
        preview["isError"],
        json!(false),
        "a dry run is not a failure: {preview}"
    );
    assert_eq!(
        preview["_meta"]["symforge/result_status"]["status"],
        json!("dry_run_success"),
        "{preview}"
    );

    server.shutdown().await;
}

/// Rung 3: the CWD walk — exercised directly against `find_project_root` with
/// the env override absent (serial suite; CWD is restored on exit).
#[tokio::test]
async fn binding_rung_cwd_walk() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _env = stel_surface_env::EnvVarGuard::unset("SYMFORGE_WORKSPACE_ROOT");
    let dir = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir(dir.path().join(".git")).expect("plant .git");
    let nested = dir.path().join("src");
    std::fs::create_dir(&nested).expect("nested dir");

    let original = std::env::current_dir().expect("cwd");
    std::env::set_current_dir(&nested).expect("enter nested");
    let resolved = symforge::discovery::find_project_root();
    std::env::set_current_dir(&original).expect("restore cwd");

    let resolved = resolved.expect("cwd walk binds the .git ancestor");
    assert_eq!(
        normalize_root(&resolved),
        normalize_root(&dir.path().canonicalize().expect("canonical tempdir")),
    );
}

/// FR-314 structural assertion: the server solicits `list_roots` from exactly
/// one place — `bind_workspace_from_client_roots`, reachable only from
/// `on_initialized` — so a modern (no-handshake) client can never be blocked
/// on a roots round-trip.
#[test]
fn list_roots_is_solicited_only_from_on_initialized() {
    let source =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/protocol/mod.rs"))
            .expect("read protocol/mod.rs");
    // Count CODE solicitations only (comments also mention the API).
    let solicitations = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .filter(|line| line.contains(".list_roots("))
        .count();
    assert_eq!(
        solicitations, 1,
        "Peer::list_roots must be solicited only inside bind_workspace_from_client_roots"
    );
    let grep_others = |path: &str| {
        let full = format!("{}/{}", env!("CARGO_MANIFEST_DIR"), path);
        std::fs::read_to_string(&full)
            .map(|text| text.matches(".list_roots(").count())
            .unwrap_or(0)
    };
    assert_eq!(grep_others("src/protocol/tools.rs"), 0);
    assert_eq!(grep_others("src/server/mcp_http.rs"), 0);
}

// ---------------------------------------------------------------------------
// SC-313 — cache hints on all five surfaces + deterministic tools/list
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cache_hints_on_all_five_surfaces() {
    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());

    let static_lists = [
        ("tools/list", json!({})),
        ("prompts/list", json!({})),
        ("resources/list", json!({})),
        ("resources/templates/list", json!({})),
    ];
    for (method, params) in static_lists {
        let result = client
            .call(method, with_modern_meta(params), &modern_headers(method))
            .await;
        assert_eq!(
            result["ttlMs"], 3_600_000,
            "{method} must carry the FR-311 static-list TTL: {result}"
        );
        assert_eq!(
            result["cacheScope"], "public",
            "{method} must be publicly cacheable: {result}"
        );
    }

    let mut read_headers = modern_headers("resources/read");
    read_headers.push(("Mcp-Name", "symforge://glossary"));
    let read = client
        .call(
            "resources/read",
            with_modern_meta(json!({"uri": "symforge://glossary"})),
            &read_headers,
        )
        .await;
    assert_eq!(read["ttlMs"], 0, "reads are immediately stale (INV-4)");
    assert_eq!(
        read["cacheScope"], "private",
        "reads must never be shared-cacheable (INV-4)"
    );

    // FR-311: a cacheable surface must not shuffle.
    let names = |result: &Value| -> Vec<String> {
        result["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name").to_string())
            .collect()
    };
    let first = client
        .call(
            "tools/list",
            with_modern_meta(json!({})),
            &modern_headers("tools/list"),
        )
        .await;
    let second = client
        .call(
            "tools/list",
            with_modern_meta(json!({})),
            &modern_headers("tools/list"),
        )
        .await;
    assert_eq!(
        names(&first),
        names(&second),
        "tools/list ordering must be deterministic"
    );

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// SC-314 — strict metadata, mixed endpoint, behind bearer auth
// ---------------------------------------------------------------------------

#[tokio::test]
async fn strict_metadata_mixed_endpoint() {
    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());

    // (i) Modern header with MISSING required `_meta` → rejected.
    let (status, body) = client
        .call_raw("tools/list", json!({}), &modern_headers("tools/list"))
        .await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("required fields"),
        "missing-_meta rejection must name the gap: {body}"
    );

    // (ii) Header vs `_meta.protocolVersion` disagreement → rejected.
    let (status, body) = client
        .call_raw(
            "tools/list",
            json!({"_meta": {
                "io.modelcontextprotocol/protocolVersion": "2025-11-25",
                "io.modelcontextprotocol/clientCapabilities": {},
            }}),
            &modern_headers("tools/list"),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("does not match"),
        "version disagreement must be named: {body}"
    );

    // (iii) `Mcp-Method` header disagreeing with the body → rejected.
    let (status, body) = client
        .call_raw(
            "tools/list",
            with_modern_meta(json!({})),
            &[
                ("MCP-Protocol-Version", MODERN_VERSION),
                ("Mcp-Method", "prompts/list"),
            ],
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Mcp-Method"),
        "standard-header disagreement must be named: {body}"
    );

    // (iv) Correctly formed modern request behind bearer auth → accepted.
    let result = client
        .call(
            "tools/list",
            with_modern_meta(json!({})),
            &modern_headers("tools/list"),
        )
        .await;
    assert!(!result["tools"].as_array().expect("tools").is_empty());

    // Mixed endpoint, legacy half: a header-less request keeps HTTP-200
    // JSON-RPC semantics (FR-309) — accepted, no transport-level rejection.
    let (status, body) = client.call_raw("tools/list", json!({}), &[]).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    assert!(body.get("error").is_none(), "legacy accept intact: {body}");

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// SC-315 — compact-surface gate via the real dispatch path (INV-2 tripwire)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn compact_gate_rejects_off_surface_calls_via_real_dispatch() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _guard = stel_surface_env::set_symforge_surface("compact");

    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());

    // Off-surface tool through the REAL rmcp dispatch path → InvalidRequest.
    let (status, body) = client
        .call_raw(
            "tools/call",
            json!({"name": "get_symbol", "arguments": {"name": "anything"}}),
            &[],
        )
        .await;
    let error = &body["error"];
    assert!(
        !error.is_null(),
        "off-surface call must be rejected (status {status}): {body}"
    );
    assert_eq!(
        error["code"], -32600,
        "compact gate rejects with InvalidRequest: {body}"
    );

    // On-surface compact tool succeeds on the same path.
    let (status, body) = client
        .call_raw(
            "tools/call",
            json!({"name": "status", "arguments": {}}),
            &[],
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    assert!(
        body.get("error").is_none(),
        "on-surface compact call must succeed: {body}"
    );

    server.shutdown().await;
}

/// The production-reachable A-019 relay preserves legacy renderer bytes.
/// Central plain-String error inference must not reinterpret valid file text
/// merely because it begins with an error-shaped token.
#[tokio::test]
async fn admitted_facade_measurement_preserves_error_prefixed_source_at_wire() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let full_surface = stel_surface_env::set_symforge_surface("full");
    let dir = tempfile::TempDir::new().expect("tempdir");
    let source = "Error: ordinary repository text, not a tool failure\nstill ordinary\n";
    std::fs::write(dir.path().join("error_prefix.rs"), source).expect("seed relay fixture");

    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());

    let root = dir.path().to_str().expect("utf8 tempdir").to_string();
    client
        .call(
            "tools/call",
            json!({"name": "index_folder", "arguments": {"path": root}}),
            &[],
        )
        .await;

    drop(full_surface);
    let _compact_surface = stel_surface_env::set_symforge_surface("compact");
    let result = client
        .call(
            "tools/call",
            json!({
                "name": "symforge",
                "arguments": {
                    "_probe_legacy_tool": "get_file_content",
                    "_probe_legacy_args": {"path": "error_prefix.rs"}
                }
            }),
            &[],
        )
        .await;

    assert_eq!(result["content"][0]["text"], source, "{result}");
    assert_ne!(
        result.get("isError"),
        Some(&Value::Bool(true)),
        "raw source must not be inferred as an MCP error: {result}"
    );
    assert!(
        result
            .get("_meta")
            .and_then(|meta| meta.get("symforge/result_status"))
            .is_none(),
        "measurement relay must remain result-status-free: {result}"
    );
    let evidence = evidence_of(&result);
    assert!(evidence["project_id"].is_string(), "{evidence}");

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// SC-316 — FR-319 binding evidence disclosure
// ---------------------------------------------------------------------------

#[tokio::test]
async fn evidence_disclosed_on_statused_plain_and_resource_results() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full"); // granular tools
    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());

    // (a) A statused tool result carries the evidence key.
    let mut status_headers = modern_headers("tools/call");
    status_headers.push(("Mcp-Name", "status"));
    let statused = client
        .call(
            "tools/call",
            with_modern_meta(json!({"name": "status", "arguments": {}})),
            &status_headers,
        )
        .await;
    let evidence = evidence_of(&statused);
    assert!(evidence["project_id"].is_string(), "{evidence}");

    // (b) A plain-`String` tool (health) — previously meta-less — now carries
    // it via the central seam (parity exception documented in spec 025).
    let mut health_headers = modern_headers("tools/call");
    health_headers.push(("Mcp-Name", "health"));
    let health = client
        .call(
            "tools/call",
            with_modern_meta(json!({"name": "health", "arguments": {}})),
            &health_headers,
        )
        .await;
    let evidence = evidence_of(&health);
    assert!(evidence["project_id"].is_string(), "{evidence}");

    // (c) A resources/read result carries it too.
    let mut read_headers = modern_headers("resources/read");
    read_headers.push(("Mcp-Name", "symforge://glossary"));
    let read = client
        .call(
            "resources/read",
            with_modern_meta(json!({"uri": "symforge://glossary"})),
            &read_headers,
        )
        .await;
    let evidence = evidence_of(&read);
    assert!(evidence["project_id"].is_string(), "{evidence}");

    // (e) Unbound server: the disclosure is the EXPLICIT unbound shape —
    // project_id "unbound", no canonical root — never a silently missing key.
    assert_eq!(evidence["project_id"], "unbound", "{evidence}");
    assert!(evidence["canonical_root"].is_null(), "{evidence}");

    server.shutdown().await;
}

/// (d) The negative case: a server bound to repository A answers a client
/// expecting repository B — the evidence discloses the FOREIGN binding rather
/// than results passing silently.
#[tokio::test]
async fn evidence_discloses_foreign_binding() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full"); // granular tools
    let repo_a = tempfile::TempDir::new().expect("repo A");
    std::fs::write(repo_a.path().join("a.rs"), "pub fn a() {}\n").expect("seed A");
    let repo_b = tempfile::TempDir::new().expect("repo B");

    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());

    let mut index_headers = modern_headers("tools/call");
    index_headers.push(("Mcp-Name", "index_folder"));
    let path_a = repo_a.path().to_str().expect("utf8 A").to_string();
    client
        .call(
            "tools/call",
            with_modern_meta(json!({"name": "index_folder", "arguments": {"path": path_a}})),
            &index_headers,
        )
        .await;

    let mut status_headers = modern_headers("tools/call");
    status_headers.push(("Mcp-Name", "status"));
    let statused = client
        .call(
            "tools/call",
            with_modern_meta(json!({"name": "status", "arguments": {}})),
            &status_headers,
        )
        .await;
    let disclosed = evidence_of(&statused)["canonical_root"]
        .as_str()
        .expect("bound root disclosed")
        .to_string();

    let normalize = |p: &std::path::Path| normalize_root(p);
    let root_a = repo_a.path().canonicalize().expect("canonical A");
    let root_b = repo_b.path().canonicalize().expect("canonical B");
    assert_eq!(
        normalize(std::path::Path::new(&disclosed)),
        normalize(&root_a),
        "evidence must name the ACTUAL binding"
    );
    assert_ne!(
        normalize(std::path::Path::new(&disclosed)),
        normalize(&root_b),
        "a client expecting repo B can detect the foreign binding"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn foreign_selector_early_errors_never_attach_home_evidence() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full"); // granular tools
    let repo_a = tempfile::TempDir::new().expect("repo A");
    std::fs::write(repo_a.path().join("a.rs"), "pub fn a() {}\n").expect("seed A");
    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());

    let mut index_headers = modern_headers("tools/call");
    index_headers.push(("Mcp-Name", "index_folder"));
    client
        .call(
            "tools/call",
            with_modern_meta(json!({
                "name": "index_folder",
                "arguments": {"path": repo_a.path().to_str().expect("utf8 A")},
            })),
            &index_headers,
        )
        .await;

    let mut symforge_headers = modern_headers("tools/call");
    symforge_headers.push(("Mcp-Name", "symforge"));
    let cases = [
        json!({
            "name": "symforge",
            "arguments": {"query": "", "project": "foreign-project"},
        }),
        json!({
            "name": "symforge",
            "arguments": {
                "query": "measurement",
                "_probe_legacy_tool": "get_file_content",
                "_probe_legacy_args": {"path": 7, "project": "foreign-project"},
            },
        }),
    ];

    for params in cases {
        let result = client
            .call("tools/call", with_modern_meta(params), &symforge_headers)
            .await;
        assert_eq!(
            evidence_of(&result),
            &json!({
                "bound": false,
                "reason": "project_evidence_unavailable",
            }),
            "an early foreign-selector error must not inherit HOME: {result}"
        );
    }

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// FR-A6 / owner tests 1-2 — version-aware `resultType` on the wire
// ---------------------------------------------------------------------------

#[tokio::test]
async fn result_type_present_for_modern_stripped_for_legacy() {
    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());

    // Modern-headered peer sees the SEP-2322 discriminator.
    let modern = client
        .call(
            "tools/list",
            with_modern_meta(json!({})),
            &modern_headers("tools/list"),
        )
        .await;
    assert_eq!(
        modern["resultType"], "complete",
        "modern peers must see resultType: {modern}"
    );

    // Header-less legacy peer has the key STRIPPED by the SDK.
    let (status, body) = client.call_raw("tools/list", json!({}), &[]).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert!(
        body["result"].get("resultType").is_none(),
        "legacy peers must not see resultType: {body}"
    );

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// SEP-2640 Skills over MCP
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sep2640_skills_over_http() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());
    let discover = client
        .call(
            "server/discover",
            json!({"_meta": modern_meta()}),
            &modern_headers("server/discover"),
        )
        .await;
    assert_eq!(
        discover["capabilities"]["extensions"]["io.modelcontextprotocol/skills"]["directoryRead"],
        true,
        "discover must advertise SEP-2640 skills with directoryRead: {discover}"
    );
    let skills = client
        .call(
            "skills/list",
            with_modern_meta(json!({})),
            &modern_headers("skills/list"),
        )
        .await;
    assert_eq!(skills["resultType"], "complete");
    assert_eq!(skills["cacheScope"], "public");
    let skill_items = skills["skills"].as_array().expect("skills array");
    let names: Vec<_> = skill_items
        .iter()
        .map(|skill| skill["frontmatter"]["name"].as_str().expect("skill name"))
        .collect();
    assert_eq!(
        names,
        [
            "code-mode",
            "safe-refactor",
            "security-review",
            "triage-debug"
        ]
    );

    let code_mode_uri = "skill://code-mode/SKILL.md";
    let got = client
        .call(
            "skills/get",
            with_modern_meta(json!({"uri": code_mode_uri})),
            &modern_headers("skills/get"),
        )
        .await;
    assert_eq!(got["skill"]["frontmatter"]["name"], "code-mode");

    let dir_read = client
        .call(
            "resources/directory/read",
            with_modern_meta(json!({"uri": "skill://code-mode/references"})),
            &modern_headers("resources/directory/read"),
        )
        .await;
    assert_eq!(dir_read["resources"][0]["name"], "patterns.md");

    let mut read_headers = modern_headers("resources/read");
    read_headers.push(("Mcp-Name", code_mode_uri));
    let read_md = client
        .call(
            "resources/read",
            with_modern_meta(json!({"uri": code_mode_uri})),
            &read_headers,
        )
        .await;
    assert_eq!(read_md["cacheScope"], "public");
    assert!(
        read_md["contents"][0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("# SymForge Code Mode Playbook"))
    );

    let legacy_uri = "skill://symforge-code-mode/SKILL.md";
    let (_, legacy_get) = client
        .call_raw(
            "skills/get",
            with_modern_meta(json!({"uri": legacy_uri})),
            &modern_headers("skills/get"),
        )
        .await;
    assert_eq!(legacy_get["error"]["code"], -32602, "{legacy_get}");

    let mut legacy_headers = modern_headers("resources/read");
    legacy_headers.push(("Mcp-Name", legacy_uri));
    let alias = client
        .call(
            "resources/read",
            with_modern_meta(json!({"uri": legacy_uri})),
            &legacy_headers,
        )
        .await;
    assert_eq!(alias["contents"][0]["text"], read_md["contents"][0]["text"]);

    server.shutdown().await;
}

#[tokio::test]
async fn ledger_mcp_3_index_folder_stays_synchronous_when_client_offers_tasks() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let server = start_server(test_runtime()).await;
    let mut client = McpHttpClient::new(server.mcp_url());
    let discover = client
        .call(
            "server/discover",
            json!({"_meta": modern_meta()}),
            &modern_headers("server/discover"),
        )
        .await;
    assert!(
        discover["capabilities"]["extensions"]["io.modelcontextprotocol/tasks"].is_null(),
        "full surface must not advertise tasks: {discover}"
    );
    let tmp_ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp_ws.path().join("lib.rs"),
        "pub fn demo() -> usize { 1 }\n",
    )
    .unwrap();
    let ws_str = tmp_ws.path().to_string_lossy().into_owned();

    let mut index_headers = modern_headers("tools/call");
    index_headers.push(("Mcp-Name", "index_folder"));
    let sync_index = client
        .call(
            "tools/call",
            with_modern_meta(json!({
                "name": "index_folder",
                "arguments": {"path": ws_str},
            })),
            &index_headers,
        )
        .await;
    assert_eq!(sync_index["resultType"], "complete", "{sync_index}");

    let tasks_meta = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_VERSION,
        "io.modelcontextprotocol/clientCapabilities": {
            "extensions": {
                "io.modelcontextprotocol/tasks": {}
            }
        }
    });

    let mut status_headers = modern_headers("tools/call");
    status_headers.push(("Mcp-Name", "status"));
    let fast_status = client
        .call(
            "tools/call",
            json!({
                "_meta": tasks_meta.clone(),
                "name": "status",
                "arguments": {},
            }),
            &status_headers,
        )
        .await;
    assert_eq!(
        fast_status["resultType"], "complete",
        "fast tools must never force task polling: {fast_status}"
    );

    let created = client
        .call(
            "tools/call",
            json!({
                "_meta": tasks_meta.clone(),
                "name": "index_folder",
                "arguments": {"path": ws_str},
            }),
            &index_headers,
        )
        .await;
    assert_eq!(created["resultType"], "complete", "{created}");
    assert!(
        created["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("Indexed ")),
        "result must report completed indexing: {created}"
    );
    assert_eq!(evidence_of(&created)["index_state"], "Ready");
    assert_eq!(evidence_of(&created)["index_files"], 1);

    let mut task_headers = modern_headers("tasks/get");
    task_headers.push(("Mcp-Name", "unknown-task"));
    let (_, reply) = client
        .call_raw(
            "tasks/get",
            json!({"_meta": tasks_meta, "taskId": "unknown-task"}),
            &task_headers,
        )
        .await;
    assert_eq!(reply["error"]["code"], -32601, "{reply}");
    server.shutdown().await;
}

#[tokio::test]
async fn skills_and_retired_tasks_capabilities_across_profiles() {
    let _lock = stel_surface_env::COMPACT_ENV_LOCK.lock().await;

    {
        let _surface = stel_surface_env::set_symforge_surface("code");
        let server = start_server(test_runtime()).await;
        let mut client = McpHttpClient::new(server.mcp_url());
        let discover = client
            .call(
                "server/discover",
                json!({"_meta": modern_meta()}),
                &modern_headers("server/discover"),
            )
            .await;
        assert_eq!(
            discover["capabilities"]["extensions"]["io.modelcontextprotocol/skills"]["directoryRead"],
            true
        );
        assert!(
            discover["capabilities"]["extensions"]["io.modelcontextprotocol/tasks"].is_null(),
            "code surface must not advertise tasks: {discover}"
        );

        // Unknown pagination cursor on skills/list must fail with -32602.
        let (_status, bad_cursor) = client
            .call_raw(
                "skills/list",
                with_modern_meta(json!({"cursor": "bogus"})),
                &modern_headers("skills/list"),
            )
            .await;
        assert_eq!(bad_cursor["error"]["code"], -32602, "{bad_cursor}");
        server.shutdown().await;
    }

    {
        let _surface = stel_surface_env::set_symforge_surface("compact");
        let server = start_server(test_runtime()).await;
        let mut client = McpHttpClient::new(server.mcp_url());
        let discover = client
            .call(
                "server/discover",
                json!({"_meta": modern_meta()}),
                &modern_headers("server/discover"),
            )
            .await;
        assert!(
            discover["capabilities"]["extensions"]["io.modelcontextprotocol/skills"].is_null(),
            "compact surface must not advertise Code Mode skills: {discover}"
        );
        assert!(
            discover["capabilities"]["extensions"]["io.modelcontextprotocol/tasks"].is_null(),
            "compact surface must not advertise tasks: {discover}"
        );
        server.shutdown().await;
    }
}

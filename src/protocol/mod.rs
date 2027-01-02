pub mod ccr;
pub mod code_mode_tools;
pub mod conventions;
pub(crate) mod deferred_stdio;
pub(crate) mod edit;
pub(crate) mod edit_format;
pub mod edit_hooks;
pub mod edit_plan;
pub(crate) mod edit_tools;
mod elicitation;
pub mod explore;
pub mod format;
pub mod investigation;
pub(crate) mod knowledge_curation;
pub(crate) mod knowledge_model;
pub(crate) mod knowledge_review;
pub(crate) mod knowledge_search;
pub mod prompts;
// Public within the crate tree for the C5 seam anchor `ReadGate` (reachable
// externally only through the repo-internal test door).
pub mod read_gate;
pub(crate) mod read_tools;
pub(crate) mod repeat;
pub mod resources;
pub mod result_status;
pub(crate) mod search_format;
pub(crate) mod search_tools;
pub use crate::knowledge::secret_dismissals;
pub(crate) mod secret_remediate;
pub(crate) mod serve_projects;
pub mod session;
pub mod skills;
pub mod smart_query;
pub(crate) mod stale_connector;
pub(crate) mod stdio_relay;
pub mod surface_probe;
pub(crate) mod tool_contract;
pub mod tools;
pub mod withheld;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};

use rmcp::RoleServer;
use rmcp::handler::server::router::prompt::PromptRouter;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::model::{
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    ReadResourceRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ServerHandler, tool_handler};

tokio::task_local! {
    static CODE_EXECUTE_NO_PROXY_RETRY: bool;
}

pub(crate) async fn with_code_execute_no_proxy_retry<F, T>(future: F) -> T
where
    F: std::future::Future<Output = T>,
{
    CODE_EXECUTE_NO_PROXY_RETRY.scope(true, future).await
}

use crate::domain::{
    CapabilityStatus, CapabilityUnavailableReason, ControlStateDir, ProjectStateDir, StatePlacement,
};
use crate::live_index::SharedIndex;
use crate::protocol::result_status::OutcomeClass;
use crate::sidecar::TokenStats;
use crate::watcher::WatcherInfo;

/// Tracks in-flight durable-ledger `spawn_blocking` writes so [`crate::server::serve::run`]
/// can drain them on shutdown instead of dropping economics events scheduled
/// just before SIGINT/SIGTERM (review finding P2-3).
///
/// Dependency-free: an atomic in-flight counter polled by [`Self::drain`]. Each
/// scheduled write holds a [`LedgerWriteGuard`] whose `Drop` decrements the
/// counter when the blocking write returns.
#[cfg(feature = "server")]
#[derive(Debug, Default)]
pub struct LedgerWriteTracker {
    in_flight: std::sync::atomic::AtomicUsize,
}

#[cfg(feature = "server")]
impl LedgerWriteTracker {
    /// Register a write about to be scheduled; the returned guard decrements the
    /// in-flight count on drop (i.e. when the blocking write completes).
    fn begin(self: &std::sync::Arc<Self>) -> LedgerWriteGuard {
        self.in_flight
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        LedgerWriteGuard(std::sync::Arc::clone(self))
    }

    /// Number of durable writes still in flight.
    fn pending(&self) -> usize {
        self.in_flight.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Wait until every scheduled durable write completes, or `timeout` elapses
    /// (whichever comes first). Polls the in-flight counter; on timeout it logs
    /// the residual count rather than blocking shutdown indefinitely.
    pub async fn drain(&self, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while self.pending() != 0 {
            if std::time::Instant::now() >= deadline {
                tracing::warn!(
                    pending = self.pending(),
                    "durable ledger drain timed out; some economics events may be unwritten"
                );
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

/// Guard returned by [`LedgerWriteTracker::begin`]; decrements the in-flight
/// count when the blocking durable write completes (on drop).
#[cfg(feature = "server")]
struct LedgerWriteGuard(std::sync::Arc<LedgerWriteTracker>);

#[cfg(feature = "server")]
impl Drop for LedgerWriteGuard {
    fn drop(&mut self) {
        self.0
            .in_flight
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

#[cfg(all(test, feature = "server"))]
mod ledger_write_tracker_tests {
    use super::LedgerWriteTracker;
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn drain_returns_after_pending_write_completes() {
        let tracker = Arc::new(LedgerWriteTracker::default());
        let guard = tracker.begin();
        assert_eq!(tracker.pending(), 1);
        // Release the guard shortly; drain must wait for it, then return.
        let t2 = Arc::clone(&tracker);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(guard);
            let _ = &t2;
        });
        tracker.drain(Duration::from_secs(2)).await;
        assert_eq!(
            tracker.pending(),
            0,
            "drain returned with a write still pending"
        );
    }

    #[tokio::test]
    async fn drain_times_out_without_hanging_on_a_stuck_write() {
        let tracker = Arc::new(LedgerWriteTracker::default());
        let _held = tracker.begin(); // never released => simulates a stuck write
        let start = std::time::Instant::now();
        tracker.drain(Duration::from_millis(50)).await;
        assert!(
            start.elapsed() >= Duration::from_millis(50),
            "drain returned before the timeout elapsed"
        );
        assert_eq!(tracker.pending(), 1, "stuck write must still be counted");
    }
}
/// Reconnect rediscovery cadence for a degraded daemon proxy: at most one
/// reconnect attempt per cooldown, so a dead endpoint neither pins the client
/// forever nor storms the daemon spawn path.
pub(crate) const DAEMON_RECONNECT_COOLDOWN: std::time::Duration =
    std::time::Duration::from_secs(30);

/// Degradation state for the daemon proxy. A degraded client must recover
/// across daemon ENDPOINT replacement (bounded rediscovery), not just when
/// the same endpoint heals — the sticky-degraded incident class.
#[derive(Default, Debug)]
pub(crate) struct DaemonDegradation {
    pub degraded: bool,
    /// Failure class of the last proxy failure (error text; never secrets).
    pub last_failure: Option<String>,
    pub last_failure_at: Option<std::time::Instant>,
    /// Base URL (no auth material) of the endpoint that last failed.
    pub last_endpoint: Option<String>,
    /// Last reconnect ATTEMPT — bounds rediscovery to one per cooldown.
    pub last_reconnect_attempt: Option<std::time::Instant>,
}

/// Health-renderable snapshot of the degradation state.
#[derive(Debug, Clone)]
pub struct DaemonDegradationSnapshot {
    pub endpoint: String,
    pub last_failure: String,
    pub retry_after_secs: u64,
}

#[derive(Debug, Clone)]
pub(crate) enum DaemonRecoveryOutcome {
    Reconnected,
    Failed(String),
}

struct ActiveDaemonRecoveryFlight {
    outcome: tokio::sync::watch::Receiver<Option<DaemonRecoveryOutcome>>,
    /// Set when `index_folder` (which already holds the activation lane across
    /// its proxy call) joins this flight. Recovery must stop waiting for that
    /// lane or the two wait on each other forever.
    skip_activation_lane_wait: Arc<tokio::sync::Notify>,
}

/// Single-flight daemon recovery. A timed-out reader stops waiting at its
/// recovery budget; the shared task keeps running and the next caller joins
/// the same flight instead of spawning duplicate session opens/restores.
#[derive(Default)]
pub(crate) struct DaemonRecoveryCoordinator {
    current: Mutex<Option<ActiveDaemonRecoveryFlight>>,
}

#[cfg(any(test, feature = "__test-internals"))]
async fn daemon_recovery_test_delay() {
    if let Some(milliseconds) = std::env::var("SYMFORGE_TEST_DAEMON_RECOVERY_PRE_LANE_DELAY_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|milliseconds| *milliseconds > 0)
    {
        tokio::time::sleep(std::time::Duration::from_millis(milliseconds.min(10_000))).await;
    }
}

#[cfg(not(any(test, feature = "__test-internals")))]
async fn daemon_recovery_test_delay() {}

/// The MCP server struct.
///
/// Holds a `SharedIndex` and a `ToolRouter` generated by the `#[tool_router]` macro.
/// Holds a `PromptRouter` generated by the `#[prompt_router]` macro.
/// The `project_name` field is passed through to `format::repo_outline`.
/// The `watcher_info` field is read by the health tool to report live watcher state.
/// The `repo_root` field is used by `index_folder` to restart the watcher at a new root.
/// The `token_stats` field provides live hook token savings to the health tool (AD-4 simpler path).
#[derive(Clone)]
pub struct SymForgeServer {
    // C4 (Feature 020 Slice 4, D1): held through the typed handle — the frozen
    // publication_roots census retires bare `SharedIndex` state fields.
    pub(crate) index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle,
    pub(crate) tool_router: ToolRouter<Self>,
    pub(crate) prompt_router: PromptRouter<Self>,
    pub(crate) project_name: String,
    pub(crate) watcher_info: Arc<Mutex<WatcherInfo>>,
    /// MUST NOT be held across `.await`. Use `.lock().take()` and
    /// `.lock().replace(...)` around async work; `parking_lot::Mutex` is
    /// non-async and held-across-await would deadlock the runtime.
    /// Some only in local-stdio mode where this server owns its watcher.
    /// None in daemon-proxy mode and daemon-degraded mode.
    pub(crate) watcher_handle: Arc<Mutex<Option<crate::watcher::WatcherTaskHandle>>>,
    /// Root directory the watcher is currently watching. Stored in shared mutable
    /// state so local stdio tools can keep using the latest project root after
    /// `index_folder` rebinds the server to a new workspace.
    pub(crate) repo_root: Arc<RwLock<Option<PathBuf>>>,
    pub(crate) code_mode_activation_lane: Arc<tokio::sync::Mutex<()>>,
    /// Session-scoped opened secondary checkout state for standalone Code Mode.
    /// Shared across server clones in one long-lived stdio session; dropped or
    /// cleared on project switch/teardown so resources are bounded and released.
    pub(crate) shared_read_checkout_cache: Arc<crate::codemode::backend::SharedCheckoutCache>,
    /// Persistence placement selected for the currently bound project.
    ///
    /// Kept beside `repo_root` so checkpoint/reset paths consume the same typed
    /// placement selected during binding instead of reconstructing
    /// `<source>/.symforge`. A mixed root/placement observation during a
    /// concurrent rebind is fail-closed by the persistence root-ID check.
    pub(crate) state_placement: Arc<RwLock<Option<StatePlacement>>>,
    /// Process-global coordination namespace selected once for daemon/sidecar
    /// discovery. It is independent from the bound project's persistence
    /// placement and must never be reconstructed from the source root.
    pub(crate) control_state_dir: Option<ControlStateDir>,
    /// Runtime durability of the selected project-state owner. Placement is
    /// stable for the binding lifetime; a later write failure changes only this
    /// health signal and the capabilities derived from it.
    pub(crate) persistence_health: Arc<RwLock<CapabilityStatus>>,
    /// One ledger-mutation coordinator shared by every session bound to the
    /// same project runtime. It owns preview/apply serialization, durability
    /// probe caching, durable replay, and crash recovery for Gate K.
    pub(crate) curation_coordinator: Arc<knowledge_curation::KnowledgeCurationCoordinator>,
    /// Shared token stats from the HTTP sidecar. Present when the sidecar is running.
    /// The health tool reads this to display token savings accumulated during the session.
    pub(crate) token_stats: Option<Arc<TokenStats>>,
    /// Optional daemon-backed proxy session. When present, tool calls are forwarded to the
    /// shared daemon-owned project runtime instead of the local in-process index.
    /// Wrapped in `tokio::sync::RwLock` so reconnection can swap in a fresh client.
    pub(crate) daemon_client: Option<Arc<tokio::sync::RwLock<crate::daemon::DaemonSessionClient>>>,
    /// Daemon-proxy degradation state. Replaces the former bare AtomicBool:
    /// a degraded client must perform BOUNDED rediscovery (one reconnect per
    /// cooldown) instead of probing a dead endpoint forever, and health must
    /// be able to render the failure class, the failed endpoint, and the next
    /// retry eligibility.
    pub(crate) daemon_degraded: Arc<Mutex<DaemonDegradation>>,
    /// Shared single-flight recovery task for this daemon connection.
    pub(crate) daemon_recovery: Arc<DaemonRecoveryCoordinator>,
    /// Descriptor republish context: the process control-state dir this
    /// adapter's session descriptor lives in. Set by the bootstrap (main.rs)
    /// so a successful reconnect can republish the descriptor with the NEW
    /// session id and endpoint.
    pub(crate) descriptor_state_dir: Arc<RwLock<Option<ControlStateDir>>>,
    /// The workspace root the MCP client DECLARED via `roots/list`, when one
    /// was declared. Health compares it against the root actually serving
    /// unqualified reads and renders a loud `project_mismatch` warning when
    /// they disagree (the wrong-repo incident class).
    pub(crate) caller_declared_root: Arc<RwLock<Option<PathBuf>>>,
    /// Session context tracking: records what the LLM has fetched this session.
    pub(crate) session_context: Arc<session::SessionContext>,
    /// Per-session CCR blob store for reversible bulk compression (011).
    pub(crate) ccr_store: Arc<Mutex<ccr::CcrStore>>,
    /// In-memory STEL L4 ledger for compact `symforge` invocations (no persistence yet).
    pub(crate) stel_ledger: Arc<Mutex<crate::stel::ledger::SessionLedger>>,
    /// Feature 032 (US1): the session-scoped repeat-call tracker. Every clone
    /// of this server (the HTTP factory clones per request, the daemon per
    /// project) shares the ONE map behind this `Arc`; the `call_tool` seam
    /// locks it synchronously after the awaited dispatch and never holds it
    /// across an `.await`.
    pub(crate) repeat_tracker: Arc<Mutex<repeat::RepeatTracker>>,
    /// Feature 032 (US1, F3): the transport this server was WIRED for,
    /// declared at construction and never inferred from a request. Defaults to
    /// [`repeat::TransportLane::Shared`] (inert) so a transport that reaches
    /// `call_tool` without declaring itself single-client gets no repeat
    /// notice, rather than silently becoming one shared accumulating bucket
    /// for every client behind it. Only [`Self::with_stdio_transport_lane`]
    /// moves it, and only the two stdio entry points call that.
    pub(crate) transport_lane: repeat::TransportLane,
    /// Tracks edit-tool calls that omitted `working_directory` while the
    /// transitional worktree observability knob was on. Surfaced by the
    /// `health` tool as a rolling "last hour" signal.
    pub(crate) worktree_misuse: Arc<crate::worktree::WorktreeMisuseCounter>,
    /// Bounded analytics queue. Disabled by default until an explicit local
    /// analytics configuration installs an enabled recorder.
    pub(crate) analytics_recorder: Arc<RwLock<crate::analytics::AnalyticsRecorder>>,
    /// Durable STEL L4 economics ledger. `Some` when `serve::run` (US3) or the
    /// stdio/daemon-proxy bootstrap (US1 T020/T021) wires the opened store in;
    /// `None` otherwise. The same `Arc` is shared with `ServerRuntime` so there
    /// is exactly one durable ledger path (no economics double-count). When
    /// `Some` it may be [`crate::stel::ledger_store::StelLedgerStore::Disabled`]
    /// if the DB could not open — write-through then degrades to a logged no-op
    /// (FR-011).
    ///
    /// Server-gated: embed durability is DEFERRED — `protocol` is crate-root
    /// server-gated (`src/lib.rs`), so an `any(server, embed)` cfg here would be
    /// dead under embed. Reaching the store from embed needs a structural
    /// protocol-free seam (out of US1 scope; spec FR-001 note).
    #[cfg(feature = "server")]
    pub(crate) stel_ledger_store: Option<Arc<crate::stel::ledger_store::StelLedgerStore>>,
    /// In-flight durable-ledger write tracker (P2-3): lets `serve::run` drain
    /// pending `spawn_blocking` economics writes on shutdown so events accepted
    /// just before SIGINT/SIGTERM are not lost.
    #[cfg(feature = "server")]
    pub(crate) ledger_writes: Arc<LedgerWriteTracker>,
    /// #875: the operator-fixed repositories of a `symforge serve`. `Some` only
    /// on the one server `/mcp` dispatches through, which routes each call to a
    /// registry entry; the entries themselves carry `None`.
    pub(crate) serve_projects: Option<Arc<serve_projects::ServeProjects>>,
    confirmations: Arc<elicitation::Confirmations>,
}

fn default_analytics_db_path(project_state_dir: Option<&ProjectStateDir>) -> PathBuf {
    project_state_dir
        .map(|state_dir| {
            crate::paths::project_state_path(state_dir, crate::paths::ANALYTICS_DB_NAME)
        })
        // Disabled analytics performs no I/O. With no durable project-state
        // owner, retain an empty diagnostic path instead of inventing a
        // CWD-relative fallback.
        .unwrap_or_default()
}

fn disabled_analytics_recorder(
    project_state_dir: Option<&ProjectStateDir>,
) -> crate::analytics::AnalyticsRecorder {
    crate::analytics::AnalyticsRecorder::disabled(default_analytics_db_path(project_state_dir))
}

/// Lenient bool used only to classify a proxy request as a preview/read vs a
/// committed write. Unknown/malformed values conservatively keep the caller's
/// default; the tool's own strict argument decoder makes the real decision.
fn proxy_arg_bool(value: &serde_json::Value, key: &str, default: bool) -> bool {
    match value.get(key) {
        None | Some(serde_json::Value::Null) => default,
        Some(serde_json::Value::Bool(flag)) => *flag,
        Some(serde_json::Value::String(text)) => match text.as_str() {
            "true" | "1" => true,
            "false" | "0" | "" => false,
            _ => default,
        },
        _ => default,
    }
}

/// Every tool routed through `proxy_tool_call` that can write source or
/// persistent index/workflow state. Kept next to the proxy seam so a new write
/// tool cannot silently inherit the read path's blind reconnect-and-retry.
fn proxy_call_is_write(tool_name: &str, value: &serde_json::Value) -> bool {
    match tool_name {
        "replace_symbol_body"
        | "insert_symbol"
        | "delete_symbol"
        | "edit_within_symbol"
        | "batch_edit"
        | "batch_rename"
        | "batch_insert" => !proxy_arg_bool(value, "dry_run", false),
        "symforge_edit" => proxy_arg_bool(value, "apply", false),
        "index_folder" | "checkpoint_now" | "analyze_file_impact" | "code_execute" => true,
        "curate_knowledge" => proxy_arg_bool(value, "apply", false),
        "secret_remediate" => !proxy_arg_bool(value, "preview", true),
        _ => false,
    }
}

/// Whether a tool can edit, whatever its preview flags say. `index_folder` names
/// its own path, so it needs no active project.
fn proxy_tool_may_edit(tool_name: &str) -> bool {
    tool_name != "index_folder"
        && proxy_call_is_write(
            tool_name,
            &serde_json::json!({ "apply": true, "preview": false }),
        )
}

/// Whether the daemon's existing idempotency-key replay guard covers this
/// write as sent. Keyless writes have no replay guard and must not be resent
/// after an ambiguous transport failure.
fn proxy_call_has_replay_key(tool_name: &str, value: &serde_json::Value) -> bool {
    let has_key = value
        .get("idempotency_key")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|key| !key.is_empty());
    has_key
        && matches!(
            tool_name,
            "replace_symbol_body"
                | "insert_symbol"
                | "delete_symbol"
                | "edit_within_symbol"
                | "batch_edit"
                | "batch_rename"
                | "batch_insert"
                | "symforge_edit"
                | "index_folder"
                | "curate_knowledge"
                | "secret_remediate"
        )
}

/// True only when the transport failure proves the request never left this
/// process: the connection attempt itself failed before any request bytes
/// could be sent. An HTTP status is never proof of pre-dispatch: a relay or
/// gateway can return 4xx/409 after forwarding, and the daemon can return a
/// post-dispatch error status after the write started (including an
/// `index_folder` handler failure after opening/checkpointing a project).
/// Resets, EOF, timeouts, and every HTTP status remain ambiguous and must
/// never license a blind resend.
/// The one exception is [`crate::daemon::DaemonStopping`], the daemon's own
/// statement that it refused the call before running it.
pub(crate) fn daemon_error_definitely_not_sent(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<crate::daemon::DaemonStopping>()
            || cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_connect)
    })
}

/// `status` and `health` report the daemon session's own active project while the
/// one this client expects could not be restored: pinned to that they would fail.
fn unpin_unrestored_report(
    client: &crate::daemon::DaemonSessionClient,
    tool_name: &str,
    value: &mut serde_json::Value,
    expected_project_id: &mut Option<String>,
) {
    if matches!(tool_name, "status" | "health" | "health_compact")
        && client.active_unrestored()
        && let Some(object) = value.as_object_mut()
        && object
            .remove(crate::daemon::PRIVATE_PROJECT_ROUTE_PIN)
            .is_some()
    {
        *expected_project_id = None;
    }
}

fn write_outcome_unknown_error(tool_name: &str, retried: bool) -> String {
    let resolution = if retried {
        "The replay retry also failed; the write may still have run once."
    } else {
        "The write was not retried automatically."
    };
    format!(
        "Error: daemon_transport: {tool_name} may have reached the daemon before the connection was lost; outcome unknown (the operation may have run). {resolution} Check repository state before trying again."
    )
}

fn write_not_sent_error(tool_name: &str) -> String {
    format!(
        "Error: daemon_transport: {tool_name} was not sent to the daemon and the connection could not be restored; the proxy refused local fallback. It is safe to retry after the daemon reconnects."
    )
}

/// Retryable read result for a recovery wait that exceeded its budget.
pub(crate) fn daemon_recovery_timeout_read_error(
    project_name: &str,
    project_id: &str,
    operation: &str,
    waited: Duration,
) -> String {
    format!(
        "Error: daemon_recovery_timeout: project '{project_name}' ({project_id}) {operation} did not run: daemon recovery did not finish within {} ms. Retryable: retry after recovery completes; no HOME fallback was used.",
        waited.as_millis()
    )
}

/// Retryable read result for a recovery attempt that failed outright.
pub(crate) fn daemon_recovery_failed_read_error(
    project_name: &str,
    project_id: &str,
    operation: &str,
    detail: &str,
) -> String {
    format!(
        "Error: daemon_recovery_failed: project '{project_name}' ({project_id}) {operation} did not run: daemon recovery failed ({detail}). Retryable: retry after recovery completes; no HOME fallback was used."
    )
}

/// Older daemons replayed a failed keyed `index_folder` record as HTTP 200
/// plain text (`Index failed: ...`). Never accept that body as a successful
/// retry result: convert it to an explicit unknown-outcome error.
fn replay_failure_result(tool_name: &str, result: &str) -> Option<String> {
    let trimmed = result.trim_start();
    if !trimmed.starts_with("Index failed:") {
        return None;
    }
    let detail = trimmed.lines().next().unwrap_or(trimmed);
    Some(format!(
        "Error: daemon_transport: {tool_name} may have run before the connection was lost; outcome unknown (the operation may have run). The daemon replay returned a failed result ({detail}). Check repository state before trying again."
    ))
}

impl SymForgeServer {
    pub(crate) fn tool_router() -> ToolRouter<Self> {
        Self::core_tool_router()
            + Self::edit_tool_router()
            + Self::secret_remediate_tool_router()
            + Self::code_mode_tool_router()
    }

    /// Create a new server with the given shared index, project name, and watcher state.
    ///
    /// `token_stats` is optional — when `Some`, the health tool will include a token savings
    /// section showing per-hook-type fire counts and estimated tokens saved this session.
    pub fn new(
        index: SharedIndex,
        project_name: String,
        watcher_info: Arc<Mutex<WatcherInfo>>,
        repo_root: Option<PathBuf>,
        token_stats: Option<Arc<TokenStats>>,
    ) -> Self {
        let (repo_root, state_placement) = match repo_root.as_deref() {
            Some(root) => match crate::discovery::resolve_root_candidate(
                root,
                crate::domain::RootCandidateSource::LaunchCwd,
                crate::domain::RootRequestMode::Automatic,
            ) {
                crate::domain::RootResolution::Bound(binding) => {
                    let placement = crate::discovery::resolve_state_placement(&binding);
                    (Some(binding.canonical_root), Some(placement))
                }
                crate::domain::RootResolution::Unbound { .. } => (None, None),
            },
            None => (None, None),
        };
        Self::new_with_state_placement(
            index,
            project_name,
            watcher_info,
            repo_root,
            state_placement,
            token_stats,
        )
    }

    /// Create a server with an already-resolved project state placement.
    ///
    /// Production bind paths use this constructor so root authorization and
    /// state placement run once and every persistence consumer receives the
    /// same typed result. [`Self::new`] remains the compatibility constructor
    /// for callers that only have an automatically authorized normal root.
    pub fn new_with_state_placement(
        index: SharedIndex,
        project_name: String,
        watcher_info: Arc<Mutex<WatcherInfo>>,
        repo_root: Option<PathBuf>,
        state_placement: Option<StatePlacement>,
        token_stats: Option<Arc<TokenStats>>,
    ) -> Self {
        crate::worktree::register_if_feature_enabled();
        let analytics_recorder = disabled_analytics_recorder(
            state_placement.as_ref().and_then(StatePlacement::directory),
        );
        let persistence_health = if matches!(
            state_placement.as_ref(),
            Some(StatePlacement::ProjectLocal { .. } | StatePlacement::UserLocal { .. })
        ) {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::PersistentStateUnavailable,
            }
        };
        // This constructor is 99.1% of `serve: runtime built` on a cold index
        // (2.91s of 2.94s) but is ~free when the index came from a snapshot
        // restore. Only ONE thing in here takes the index, so name it: the
        // routers below are static and would cost the same on both paths.
        let curation_coordinator =
            Arc::new(knowledge_curation::KnowledgeCurationCoordinator::default());
        let phase = std::time::Instant::now();
        if let Some(root) = repo_root.as_deref()
            && let Err(error) = curation_coordinator.recover_on_project_load(
                &index,
                root,
                state_placement.as_ref(),
                persistence_health,
            )
        {
            tracing::warn!("knowledge curation startup recovery remained fail-closed: {error}");
        }
        tracing::info!(
            "serve: protocol/curation recover_on_project_load in {:?}",
            phase.elapsed()
        );

        let phase = std::time::Instant::now();
        let tool_router = Self::tool_router();
        let prompt_router = Self::prompt_router();
        tracing::info!("serve: protocol/routers in {:?}", phase.elapsed());
        Self {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                index,
            ),
            tool_router,
            prompt_router,
            project_name,
            watcher_info,
            watcher_handle: Arc::new(Mutex::new(None)),
            repo_root: Arc::new(RwLock::new(repo_root)),
            code_mode_activation_lane: Arc::new(tokio::sync::Mutex::new(())),
            shared_read_checkout_cache: Arc::new(
                crate::codemode::backend::SharedCheckoutCache::new(),
            ),
            state_placement: Arc::new(RwLock::new(state_placement)),
            control_state_dir: crate::paths::process_control_state_placement()
                .directory()
                .cloned(),
            persistence_health: Arc::new(RwLock::new(persistence_health)),
            curation_coordinator,
            token_stats,
            daemon_client: None,
            daemon_degraded: Arc::new(Mutex::new(DaemonDegradation::default())),
            daemon_recovery: Arc::new(DaemonRecoveryCoordinator::default()),
            descriptor_state_dir: Arc::new(RwLock::new(None)),
            caller_declared_root: Arc::new(RwLock::new(None)),
            session_context: Arc::new(session::SessionContext::new()),
            ccr_store: Arc::new(Mutex::new(ccr::CcrStore::new())),
            stel_ledger: Arc::new(Mutex::new(crate::stel::ledger::SessionLedger::new())),
            repeat_tracker: Arc::new(Mutex::new(repeat::RepeatTracker::default())),
            transport_lane: repeat::TransportLane::default(),
            worktree_misuse: Arc::new(crate::worktree::WorktreeMisuseCounter::new()),
            analytics_recorder: Arc::new(RwLock::new(analytics_recorder)),
            #[cfg(feature = "server")]
            stel_ledger_store: None,
            #[cfg(feature = "server")]
            ledger_writes: Arc::new(LedgerWriteTracker::default()),
            serve_projects: None,
            confirmations: Arc::new(elicitation::Confirmations::default()),
        }
    }

    pub fn new_daemon_proxy(daemon_client: crate::daemon::DaemonSessionClient) -> Self {
        let repo_root = daemon_client.project_root().map(|p| p.to_path_buf());
        let state_placement = repo_root.as_deref().and_then(|root| {
            match crate::discovery::resolve_root_candidate(
                root,
                crate::domain::RootCandidateSource::LaunchCwd,
                crate::domain::RootRequestMode::Automatic,
            ) {
                crate::domain::RootResolution::Bound(binding) => {
                    Some(crate::discovery::resolve_state_placement(&binding))
                }
                crate::domain::RootResolution::Unbound { .. } => None,
            }
        });
        Self::new_daemon_proxy_with_state_placement(daemon_client, state_placement)
    }

    /// Create a daemon proxy with a placement already resolved by the adapter.
    ///
    /// This keeps every adapter-side persistence consumer on the same typed
    /// owner instead of resolving state independently from the source root.
    pub fn new_daemon_proxy_with_state_placement(
        daemon_client: crate::daemon::DaemonSessionClient,
        state_placement: Option<StatePlacement>,
    ) -> Self {
        use crate::watcher::WatcherInfo;

        crate::worktree::register_if_feature_enabled();
        let project_name = daemon_client.project_name().to_string();
        let repo_root = daemon_client.project_root().map(|p| p.to_path_buf());
        let analytics_recorder = disabled_analytics_recorder(
            state_placement.as_ref().and_then(StatePlacement::directory),
        );
        let persistence_health = if matches!(
            state_placement.as_ref(),
            Some(StatePlacement::ProjectLocal { .. } | StatePlacement::UserLocal { .. })
        ) {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::PersistentStateUnavailable,
            }
        };
        Self {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                crate::live_index::LiveIndex::empty(),
            ),
            tool_router: Self::tool_router(),
            prompt_router: Self::prompt_router(),
            project_name,
            watcher_info: Arc::new(Mutex::new(WatcherInfo::default())),
            watcher_handle: Arc::new(Mutex::new(None)),
            repo_root: Arc::new(RwLock::new(repo_root)),
            code_mode_activation_lane: Arc::new(tokio::sync::Mutex::new(())),
            shared_read_checkout_cache: Arc::new(
                crate::codemode::backend::SharedCheckoutCache::new(),
            ),
            state_placement: Arc::new(RwLock::new(state_placement)),
            control_state_dir: Some(daemon_client.control_state_dir().clone()),
            persistence_health: Arc::new(RwLock::new(persistence_health)),
            curation_coordinator: Arc::new(
                knowledge_curation::KnowledgeCurationCoordinator::default(),
            ),
            token_stats: None,
            daemon_client: Some(Arc::new(tokio::sync::RwLock::new(daemon_client))),
            daemon_degraded: Arc::new(Mutex::new(DaemonDegradation::default())),
            daemon_recovery: Arc::new(DaemonRecoveryCoordinator::default()),
            descriptor_state_dir: Arc::new(RwLock::new(None)),
            caller_declared_root: Arc::new(RwLock::new(None)),
            session_context: Arc::new(session::SessionContext::new()),
            ccr_store: Arc::new(Mutex::new(ccr::CcrStore::new())),
            stel_ledger: Arc::new(Mutex::new(crate::stel::ledger::SessionLedger::new())),
            repeat_tracker: Arc::new(Mutex::new(repeat::RepeatTracker::default())),
            transport_lane: repeat::TransportLane::default(),
            worktree_misuse: Arc::new(crate::worktree::WorktreeMisuseCounter::new()),
            analytics_recorder: Arc::new(RwLock::new(analytics_recorder)),
            #[cfg(feature = "server")]
            stel_ledger_store: None,
            #[cfg(feature = "server")]
            ledger_writes: Arc::new(LedgerWriteTracker::default()),
            serve_projects: None,
            confirmations: Arc::new(elicitation::Confirmations::default()),
        }
    }

    /// Attach a durable STEL economics ledger store to this server (US3/T028).
    ///
    /// Builder-style; consumed by `server::serve::build_serve_runtime` so the
    /// same `Arc<StelLedgerStore>` is shared with `ServerRuntime`. This is the
    /// single durable ledger path — the in-memory `SessionLedger` write and the
    /// durable write-through both happen in `finalize_symforge_with_ledger`, so
    /// no economics row is counted twice.
    #[cfg(feature = "server")]
    pub fn with_stel_ledger_store(
        mut self,
        store: Arc<crate::stel::ledger_store::StelLedgerStore>,
    ) -> Self {
        self.stel_ledger_store = Some(store);
        self
    }

    /// Feature 032 (F3): declare this server's transport as single-client
    /// stdio, the ONE condition under which the repeat tracker may attribute
    /// a run to a session.
    ///
    /// Called only by the two stdio entry points (`src/cli/entry.rs`: the
    /// local server and the daemon-proxy adapter), where one process serves
    /// exactly one client, so the server instance IS the session. Every other
    /// wiring leaves the lane [`repeat::TransportLane::Shared`] and never
    /// accumulates — a lane that cannot be attributed produces no notice
    /// instead of a count shared across clients (spec FR-002 / Scenario 5).
    pub fn with_stdio_transport_lane(mut self) -> Self {
        self.transport_lane = repeat::TransportLane::Stdio;
        self
    }

    /// Write one finalized ledger event through to the durable store (US3/T028).
    ///
    /// Called from `finalize_symforge_with_ledger` AFTER the in-memory
    /// `SessionLedger` push. The durable write degrades to a logged no-op on a
    /// store error and never fails the request (FR-011): `StelLedgerStore::record`
    /// no-ops when `Disabled` and logs-and-continues on an insert error. On
    /// stdio/embed builds (`server` feature off) this is a compile-time no-op.
    ///
    /// P2-C (resolved — non-blocking durable write): `StelLedgerStore::record`
    /// takes a `std::sync::Mutex<Connection>` and runs a sync INSERT under an
    /// up-to-5000ms busy-timeout. Running that inline on the tokio worker serving
    /// `/mcp` could stall concurrent HTTP clients. So when a tokio runtime is
    /// present we offload the blocking write onto `spawn_blocking` (the store is
    /// behind `Arc`, the event is cloned), and the request task returns without
    /// waiting on the DB lock. The in-memory `SessionLedger` push stays
    /// synchronous/immediate in `finalize_symforge_with_ledger`; only this
    /// durable write moves off the hot path. When no runtime is present (sync
    /// tests / embed call sites) we record synchronously so events are never
    /// lost. Either way `record` degrades silently on store error.
    #[cfg(feature = "server")]
    fn persist_ledger_event_durably(&self, event: &crate::stel::types::StelLedgerEvent) {
        let Some(store) = self.stel_ledger_store.as_ref() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                // Offload the blocking SQLite write off the request task so the
                // DB lock / busy-timeout never stalls the tokio worker serving
                // MCP. Fire-and-forget: the durable write is best-effort and
                // degrades silently inside `record` on any store error.
                let store = Arc::clone(store);
                let event = event.clone();
                // P2-3: register the write so serve::run can drain in-flight
                // durable writes on shutdown instead of dropping them.
                let guard = self.ledger_writes.begin();
                handle.spawn_blocking(move || {
                    let _guard = guard; // decrements the in-flight count on completion
                    store.record(&event);
                    // T031: after the new sample lands, run the tuning pass and
                    // persist an accepted candidate — off the hot path, in the
                    // same blocking task, so the auto-tune never stalls the MCP
                    // worker. Degrades silently on any store error.
                    Self::maybe_persist_tuning(&store);
                });
            }
            Err(_) => {
                // No tokio runtime (sync test / embed context): record inline so
                // events are never dropped. There is no async worker to protect
                // here, so blocking is acceptable.
                crate::stel::runtime::record_durably_inline(store, event);
            }
        }
    }

    /// The in-flight durable-ledger write tracker (P2-3), exposed so
    /// `serve::run` can drain pending economics writes on shutdown.
    #[cfg(feature = "server")]
    pub(crate) fn ledger_write_tracker(&self) -> &Arc<LedgerWriteTracker> {
        &self.ledger_writes
    }

    /// Run a tuning pass over the durable samples and persist an accepted
    /// candidate (feature 013, T031 / FR-008 audited gated action).
    ///
    /// Reads the current-estimator samples, derives + held-out-validates a
    /// candidate `response_correction_factor` against the correction currently in
    /// force (identity `1.0`, or the active tuning's factor — the D13 hysteresis
    /// anchor), and on an accepted `Tuned` verdict writes it via
    /// `store_active_tuning` with the audit fields (factor, sample_size,
    /// error_before/after, tuned_at). Idempotent: when the accepted candidate's
    /// factor equals the already-stored one, it is NOT re-written (no SQLite
    /// churn, no oscillation). Non-blocking off the hot path (called inside the durable
    /// write's `spawn_blocking`); a `Disabled`/absent store degrades to a no-op
    /// and never serves a bad tuning. NO frecency bump (Principle V).
    #[cfg(feature = "server")]
    fn maybe_persist_tuning(store: &crate::stel::ledger_store::StelLedgerStore) {
        crate::stel::runtime::maybe_persist_tuning(store)
    }

    /// The validated tuned-constant set currently IN FORCE for the current
    /// estimator version (feature 013, T032 / FR-006), or `None`.
    ///
    /// Loads the active tuning from the durable store and applies the R3 in-force
    /// rule via [`active_tuning_in_force`]: a tuning whose `estimator_version`
    /// does not match the current estimator is NOT returned, so a stale-version
    /// set never silently applies. A `Disabled`/absent store yields `None` and
    /// the economics fall back to the static floors — never serves a bad tuning
    /// (FR-003). Read-only; no frecency bump (Principle V).
    ///
    /// [`active_tuning_in_force`]: crate::stel::controller::active_tuning_in_force
    #[cfg(feature = "server")]
    pub(crate) fn active_tuning_for_economics(
        &self,
    ) -> Option<crate::stel::ledger_store::TunedEstimateConstants> {
        crate::stel::runtime::active_tuning_for_economics(self.stel_ledger_store.as_deref())
    }

    /// Compute the honest [`CalibrationVerdict`] from the DURABLE calibration
    /// state for the `status` surface (feature 013, T033 / FR-009).
    ///
    /// `Tuned` is returned ONLY when an active tuning is in force AND it carries a
    /// before/after held-out error artifact (`error_before > error_after`),
    /// reading the artifact straight off the persisted set so the surface never
    /// claims `tuned` without it. Otherwise the verdict reflects the durable
    /// sample count (`Deferred` / `Accumulating(n/min)`). When no durable store is
    /// wired, returns `None` so the caller keeps the in-memory view. When a wired
    /// store cannot answer the sample query, pins the verdict to `Deferred` so a
    /// stale in-memory session cannot claim `Tuned` while no validated tuning is
    /// readable. Read-only; no frecency bump.
    ///
    /// [`CalibrationVerdict`]: crate::stel::calibration::CalibrationVerdict
    #[cfg(feature = "server")]
    pub(crate) fn durable_calibration_verdict(
        &self,
    ) -> Option<crate::stel::calibration::CalibrationVerdict> {
        crate::stel::runtime::durable_calibration_verdict(self.stel_ledger_store.as_deref())
    }

    /// Clear accumulated calibration for the current estimator (feature 013,
    /// T037 / FR-011 operator reset). Returns the number of sample rows cleared,
    /// or `None` when no durable store is wired. Never rebuilds the index.
    #[cfg(feature = "server")]
    pub(crate) fn reset_calibration(&self) -> Option<usize> {
        crate::stel::runtime::reset_calibration(self.stel_ledger_store.as_deref())
    }

    #[cfg(not(feature = "server"))]
    #[inline]
    fn persist_ledger_event_durably(&self, _event: &crate::stel::types::StelLedgerEvent) {}

    /// Durable-ledger subsystem state for the `status` tool (US3/T029
    /// restart-survival; N-3 / TR-17 / FR-008).
    ///
    /// Maps the wired durable store's [`subsystem_state`] onto the
    /// feature-independent surface enum. Reports `Unavailable` when no store is
    /// attached, `Disabled { reason }` for a wired-but-failing store (open failed
    /// at startup or live query failed — N-3, never swallowed), and `Durable`
    /// otherwise. On embed builds (`server` feature off) this is a compile-time
    /// `Unavailable`.
    ///
    /// Reachability note (honest scope of N-3/FR-008): a durable store is wired by
    /// `server::serve::run` (the `/mcp` surface) AND by the stdio + daemon-proxy
    /// bootstrap (US1 T020/T021). On the daemon-proxy `status` path the proxy
    /// itself holds the store, so `status_stel_tool` overlays THIS value (among
    /// all proxy-owned lines) onto the proxied worker body
    /// (`overlay_proxy_status_lines`) — the operator sees the proxy's real
    /// `Durable`/`Disabled` state, not the storeless worker's `unavailable`
    /// (D2-ROOT). It stays `Unavailable` only when no store is attached anywhere.
    ///
    /// [`subsystem_state`]: crate::stel::ledger_store::StelLedgerStore::subsystem_state
    #[cfg(feature = "server")]
    fn durable_ledger_summary_for_status(&self) -> crate::stel::status::DurableLedgerState {
        crate::stel::runtime::durable_ledger_state(self.stel_ledger_store.as_deref())
    }

    #[cfg(not(feature = "server"))]
    #[inline]
    fn durable_ledger_summary_for_status(&self) -> crate::stel::status::DurableLedgerState {
        crate::stel::status::DurableLedgerState::Unavailable
    }

    /// Accessor for tests: the project runtime handle owning the index.
    pub fn index(&self) -> &crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle {
        &self.index
    }

    /// Accessor for STEL ledger integration tests.
    #[doc(hidden)]
    pub fn stel_ledger(&self) -> &Arc<Mutex<crate::stel::ledger::SessionLedger>> {
        &self.stel_ledger
    }

    /// Test-only: drop a stored CCR blob so the next matching read must re-serve.
    #[doc(hidden)]
    pub fn drop_ccr_blob_for_tests(&self, handle: &str) -> bool {
        self.ccr_store.lock().remove_blob(handle)
    }

    /// Return the MCP tool definitions advertised by this server.
    ///
    /// This is a read-only view over the generated router metadata so integration
    /// tests and diagnostics can validate client compatibility without spinning up
    /// a full stdio transport.
    pub fn tool_definitions() -> Vec<Tool> {
        Self::tool_router().list_all()
    }

    pub(crate) fn capture_repo_root(&self) -> Option<PathBuf> {
        self.repo_root.read().clone()
    }

    pub(crate) fn capture_state_placement(&self) -> Option<StatePlacement> {
        self.state_placement.read().clone()
    }

    pub(crate) fn capture_control_state_dir(&self) -> Option<ControlStateDir> {
        self.control_state_dir.clone()
    }

    #[cfg(test)]
    pub(crate) fn with_control_state_dir_for_test(
        mut self,
        control_state_dir: ControlStateDir,
    ) -> Self {
        self.control_state_dir = Some(control_state_dir);
        self
    }

    pub(crate) fn capture_project_state_dir(&self) -> Option<ProjectStateDir> {
        self.state_placement
            .read()
            .as_ref()
            .and_then(StatePlacement::directory)
            .cloned()
    }

    /// Record a frecency bump for the given paths against the bound workspace.
    ///
    /// No-op when no repo root is bound (the feature has nothing to anchor
    /// the per-workspace store to). Forwards to
    /// [`crate::live_index::frecency::bump`], which itself resolves session,
    /// persistent, or disabled collection policy.
    pub(crate) fn bump_frecency(&self, paths: &[PathBuf]) {
        if let Some(root) = self.capture_repo_root() {
            let project_state = self.capture_project_state_dir();
            crate::live_index::frecency::bump(&root, project_state.as_ref(), paths);
        }
    }

    pub(crate) fn effective_repo_root_for_git_tools(&self) -> Option<PathBuf> {
        self.capture_repo_root()
            .or_else(crate::discovery::find_project_root)
    }

    pub(crate) fn set_repo_root(&self, repo_root: Option<PathBuf>) {
        let changed = {
            let mut bound = self.repo_root.write();
            let changed = *bound != repo_root;
            *bound = repo_root.clone();
            changed
        };
        if changed {
            self.shared_read_checkout_cache.clear();
        }
        if self.analytics_recorder.read().status().disabled {
            let state_dir = self.capture_project_state_dir();
            *self.analytics_recorder.write() = disabled_analytics_recorder(state_dir.as_ref());
        }
    }

    pub(crate) fn set_bound_project_state(
        &self,
        repo_root: Option<PathBuf>,
        state_placement: Option<StatePlacement>,
    ) {
        *self.persistence_health.write() = if matches!(
            state_placement.as_ref(),
            Some(StatePlacement::ProjectLocal { .. } | StatePlacement::UserLocal { .. })
        ) {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::PersistentStateUnavailable,
            }
        };
        *self.state_placement.write() = state_placement;
        self.set_repo_root(repo_root);
    }

    /// Bump the worktree-awareness misuse counter when an edit handler
    /// was called without `working_directory` while worktree routing is active.
    /// No-op when the caller supplied the parameter or policy disables routing.
    /// The counter surfaces in `health` output as a rolling "last hour" signal
    /// for callers that should already be passing worktree routing context.
    pub(crate) fn note_worktree_misuse_if_active(&self, working_directory: Option<&str>) {
        if working_directory.is_none()
            && crate::worktree::routing_policy_from_env()
                == crate::capability::WorktreeRoutingPolicy::ExplicitCallTime
        {
            self.worktree_misuse.record_missing_working_directory();
        }
    }

    /// Record token savings from an MCP tool response so the health counter accumulates.
    pub(crate) fn record_read_savings(&self, saved_tokens: u64) {
        if let Some(ref stats) = self.token_stats {
            stats
                .read_saved_tokens
                .fetch_add(saved_tokens, std::sync::atomic::Ordering::Relaxed);
            stats
                .read_fires
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Record token savings from a named MCP tool, tracking per-tool breakdown.
    pub(crate) fn record_tool_savings_named(
        &self,
        tool_name: &str,
        estimated_raw_tokens: u64,
        output_tokens: u64,
    ) {
        if let Some(ref stats) = self.token_stats {
            let saved = estimated_raw_tokens.saturating_sub(output_tokens);
            stats
                .read_saved_tokens
                .fetch_add(saved, std::sync::atomic::Ordering::Relaxed);
            stats
                .read_fires
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            stats.record_tool_tokens(tool_name, output_tokens, saved);
        }
    }

    /// The current publication identity for CCR handle minting: the source
    /// digest plus content generation of the bound index's published
    /// generation. `None` for an unbound session (nothing to encode).
    pub(crate) fn ccr_publication_identity(&self) -> Option<ccr::CcrPublicationIdentity> {
        let published = self.index.data_plane().published_generation();
        let source = published.source.as_deref()?;
        let bytes = serde_json::to_vec(source).ok()?;
        Some(ccr::CcrPublicationIdentity {
            source_digest: crate::hash::digest_hex(&bytes),
            content_generation: published.content_generation,
        })
    }

    /// Apply token budget with CCR offload for eligible discovery tools (011).
    pub(crate) fn apply_ccr_budget(
        &self,
        tool_name: &str,
        result: String,
        max_tokens: Option<u64>,
    ) -> String {
        let budget = ccr::resolve_tool_max_tokens(tool_name, max_tokens);
        if ccr::profile_for_tool(tool_name).is_some_and(|p| p.ccr_eligible) {
            let publication = self.ccr_publication_identity();
            let mut store = self.ccr_store.lock();
            return ccr::enforce_token_budget_with_ccr(
                &mut store,
                tool_name,
                result,
                budget,
                publication,
            );
        }
        format::enforce_token_budget(result, budget)
    }

    /// Apply the normal CCR policy and report whether its exact byte threshold
    /// caused truncation. This is used by callers whose leading metadata makes
    /// a completeness claim that must be downgraded after a post-assembly cut.
    pub(crate) fn apply_ccr_budget_with_truncation_status(
        &self,
        tool_name: &str,
        result: String,
        max_tokens: Option<u64>,
    ) -> (String, bool) {
        let budget = ccr::resolve_tool_max_tokens(tool_name, max_tokens);
        let truncated = budget
            .is_some_and(|tokens| tokens > 0 && result.len() > (tokens as usize).saturating_mul(4));
        (
            self.apply_ccr_budget(tool_name, result, max_tokens),
            truncated,
        )
    }

    /// Apply a token budget using a caller-provided, block-safe summary before
    /// CCR stores the complete output. This is used by structured multi-line
    /// results whose generic line cut could otherwise expose half a record.
    pub(crate) fn apply_ccr_budget_with_summary(
        &self,
        tool_name: &str,
        result: String,
        summary: String,
        max_tokens: Option<u64>,
    ) -> String {
        let budget = ccr::resolve_tool_max_tokens(tool_name, max_tokens);
        let Some(tokens) = budget.filter(|tokens| *tokens > 0) else {
            return result;
        };
        if ccr::profile_for_tool(tool_name).is_some_and(|profile| profile.ccr_eligible) {
            let summary = format::enforce_token_budget(summary, Some(tokens));
            let publication = self.ccr_publication_identity();
            let mut store = self.ccr_store.lock();
            return ccr::apply_ccr_overflow(
                &mut store,
                tool_name,
                summary,
                result,
                tokens,
                publication,
            );
        }
        format::enforce_token_budget(result, Some(tokens))
    }

    pub(crate) fn format_read_cache_hit(
        &self,
        meta: &crate::protocol::session::SessionCacheHitMeta,
        reason: &str,
    ) -> Option<String> {
        self.ccr_store.lock().get(&meta.retrieve_handle)?;
        self.session_context.record_cache_hit();
        Some(format::format_session_cache_hit_body(meta, reason))
    }

    pub(crate) fn compression_economics(&self) -> crate::protocol::ccr::CcrEconomics {
        self.ccr_store.lock().economics()
    }

    pub fn session_compression_heuristic(
        &self,
    ) -> crate::protocol::ccr::SessionCompressionHeuristic {
        let cache_hits = self.session_context.snapshot().cache_hit_count;
        crate::protocol::ccr::SessionCompressionHeuristic::from_parts(
            cache_hits,
            self.compression_economics(),
        )
    }

    pub(crate) fn record_tool_completion(
        &self,
        tool_name: &'static str,
        response_text: &str,
        duration: Duration,
        outcome_class: OutcomeClass,
    ) {
        self.record_tool_completion_with_success(
            tool_name,
            response_text,
            duration,
            outcome_class,
            !outcome_class.is_error(),
        );
    }

    /// Mutation tools pass their own `success`: the usage record must agree
    /// with the wire, and a not-found write is `isError:true` there while a
    /// not-found read is not.
    pub(crate) fn record_tool_completion_with_success(
        &self,
        tool_name: &'static str,
        response_text: &str,
        duration: Duration,
        outcome_class: OutcomeClass,
        success: bool,
    ) {
        let recorder = self.analytics_recorder.read().clone();
        let response_bytes = response_text.len() as u64;
        let observation = crate::analytics::AnalyticsObservation::new(
            tool_name,
            crate::analytics::AnalyticsSurface::Tool,
            recorder.configured_scope(),
            response_bytes,
            Some(crate::stel::handler::estimate_tokens_from_bytes(
                response_bytes,
            )),
            duration,
            success,
            outcome_class,
        );
        let _ = recorder.enqueue(observation);
    }

    #[cfg(test)]
    pub(crate) fn set_analytics_recorder_for_tests(
        &self,
        recorder: crate::analytics::AnalyticsRecorder,
    ) {
        *self.analytics_recorder.write() = recorder;
    }

    #[cfg(test)]
    pub(crate) fn analytics_queue_status_for_tests(
        &self,
    ) -> crate::analytics::AnalyticsQueueStatus {
        self.analytics_recorder.read().status()
    }

    pub(super) fn restore_local_project_evidence(&self) {
        if let Some(evidence) = self.local_project_evidence() {
            result_status::record_project_evidence(evidence);
        } else {
            result_status::clear_project_evidence();
        }
    }

    /// Bind a daemon receipt to the selector serialized for this exact call.
    /// Set-valued reads cannot be represented by the single-project evidence
    /// schema, and a scalar mismatch must never inherit authority merely
    /// because the transport returned a syntactically valid header.
    fn validate_daemon_project_evidence(
        &self,
        tool_name: &str,
        params: &serde_json::Value,
        expected_project_id: Option<&str>,
    ) {
        if let Some(raw) = params
            .get("projects")
            .filter(|projects| !projects.is_null())
        {
            let evidence = result_status::current_project_evidence_set();
            let selectors = raw.as_array().and_then(|values| {
                values
                    .iter()
                    .map(serde_json::Value::as_str)
                    .collect::<Option<Vec<_>>>()
            });
            let mut ids = std::collections::BTreeSet::new();
            let valid = params.get("project").is_none_or(serde_json::Value::is_null)
                && !evidence.is_empty()
                && evidence.iter().all(|project| {
                    ids.insert(project.project_id.as_str())
                        && result_status::project_evidence_matches_selector(project, None)
                })
                && selectors.is_some_and(|selectors| {
                    selectors == ["*"]
                        || (selectors.iter().all(|selector| {
                            evidence.iter().any(|project| {
                                result_status::project_evidence_matches_selector(
                                    project,
                                    Some(selector),
                                )
                            })
                        }) && evidence.iter().all(|project| {
                            selectors.iter().any(|selector| {
                                result_status::project_evidence_matches_selector(
                                    project,
                                    Some(selector),
                                )
                            })
                        }))
                });
            if !valid {
                result_status::clear_project_evidence();
            }
            return;
        }
        let selector = match params.get("project") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(project)) => {
                Some(project.as_str()).filter(|project| !project.trim().is_empty())
            }
            Some(_) => {
                result_status::clear_project_evidence();
                return;
            }
        };
        let receipt_selector = expected_project_id.or(selector);
        let valid = result_status::current_project_evidence().is_some_and(|evidence| {
            match (
                crate::codemode::read_routes::compatibility_read_op(tool_name),
                params.as_object(),
            ) {
                (Some(op), Some(args)) => crate::codemode::read_routes::read_receipt_matches(
                    op,
                    args,
                    &evidence,
                    receipt_selector,
                    None,
                ),
                _ => result_status::project_evidence_matches_selector(&evidence, receipt_selector),
            }
        });
        if !valid {
            result_status::clear_project_evidence();
        }
    }

    /// Seed the dispatch scope only when the raw request still targets this
    /// adapter's local project. This runs before router deserialization, so a
    /// malformed foreign request or admitted relay cannot inherit HOME merely
    /// because it returned before the handler-level selector guard.
    async fn initial_project_evidence_for_call(
        &self,
        arguments: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Option<result_status::ProjectEvidence> {
        fn object_matches_local(
            object: &serde_json::Map<String, serde_json::Value>,
            local: &result_status::ProjectEvidence,
        ) -> bool {
            if object
                .get("projects")
                .is_some_and(|projects| !projects.is_null())
            {
                return false;
            }
            if let Some(project) = object.get("project")
                && !project.is_null()
            {
                let Some(project) = project.as_str() else {
                    return false;
                };
                if !project.trim().is_empty()
                    && !result_status::project_evidence_matches_selector(local, Some(project))
                {
                    return false;
                }
            }
            if let Some(nested) = object
                .get("_probe_legacy_args")
                .and_then(serde_json::Value::as_object)
                && !object_matches_local(nested, local)
            {
                return false;
            }
            true
        }

        fn explicit_scalar_selector(
            object: &serde_json::Map<String, serde_json::Value>,
        ) -> Option<&str> {
            object
                .get("project")
                .and_then(serde_json::Value::as_str)
                .filter(|project| !project.trim().is_empty())
                .or_else(|| {
                    object
                        .get("_probe_legacy_args")
                        .and_then(serde_json::Value::as_object)
                        .and_then(explicit_scalar_selector)
                })
        }

        let local = self.local_project_evidence()?;
        if arguments.is_some_and(|arguments| !object_matches_local(arguments, &local)) {
            return None;
        }
        if let Some(daemon_lock) = self.daemon_client.as_ref() {
            let client = daemon_lock.read().await;
            let targets_home = match arguments.and_then(explicit_scalar_selector) {
                Some(selector) => client
                    .opened_project_for_selector(Some(selector))
                    .is_some_and(|(_, _, is_home)| is_home),
                None => client.active_project_is_home(),
            };
            if !targets_home {
                return None;
            }
        }
        Some(local)
    }

    async fn perform_daemon_recovery(
        &self,
        skip_activation_lane: bool,
        skip_activation_lane_wait: Arc<tokio::sync::Notify>,
    ) -> DaemonRecoveryOutcome {
        daemon_recovery_test_delay().await;
        let Some(daemon_lock) = self.daemon_client.as_ref() else {
            return DaemonRecoveryOutcome::Failed("no daemon client configured".to_string());
        };
        let lane_guard = if skip_activation_lane {
            None
        } else {
            let lane = match tokio::time::timeout(crate::daemon::DAEMON_RECOVERY_LOCK_WAIT, async {
                daemon_lock.read().await.activation_lane()
            })
            .await
            {
                Ok(lane) => lane,
                Err(_) => {
                    let message = "timed out waiting for daemon activation lane".to_string();
                    self.note_daemon_failure("(unknown)", message.clone());
                    return DaemonRecoveryOutcome::Failed(message);
                }
            };
            let lock = lane.lock_owned();
            tokio::pin!(lock);
            tokio::select! {
                result = tokio::time::timeout(
                    crate::daemon::DAEMON_RECOVERY_LOCK_WAIT,
                    &mut lock,
                ) => match result {
                    Ok(guard) => Some(guard),
                    Err(_) => {
                        let message = "timed out waiting for daemon activation lane".to_string();
                        self.note_daemon_failure("(unknown)", message.clone());
                        return DaemonRecoveryOutcome::Failed(message);
                    }
                },
                _ = skip_activation_lane_wait.notified() => None,
            }
        };
        let old_client = match tokio::time::timeout(
            crate::daemon::DAEMON_RECOVERY_LOCK_WAIT,
            daemon_lock.read(),
        )
        .await
        {
            Ok(guard) => guard.clone(),
            Err(_) => {
                let message = "timed out waiting for daemon client lock".to_string();
                self.note_daemon_failure("(unknown)", message.clone());
                return DaemonRecoveryOutcome::Failed(message);
            }
        };
        let endpoint = old_client.base_url().to_string();
        self.daemon_degraded.lock().last_reconnect_attempt = Some(std::time::Instant::now());
        match old_client.reconnect().await {
            Ok(new_client) => {
                let mut client = match tokio::time::timeout(
                    crate::daemon::DAEMON_RECOVERY_LOCK_WAIT,
                    daemon_lock.write(),
                )
                .await
                {
                    Ok(guard) => guard,
                    Err(_) => {
                        crate::daemon::spawn_close_session(new_client);
                        let message =
                            "daemon recovery completed but client swap lock timed out".to_string();
                        self.note_daemon_failure(&endpoint, message.clone());
                        return DaemonRecoveryOutcome::Failed(message);
                    }
                };
                let same_session = client.session_id() == old_client.session_id()
                    && client.base_url() == old_client.base_url();
                let old_to_close = if same_session {
                    let replaced = std::mem::replace(&mut *client, new_client);
                    self.repeat_tracker.lock().clear();
                    self.republish_session_descriptor(&client);
                    Some(replaced)
                } else {
                    crate::daemon::spawn_close_session(new_client);
                    None
                };
                drop(client);
                drop(lane_guard);
                if let Some(old) = old_to_close {
                    crate::daemon::close_session_bounded(old).await;
                }
                tracing::info!("daemon reconnected successfully");
                DaemonRecoveryOutcome::Reconnected
            }
            Err(error) => {
                let message = format!("reconnect failed: {error}");
                tracing::warn!("daemon reconnect failed: {error:#}");
                self.note_daemon_failure(&endpoint, message.clone());
                DaemonRecoveryOutcome::Failed(message)
            }
        }
    }

    fn start_or_join_daemon_recovery(
        &self,
        skip_activation_lane: bool,
    ) -> tokio::sync::watch::Receiver<Option<DaemonRecoveryOutcome>> {
        let mut slot = self.daemon_recovery.current.lock();
        if let Some(flight) = slot.as_ref()
            && flight.outcome.borrow().is_none()
        {
            if skip_activation_lane {
                flight.skip_activation_lane_wait.notify_one();
            }
            return flight.outcome.clone();
        }
        let (tx, rx) = tokio::sync::watch::channel(None);
        let skip_activation_lane_wait = Arc::new(tokio::sync::Notify::new());
        *slot = Some(ActiveDaemonRecoveryFlight {
            outcome: rx.clone(),
            skip_activation_lane_wait: Arc::clone(&skip_activation_lane_wait),
        });
        drop(slot);
        let server = self.clone();
        tokio::spawn(async move {
            let outcome = server
                .perform_daemon_recovery(skip_activation_lane, skip_activation_lane_wait)
                .await;
            let _ = tx.send(Some(outcome));
        });
        rx
    }

    fn daemon_recovery_in_flight(&self) -> bool {
        self.daemon_recovery
            .current
            .lock()
            .as_ref()
            .is_some_and(|flight| flight.outcome.borrow().is_none())
    }

    async fn wait_for_daemon_recovery(
        &self,
        skip_activation_lane: bool,
        budget: Duration,
    ) -> Result<DaemonRecoveryOutcome, ()> {
        let mut rx = self.start_or_join_daemon_recovery(skip_activation_lane);
        let wait = async {
            loop {
                if let Some(outcome) = rx.borrow_and_update().clone() {
                    return outcome;
                }
                if rx.changed().await.is_err() {
                    return DaemonRecoveryOutcome::Failed(
                        "daemon recovery task ended unexpectedly".to_string(),
                    );
                }
            }
        };
        tokio::time::timeout(budget, wait).await.map_err(|_| ())
    }

    /// Wait as a read does, and return the wait it was allowed. The bound is read
    /// again when it runs out: a daemon can take back its record while it stops.
    async fn wait_for_daemon_read_recovery(
        &self,
        skip_activation_lane: bool,
        client: &crate::daemon::DaemonSessionClient,
    ) -> (Result<DaemonRecoveryOutcome, ()>, Duration) {
        let started = tokio::time::Instant::now();
        let mut budget = client.recovery_read_wait();
        loop {
            let left = budget.saturating_sub(started.elapsed());
            let recovery = self
                .wait_for_daemon_recovery(skip_activation_lane, left)
                .await;
            let allowed = client.recovery_read_wait();
            if recovery.is_ok() || allowed <= budget {
                return (recovery, budget);
            }
            budget = allowed;
        }
    }

    /// Forward a tool call to the daemon. Returns:
    /// - `Some(result)` on success
    /// - `None` on connection failure (after one reconnect attempt), signalling
    ///   the caller to fall through to local execution
    ///
    /// Degraded recovery contract: a degraded client still makes ONE success
    /// probe per call; when it fails, rediscovery (reconnect) is attempted at
    /// most once per [`DAEMON_RECONNECT_COOLDOWN`] — a daemon restarted on a
    /// NEW endpoint must be found without an MCP client restart (the
    /// sticky-degraded incident class), while a permanently dead daemon must
    /// not turn every call into a reconnect storm.
    ///
    /// Write safety (#1033): a write that may have reached the daemon is never
    /// retried blindly after transport loss. A caller-supplied idempotency key
    /// lets the daemon's existing replay guard make the retry safe; keyless
    /// writes (and writes without a replay guard) return a clear unknown-outcome
    /// error instead, and never fall through to a local write after an ambiguous
    /// send. A write whose connection failed before any request bytes were sent
    /// still reconnects and retries once, preserving recovery.
    ///
    /// #1175: when the daemon that took over is newer than this connector, the
    /// call is refused instead of falling through to the local index.
    pub(crate) async fn proxy_tool_call<T>(&self, tool_name: &str, params: &T) -> Option<String>
    where
        T: serde::Serialize,
    {
        self.daemon_client.as_ref()?;
        let served = self.proxy_tool_call_or_fall_back(tool_name, params).await;
        if served.is_some() {
            return served;
        }
        let refusal = stale_connector::refusal(None).await?;
        result_status::clear_project_evidence();
        result_status::record_read_outcome(result_status::ReadOutcome::Unavailable {
            retryable: false,
        });
        Some(refusal)
    }

    /// The refusal this connector answers with once a newer daemon took over.
    async fn stale_connector_refusal(&self) -> Option<String> {
        if !stale_connector::is_watching() {
            return None;
        }
        let connected = match self.daemon_client.as_ref() {
            Some(client) => client.read().await.port(),
            None => None,
        };
        stale_connector::refusal(connected).await
    }

    async fn proxy_tool_call_or_fall_back<T>(&self, tool_name: &str, params: &T) -> Option<String>
    where
        T: serde::Serialize,
    {
        let daemon_lock = self.daemon_client.as_ref()?;

        let was_degraded = self.daemon_degraded.lock().degraded;

        let mut value = match serde_json::to_value(params) {
            Ok(value) => value,
            Err(error) => {
                result_status::record_read_outcome(result_status::ReadOutcome::InvalidRequest);
                return Some(format!("Daemon proxy serialization failed: {error}"));
            }
        };
        let project_omitted = value.get("project").is_none_or(serde_json::Value::is_null)
            && value.get("projects").is_none_or(serde_json::Value::is_null);
        let follows_absolute_path = value.get("project").is_none_or(serde_json::Value::is_null)
            && crate::codemode::read_routes::compatibility_read_op(tool_name)
                .zip(value.as_object())
                .is_some_and(|(op, args)| {
                    crate::codemode::read_routes::has_absolute_read_path(op, args) == Ok(true)
                });
        // A daemon session may target an ACTIVE sibling even when the caller
        // omitted `project`. If transport recovery ultimately fails, executing
        // the same request against this adapter's immutable HOME would return
        // or mutate the wrong repository. Precompute the safe fallback policy
        // from the exact serialized selector and the client's pinned working
        // set; a successful initial/retry daemon call is unaffected.
        let (local_fallback_refusal, mut expected_daemon_project_id, known_daemon_project) = {
            let client = daemon_lock.read().await;
            let has_project_topology =
                client.project_root().is_some() || client.activated_root().is_some();
            if value
                .get("projects")
                .is_some_and(|projects| !projects.is_null())
            {
                (
                    Some(format!(
                        "Error: project_routing: a set-valued daemon request cannot fall back to \
                         adapter HOME project '{}'. Restore daemon routing and retry.",
                        client.project_id()
                    )),
                    None,
                    false,
                )
            } else if follows_absolute_path {
                (
                    Some("Error: project_routing: restore daemon routing before retrying an absolute path read.".to_owned()),
                    None,
                    false,
                )
            } else {
                match value.get("project") {
                    Some(serde_json::Value::String(selector)) if !selector.trim().is_empty() => {
                        match client.opened_project_for_selector(Some(selector)) {
                            Some((project_id, _, true)) => (None, Some(project_id), true),
                            Some((project_id, _, false)) => (
                                Some(format!(
                                    "Error: project_routing: daemon project '{project_id}' cannot \
                                     fall back to adapter HOME project '{}'. Restore daemon routing \
                                     and retry.",
                                    client.project_id()
                                )),
                                Some(project_id),
                                true,
                            ),
                            None => (
                                Some(format!(
                                    "Error: project_routing: project selector '{}' cannot be resolved \
                                     for safe HOME fallback. Restore daemon routing and retry.",
                                    selector
                                )),
                                Some(if has_project_topology {
                                    // NUL cannot occur in an OS path-derived project ID or
                                    // name. Keep this non-empty so selector normalization can
                                    // never reinterpret an unresolved explicit selector as
                                    // omission.
                                    "\0unresolved-project-selector".to_string()
                                } else {
                                    selector.to_string()
                                }),
                                false,
                            ),
                        }
                    }
                    Some(serde_json::Value::Null) | None => {
                        let active_project_id = client.active_project_id();
                        (
                            (!client.active_project_is_home()).then(|| {
                                format!(
                                    "Error: project_routing: ACTIVE daemon project '{}' cannot fall \
                                     back to adapter HOME project '{}'. Restore daemon routing and \
                                     retry.",
                                    active_project_id,
                                    client.project_id()
                                )
                            }),
                            has_project_topology.then_some(active_project_id),
                            true,
                        )
                    }
                    Some(_) => (
                        Some(format!(
                            "Error: project_routing: a malformed project selector cannot inherit \
                             adapter HOME project '{}'. Correct the selector and retry.",
                            client.project_id()
                        )),
                        None,
                        false,
                    ),
                }
            }
        };
        // Omission means the session ACTIVE project, but ACTIVE can change in
        // another concurrent request after the snapshot above. Pin every
        // selector-capable scalar call to that canonical project ID before the
        // first attempt and reuse the same value for the reconnect retry. A
        // post-call receipt check is too late for structural edits: it cannot
        // undo a write that raced onto a newly activated sibling.
        if let Some(object) = value.as_object_mut() {
            // Never forward a caller-supplied internal route pin. Only this
            // trusted adapter seam may synthesize it from the connection's
            // canonical ACTIVE snapshot.
            object.remove(crate::daemon::PRIVATE_PROJECT_ROUTE_PIN);
            if let Some(project) = object.get_mut("project")
                && project.is_null()
                && let Some(expected_project_id) = expected_daemon_project_id.as_ref()
            {
                *project = serde_json::Value::String(expected_project_id.clone());
            } else if !object.contains_key("project")
                && crate::daemon::private_project_routed_tool(tool_name)
                && let Some(expected_project_id) = expected_daemon_project_id.as_ref()
            {
                // These tools deliberately have no public selector. Carry a
                // daemon-private pin so a concurrent ACTIVE change cannot move
                // the already-snapshotted operation onto another repository.
                object.insert(
                    crate::daemon::PRIVATE_PROJECT_ROUTE_PIN.to_string(),
                    serde_json::Value::String(expected_project_id.clone()),
                );
            }
        }
        // `status` and `health` report the daemon's own view, so they are the
        // way to look at a switch and never refused for one.
        let expected_active = (project_omitted
            && !follows_absolute_path
            && !matches!(tool_name, "status" | "health" | "health_compact")
            && value.as_object().is_some_and(|object| {
                object
                    .get("project")
                    .is_some_and(|project| project.is_string())
                    || object.contains_key(crate::daemon::PRIVATE_PROJECT_ROUTE_PIN)
            }))
        .then(|| expected_daemon_project_id.clone())
        .flatten();
        let write_call = proxy_call_is_write(tool_name, &value);
        let may_edit = proxy_tool_may_edit(tool_name);
        let replay_guarded_write = write_call && proxy_call_has_replay_key(tool_name, &value);
        let in_code_execute_attempt = CODE_EXECUTE_NO_PROXY_RETRY
            .try_with(|enabled| *enabled)
            .unwrap_or(false);
        // The call seam seeds this slot with adapter-local evidence. Once a
        // daemon hop begins, only a fully observed daemon receipt may describe
        // a successful proxy result. Clear HOME up front; explicit local
        // fallback paths restore a fresh local capture below.
        result_status::clear_project_evidence();
        if project_omitted && may_edit {
            let refusal = daemon_lock.read().await.lost_active_refusal();
            if let Some(refusal) = refusal {
                result_status::record_read_outcome(result_status::ReadOutcome::InvalidRequest);
                return Some(refusal);
            }
        }

        let first_definitely_not_sent;
        // First attempt.
        // IMPORTANT: The read lock on daemon_lock is held for the duration of
        // the HTTP call. If this hangs, it blocks reconnect (which needs a
        // write lock). We wrap in a timeout so read locks release promptly
        // on failure — the reqwest client also has its own timeout as a
        // backstop, but this ensures lock release within a tighter window.
        //
        // 30s (matching the post-reconnect retry and the governor's execution
        // bound), NOT tighter: a legitimately heavy read (get_repo_map full
        // outline on a large index) must not be misclassified as transport
        // death — that was the delayed-refusal incident. A DEAD endpoint
        // still fails fast (connect refused), so this costs nothing there.
        {
            let client = daemon_lock.read().await;
            unpin_unrestored_report(
                &client,
                tool_name,
                &mut value,
                &mut expected_daemon_project_id,
            );
            match tokio::time::timeout(
                std::time::Duration::from_secs(30),
                client.call_tool_value_expecting(
                    tool_name,
                    value.clone(),
                    expected_active.as_deref(),
                ),
            )
            .await
            {
                Ok(Ok(result)) => {
                    if replay_guarded_write
                        && let Some(error) = replay_failure_result(tool_name, &result)
                    {
                        self.note_daemon_recovered();
                        return Some(error);
                    }
                    self.validate_daemon_project_evidence(
                        tool_name,
                        &value,
                        expected_daemon_project_id.as_deref(),
                    );
                    self.note_daemon_recovered();
                    return Some(result);
                }
                Ok(Err(error)) if error.is::<crate::daemon::ActiveProjectMoved>() => {
                    let moved = error
                        .downcast_ref::<crate::daemon::ActiveProjectMoved>()
                        .expect("checked by the guard");
                    self.note_daemon_recovered();
                    result_status::record_read_outcome(result_status::ReadOutcome::InvalidRequest);
                    return Some(
                        client.follow_active_project(moved, may_edit || in_code_execute_attempt),
                    );
                }
                Ok(Err(error)) => {
                    first_definitely_not_sent = daemon_error_definitely_not_sent(&error);
                    self.note_daemon_failure(client.base_url(), error.to_string());
                    tracing::warn!(
                        tool = tool_name,
                        "daemon proxy call failed, attempting reconnect: {error}"
                    );
                }
                Err(_elapsed) => {
                    first_definitely_not_sent = false;
                    self.note_daemon_failure(
                        client.base_url(),
                        "probe timed out after 30s".to_string(),
                    );
                    tracing::warn!(
                        tool = tool_name,
                        "daemon proxy call timed out after 30s, attempting reconnect"
                    );
                }
            }
        }

        let write_may_have_run = write_call && !first_definitely_not_sent;
        if in_code_execute_attempt && !write_call && first_definitely_not_sent {
            return Some(format!(
                "Error: daemon_transport: {tool_name} was not run: the daemon connection was lost during code_execute. It is safe to call it again."
            ));
        }
        if in_code_execute_attempt && !first_definitely_not_sent {
            return Some(format!(
                "Error: daemon_transport: {tool_name} failed during its single code_execute attempt; outcome unknown (the operation may have run). Check repository state before attempting it again."
            ));
        }
        // A nested write whose connect failed never left this process; it may
        // still reconnect and retry below, but must never fall back to local
        // execution inside code_execute.
        if write_call && write_may_have_run && !replay_guarded_write {
            tracing::warn!(
                tool = tool_name,
                "ambiguous write failure; not retrying and not falling back to local"
            );
            return Some(write_outcome_unknown_error(tool_name, false));
        }

        let recovery_project = {
            let client = daemon_lock.read().await;
            let project_id = expected_daemon_project_id
                .as_deref()
                .filter(|id| !id.starts_with('\0'))
                .map(str::to_owned)
                .unwrap_or_else(|| client.active_project_id());
            let project_name = client.project_name_for_id(&project_id);
            (project_id, project_name)
        };
        let recovery_flight_active = self.daemon_recovery_in_flight();
        if was_degraded {
            // Bounded rediscovery: inside the cooldown, serve locally when no
            // shared recovery is already in flight; otherwise join that shared
            // flight and wait only within the recovery wait budget.
            let cooling = self
                .daemon_degraded
                .lock()
                .last_reconnect_attempt
                .map(|attempt| attempt.elapsed() < DAEMON_RECONNECT_COOLDOWN)
                .unwrap_or(false);
            if cooling && !recovery_flight_active {
                if write_call && write_may_have_run {
                    tracing::warn!(
                        tool = tool_name,
                        "ambiguous write failed during reconnect cooldown; refusing local fallback"
                    );
                    return Some(write_outcome_unknown_error(tool_name, false));
                }
                if write_call {
                    if in_code_execute_attempt {
                        tracing::warn!(
                            tool = tool_name,
                            "nested write certainly not sent during reconnect cooldown; refusing local fallback"
                        );
                        return Some(write_not_sent_error(tool_name));
                    }
                    tracing::warn!(
                        tool = tool_name,
                        "write certainly not sent during reconnect cooldown; allowing safe local fallback"
                    );
                } else {
                    tracing::warn!(
                        tool = tool_name,
                        "daemon proxy probe failed while degraded (reconnect cooldown active), falling back to local execution"
                    );
                }
                if let Some(refusal) = local_fallback_refusal.clone() {
                    result_status::clear_project_evidence();
                    // A routing refusal: the request named a project this lane
                    // cannot serve.
                    result_status::record_read_outcome(result_status::ReadOutcome::InvalidRequest);
                    return Some(refusal);
                }
                self.ensure_local_index().await;
                self.restore_local_project_evidence();
                return None;
            }
            if !cooling && !recovery_flight_active {
                tracing::info!(
                    "daemon degraded past reconnect cooldown; attempting bounded rediscovery"
                );
            }
        }

        // Shared single-flight recovery. A timed-out reader returns a
        // retryable not-run result while the recovery task continues; old
        // session close is detached so it never blocks the retry.
        // index_folder joins an in-flight recovery by design: as a write it
        // waits for shared recovery within the 30 s write budget above and
        // only skips recovery's wait on the activation lane it already holds.
        let skip_recovery_activation_lane = tool_name == "index_folder"
            || (in_code_execute_attempt && tool_name == "checkpoint_now");
        let (recovery, recovery_budget) = if write_call {
            let budget = crate::daemon::DAEMON_RECOVERY_WRITE_WAIT_BUDGET;
            let recovery = self
                .wait_for_daemon_recovery(skip_recovery_activation_lane, budget)
                .await;
            (recovery, budget)
        } else {
            let client = daemon_lock.read().await.clone();
            self.wait_for_daemon_read_recovery(skip_recovery_activation_lane, &client)
                .await
        };
        match recovery {
            Ok(DaemonRecoveryOutcome::Reconnected) => {}
            Ok(DaemonRecoveryOutcome::Failed(reconnect_error)) => {
                if write_call {
                    if write_may_have_run {
                        return Some(write_outcome_unknown_error(tool_name, false));
                    }
                    if in_code_execute_attempt {
                        return Some(write_not_sent_error(tool_name));
                    }
                }
                if let Some(refusal) = local_fallback_refusal.clone() {
                    result_status::clear_project_evidence();
                    if known_daemon_project {
                        result_status::record_read_outcome(
                            result_status::ReadOutcome::Unavailable { retryable: true },
                        );
                        return Some(daemon_recovery_failed_read_error(
                            &recovery_project.1,
                            &recovery_project.0,
                            &format!("read '{tool_name}'"),
                            &reconnect_error,
                        ));
                    }
                    result_status::record_read_outcome(result_status::ReadOutcome::InvalidRequest);
                    return Some(refusal);
                }
                self.ensure_local_index().await;
                self.restore_local_project_evidence();
                return None;
            }
            Err(()) => {
                if write_call {
                    if write_may_have_run {
                        return Some(write_outcome_unknown_error(tool_name, false));
                    }
                    if !in_code_execute_attempt && local_fallback_refusal.is_none() {
                        self.ensure_local_index().await;
                        self.restore_local_project_evidence();
                        return None;
                    }
                    return Some(write_not_sent_error(tool_name));
                }
                if local_fallback_refusal.is_none() {
                    // HOME fallback is safe (no selected sibling); keep serving
                    // local while the shared recovery continues in background.
                    self.ensure_local_index().await;
                    self.restore_local_project_evidence();
                    return None;
                }
                result_status::clear_project_evidence();
                if !known_daemon_project {
                    result_status::record_read_outcome(result_status::ReadOutcome::InvalidRequest);
                    return local_fallback_refusal;
                }
                result_status::record_read_outcome(result_status::ReadOutcome::Unavailable {
                    retryable: true,
                });
                return Some(daemon_recovery_timeout_read_error(
                    &recovery_project.1,
                    &recovery_project.0,
                    &format!("read '{tool_name}'"),
                    recovery_budget,
                ));
            }
        }

        // Retry with the fresh client.
        {
            let client = daemon_lock.read().await;
            unpin_unrestored_report(
                &client,
                tool_name,
                &mut value,
                &mut expected_daemon_project_id,
            );
            match tokio::time::timeout(
                std::time::Duration::from_secs(30),
                client.call_tool_value_expecting(
                    tool_name,
                    value.clone(),
                    expected_active.as_deref(),
                ),
            )
            .await
            {
                Ok(Ok(result)) => {
                    if replay_guarded_write
                        && let Some(error) = replay_failure_result(tool_name, &result)
                    {
                        self.note_daemon_recovered();
                        return Some(error);
                    }
                    self.validate_daemon_project_evidence(
                        tool_name,
                        &value,
                        expected_daemon_project_id.as_deref(),
                    );
                    self.note_daemon_recovered();
                    Some(result)
                }
                Ok(Err(error)) if error.is::<crate::daemon::ActiveProjectMoved>() => {
                    let moved = error
                        .downcast_ref::<crate::daemon::ActiveProjectMoved>()
                        .expect("checked by the guard");
                    self.note_daemon_recovered();
                    result_status::record_read_outcome(result_status::ReadOutcome::InvalidRequest);
                    let refusal =
                        client.follow_active_project(moved, may_edit || in_code_execute_attempt);
                    // This request ran nothing, but the attempt before it may have.
                    Some(if write_may_have_run {
                        write_outcome_unknown_error(tool_name, true)
                    } else {
                        refusal
                    })
                }
                Ok(Err(error)) => {
                    let retry_definitely_not_sent = daemon_error_definitely_not_sent(&error);
                    tracing::warn!(
                        tool = tool_name,
                        "daemon proxy call failed after reconnect, falling back to local: {error}"
                    );
                    self.note_daemon_failure(client.base_url(), error.to_string());
                    if write_call {
                        if write_may_have_run || !retry_definitely_not_sent {
                            return Some(write_outcome_unknown_error(tool_name, true));
                        }
                        if in_code_execute_attempt {
                            return Some(write_not_sent_error(tool_name));
                        }
                    }
                    if let Some(refusal) = local_fallback_refusal.clone() {
                        result_status::clear_project_evidence();
                        // A routing refusal: the request named a project this lane
                        // cannot serve.
                        result_status::record_read_outcome(
                            result_status::ReadOutcome::InvalidRequest,
                        );
                        return Some(refusal);
                    }
                    self.ensure_local_index().await;
                    self.restore_local_project_evidence();
                    None
                }
                Err(_elapsed) => {
                    tracing::warn!(
                        tool = tool_name,
                        "daemon proxy call timed out after reconnect, falling back to local"
                    );
                    self.note_daemon_failure(
                        client.base_url(),
                        "post-reconnect call timed out after 30s".to_string(),
                    );
                    if write_call {
                        return Some(write_outcome_unknown_error(tool_name, true));
                    }
                    if let Some(refusal) = local_fallback_refusal {
                        result_status::clear_project_evidence();
                        // A routing refusal: the request named a project this lane
                        // cannot serve.
                        result_status::record_read_outcome(
                            result_status::ReadOutcome::InvalidRequest,
                        );
                        return Some(refusal);
                    }
                    self.ensure_local_index().await;
                    self.restore_local_project_evidence();
                    None
                }
            }
        }
    }

    /// Mark the daemon proxy healthy again (successful call or reconnect).
    pub(super) fn note_daemon_recovered(&self) {
        let was_degraded = {
            let mut state = self.daemon_degraded.lock();
            let was_degraded = state.degraded;
            if was_degraded {
                tracing::info!("daemon proxy recovered; clearing degraded state");
            }
            *state = DaemonDegradation::default();
            was_degraded
        };
        // Feature 032 (F2): locally-served -> daemon-served is an incarnation
        // change. A repeat run must not survive a change of the index
        // instance it was observed against, so every run is dropped here
        // (a false negative at worst, never a false claim).
        if was_degraded {
            self.repeat_tracker.lock().clear();
        }
    }

    /// Record a proxy failure with endpoint provenance (base URL only — never
    /// auth material) for health rendering and rediscovery decisions.
    pub(super) fn note_daemon_failure(&self, endpoint: &str, failure: String) {
        let was_healthy = {
            let mut state = self.daemon_degraded.lock();
            let was_healthy = !state.degraded;
            state.degraded = true;
            state.last_failure = Some(failure);
            state.last_failure_at = Some(std::time::Instant::now());
            state.last_endpoint = Some(endpoint.to_string());
            was_healthy
        };
        // Feature 032 (F2): daemon-served -> degraded is an incarnation
        // change: whatever serves next (a replacement daemon or the local
        // fallback) is not the index the runs were observed against, so every
        // run is dropped. Repeated failures while already degraded change
        // nothing and keep the local lane's runs intact.
        if was_healthy {
            self.repeat_tracker.lock().clear();
        }
    }

    /// Health surface hook: the current degradation snapshot, or `None` when
    /// the daemon proxy is healthy (or absent).
    pub(crate) fn daemon_degradation_snapshot(&self) -> Option<DaemonDegradationSnapshot> {
        let state = self.daemon_degraded.lock();
        if !state.degraded {
            return None;
        }
        Some(DaemonDegradationSnapshot {
            endpoint: state
                .last_endpoint
                .clone()
                .unwrap_or_else(|| "(unknown)".to_string()),
            last_failure: state
                .last_failure
                .clone()
                .unwrap_or_else(|| "(unrecorded)".to_string()),
            retry_after_secs: state
                .last_reconnect_attempt
                .map(|attempt| {
                    DAEMON_RECONNECT_COOLDOWN
                        .as_secs()
                        .saturating_sub(attempt.elapsed().as_secs())
                })
                .unwrap_or(0),
        })
    }

    /// After a successful reconnect, republish this adapter's session
    /// descriptor so sidecar/hook discovery resolves the NEW session id and
    /// endpoint instead of the stale pre-reconnect ones.
    pub(super) fn republish_session_descriptor(&self, client: &crate::daemon::DaemonSessionClient) {
        let state_dir = self.descriptor_state_dir.read().clone();
        let (Some(state_dir), Some(port)) = (state_dir, client.port()) else {
            return;
        };
        if let Err(error) = crate::sidecar::port_file::write_session_descriptor(
            &state_dir,
            port,
            Some(client.session_id()),
            client.project_root(),
            client.daemon_started_at(),
        ) {
            tracing::warn!("failed to republish session descriptor after reconnect: {error}");
        }
    }

    /// The shared daemon-client slot, so process-lifecycle tasks (heartbeat,
    /// shutdown close) follow the CURRENT session across reconnects instead
    /// of a stale clone of the original.
    pub fn daemon_client_slot(
        &self,
    ) -> Option<Arc<tokio::sync::RwLock<crate::daemon::DaemonSessionClient>>> {
        self.daemon_client.clone()
    }

    /// Install the descriptor republish context (called by the stdio
    /// bootstrap once the control-state dir is known).
    pub fn set_descriptor_state_dir(&self, state_dir: ControlStateDir) {
        *self.descriptor_state_dir.write() = Some(state_dir);
    }

    pub(crate) async fn proxy_tool_call_without_params(&self, tool_name: &str) -> Option<String> {
        self.proxy_tool_call(tool_name, &serde_json::json!({}))
            .await
    }

    /// Lazily initialize the local index when the daemon is unreachable.
    /// Uses `SharedIndexHandle::reload` to populate the empty in-process index
    /// from disk, enabling graceful degradation to local-only mode.
    ///
    /// Root-mismatch invalidation: the early return fires only when the index is
    /// non-empty AND was built from the SAME root we are now targeting. If the
    /// target `repo_root` changed (a project switch via any `set_repo_root`
    /// caller) the recorded root no longer matches, so we fall through and
    /// reload from the current root instead of serving the previous project.
    /// This closes the stale-project class structurally — no caller has to
    /// remember to call `reset_to_empty` for correctness (that path still works
    /// and remains as defense in depth). Both roots are normalized via the same
    /// [`normalize_root`](crate::live_index::store::normalize_root) helper so the
    /// steady state (same project, repeated calls) never reloads on a cosmetic
    /// `\\?\` / trailing-slash / separator / case difference.
    pub(super) async fn ensure_local_index(&self) {
        {
            let mut watcher = self.watcher_info.lock();
            *watcher = WatcherInfo::detached_local_fallback();
        }

        let repo_root = self.capture_repo_root();

        // Early return only when the index is non-empty AND its recorded root
        // matches the current target root (normalized compare). A non-empty
        // index built from a different root is stale: fall through to reload.
        let published = self.index.data_plane().published_state();
        if published.file_count > 0 {
            let target_root = repo_root
                .as_deref()
                .map(crate::live_index::store::normalize_root);
            match (&published.indexed_root, &target_root) {
                // Same project: serve the loaded index, no reload.
                (Some(indexed), Some(target)) if indexed == target => return,
                // No target root to compare against (cannot do better than the
                // already-loaded index): keep serving it rather than dropping to
                // an empty index we cannot repopulate.
                (_, None) => return,
                // Root mismatch (or an index with no recorded root): stale —
                // fall through and reload from the current target root.
                _ => {}
            }
        }

        if let Some(root) = repo_root {
            tracing::info!(
                root = %root.display(),
                "daemon unreachable — loading local index as fallback"
            );
            match self.index.data_plane().reload(&root) {
                Ok(()) => {
                    let published = self.index.data_plane().published_state();
                    tracing::info!(
                        files = published.file_count,
                        symbols = published.symbol_count,
                        "local fallback index loaded"
                    );
                    // Feature 032 (F2): a reloaded local index is a new
                    // incarnation; runs observed against the previous
                    // publication (daemon or local) must not survive it.
                    self.repeat_tracker.lock().clear();

                    // Spawn git temporal computation so co-change queries work
                    // after daemon degradation (mirrors index_folder behaviour).
                    let expected_gen = self.index.data_plane().current_project_generation();
                    crate::live_index::git_temporal::spawn_git_temporal_computation(
                        self.index.shared(),
                        root,
                        expected_gen,
                    );
                }
                Err(error) => {
                    tracing::error!("failed to load local fallback index: {error}");
                }
            }
        } else {
            tracing::warn!("daemon unreachable and no repo root available for local fallback");
        }
    }

    /// Bind the workspace from MCP client-declared roots when nothing else did.
    ///
    /// Called from [`ServerHandler::on_initialized`] after the client sends
    /// `notifications/initialized`, this queries the client's `roots/list` and
    /// resolves a workspace root with strict precedence:
    /// `SYMFORGE_WORKSPACE_ROOT` > client roots > launch-CWD walk
    /// ([`crate::discovery::resolve_workspace_root`]).
    ///
    /// Precedence is honored against the *already-bound* server state rather
    /// than re-deciding it: startup resolved the env override and the CWD walk
    /// before the transport came up. The env override always wins — if it is set
    /// and valid the bound root came from it and this is a deliberate no-op.
    ///
    /// Two paths let declared client roots bind/retarget despite an existing
    /// binding, both narrowly gated (see the body):
    ///   - the keystone home-CWD case where neither env nor CWD bound anything
    ///     (Cursor from a home directory: `repo_root: None`, empty index); and
    ///   - (012 D4-A) a daemon-proxy session that came up bound to a CWD-derived
    ///     root with NO env override — there client roots are authoritative
    ///     (`roots > CWD`) and retarget the live session, fixing the wrong-repo
    ///     binding that a stale launch CWD would otherwise pin forever.
    ///
    /// In both cases the resolved root drives the existing [`Self::index_folder`]
    /// path, which loads the local in-process index or, in a daemon-proxy server,
    /// proxies the rebind to `index_folder_for_session` (the per-session retarget).
    /// A local (non-proxy) server that is already bound still returns immediately,
    /// preserving its loaded index byte-for-byte.
    ///
    /// Failures are logged and swallowed: a client that declares no roots, an
    /// unreachable `roots/list`, or a forbidden root must never break the
    /// session — the server simply stays in its existing (empty) state, exactly
    /// as before this hook existed.
    // ponytail: SEP-2577 deprecates the entire MCP Roots capability (Root,
    // ListRootsResult, peer.list_roots()) with NO replacement in rmcp 2.0 — it is
    // slated for removal from the spec, not renamed. `roots/list` is still the only
    // way a client can declare its workspace, so we keep using it and scope the
    // allow to this fn. Upgrade path: when the spec settles on a successor
    // capability (or rmcp removes Roots), migrate this single function.
    // https://github.com/modelcontextprotocol/modelcontextprotocol/pull/2577
    /// Ask the client for its `roots/list` URIs without binding yet.
    ///
    /// Used by the deferred stdio front so `roots/list` is solicited as soon as
    /// `notifications/initialized` arrives — in parallel with daemon session
    /// setup — rather than waiting for `StdioStartup::Ready`. Env authority and
    /// a missing roots capability still skip the round-trip. The single
    /// `Peer::list_roots` solicitation lives here (FR-314).
    #[allow(deprecated)]
    pub(crate) async fn fetch_client_root_uris(
        peer: &rmcp::Peer<RoleServer>,
    ) -> Option<Vec<String>> {
        // Env override always wins: never bother the client for roots.
        if crate::discovery::workspace_root_env_is_authoritative() {
            tracing::debug!(
                "workspace environment authority prevents client-roots retarget or fallback"
            );
            return None;
        }

        // Spec correctness: only issue `roots/list` when the client actually
        // declared the `roots` capability at `initialize`. A client that did not
        // advertise roots (capabilities `{}`) has no obligation to answer a
        // `roots/list` request and may never reply, which would hang this hook
        // (and the session) indefinitely. `peer_info()` is the client's stored
        // `InitializeRequestParams`; absent or roots-less capabilities => skip.
        let declares_roots = peer
            .peer_info()
            .map(|info| info.capabilities.roots.is_some())
            .unwrap_or(false);
        if !declares_roots {
            tracing::debug!("client did not declare the roots capability; workspace stays unbound");
            return None;
        }

        // Defense in depth: even a roots-declaring client could stall. Bound the
        // request so a non-answering peer cannot hang the session — on timeout we
        // simply leave the workspace unbound, identical to the no-roots path.
        let roots = match tokio::time::timeout(std::time::Duration::from_secs(5), peer.list_roots())
            .await
        {
            Ok(Ok(result)) => result.roots,
            Ok(Err(error)) => {
                // Client declined / transport error. Stay unbound (pre-hook behavior).
                tracing::debug!(%error, "client roots/list failed; workspace stays unbound");
                return None;
            }
            Err(_elapsed) => {
                tracing::warn!(
                    "client roots/list did not respond within 5s; workspace stays unbound"
                );
                return None;
            }
        };

        if roots.is_empty() {
            tracing::debug!("client declared no roots; workspace stays unbound");
            return None;
        }

        Some(roots.into_iter().map(|root| root.uri).collect())
    }

    /// Apply previously fetched client root URIs to this server.
    ///
    /// Re-checks the local-already-bound gate (which needs the live server) so a
    /// prefetch that raced ahead of Ready cannot reload a local index. Daemon
    /// proxies may still retarget when the declared root differs.
    pub(crate) async fn apply_prefetched_client_roots(&self, root_uris: Option<Vec<String>>) {
        let Some(root_uris) = root_uris else {
            return;
        };
        if crate::discovery::workspace_root_env_is_authoritative() {
            return;
        }
        if self.capture_repo_root().is_some() {
            let is_daemon_proxy = self.daemon_client.is_some();
            if !is_daemon_proxy {
                return;
            }
            tracing::debug!(
                "daemon-proxy bound from CWD (no env override); allowing client roots to retarget"
            );
        }

        // Reaching this point means env is not authoritative; Passing None for
        // the env slot therefore cannot let a client root jump ahead of an
        // authoritative environment decision — `env > roots` holds.
        let Some(resolved) = crate::discovery::resolve_workspace_root(None, &root_uris, None)
        else {
            tracing::info!(
                roots = ?root_uris,
                "no usable workspace among client roots (forbidden/unparseable); staying unbound"
            );
            return;
        };

        let _ = self.bind_declared_client_root(resolved).await;
    }

    async fn bind_workspace_from_client_roots(&self, peer: &rmcp::Peer<RoleServer>) {
        // Precedence: `SYMFORGE_WORKSPACE_ROOT (env) > client roots > CWD walk`.
        //
        // Two cases let declared client roots win over an already-bound root, both
        // gated so the single-harness happy path and the local (non-daemon) loaded
        // index are never disturbed:
        //
        //   1. Nothing was bound at startup (env + CWD both resolved nothing):
        //      client roots are the only signal — bind from them. This is the
        //      original home-CWD launcher fix (Cursor) and is unconditional.
        //
        //   2. (012 D4-A, per-connection RETARGET) A daemon-proxy session is
        //      ALWAYS bound at startup (to whatever the launch CWD resolved), so
        //      case 1 never fires for it and a stale CWD binding would silently
        //      win forever — the #1 field wrong-repo bug. When the bound root did
        //      NOT come from the env override, the client's declared roots are
        //      authoritative (`roots > CWD`) and must retarget the session via the
        //      existing `index_folder` → `index_folder_for_session` path.
        //
        // The env override always wins (case skipped) so `env > roots` holds, and
        // a local (non-proxy) server keeps its exact prior behavior: it returns
        // here whenever it is already bound, never reloading a loaded index.
        if self.capture_repo_root().is_some() {
            let is_daemon_proxy = self.daemon_client.is_some();
            if !is_daemon_proxy {
                return;
            }
            tracing::debug!(
                "daemon-proxy bound from CWD (no env override); allowing client roots to retarget"
            );
        }

        let uris = Self::fetch_client_root_uris(peer).await;
        self.apply_prefetched_client_roots(uris).await;
    }

    /// Bind this connection to `resolved`, the workspace its client's roots
    /// named, through [`Self::index_folder`]. Returns the `index_folder`
    /// outcome, or `None` when nothing needed to change: a daemon session
    /// already bound to that root keeps its index, because re-indexing it would
    /// rebuild and re-snapshot the project its session open just loaded.
    pub(crate) async fn bind_declared_client_root(&self, resolved: PathBuf) -> Option<String> {
        // Record the declared root first so health can flag a serving-root
        // mismatch even if the bind itself fails.
        *self.caller_declared_root.write() = Some(resolved.clone());
        if let Some(daemon_lock) = self.daemon_client.as_ref() {
            let active = daemon_lock.read().await.active_project_id();
            if crate::daemon::project_key(&resolved) == active {
                tracing::info!(
                    root = %resolved.display(),
                    "client roots name the root this session is already bound to; skipped the rebind"
                );
                return None;
            }
            tracing::info!(
                root = %resolved.display(),
                "client roots name a different root than this session's; retargeting"
            );
        } else {
            tracing::info!(
                root = %resolved.display(),
                "binding workspace from MCP client roots (no env/CWD root at startup)"
            );
        }

        // Drive the existing index path. `index_folder` handles both the local
        // in-process reload (this server) and, in a daemon-proxy server, the
        // proxied session rebind — so no new index plumbing is introduced.
        let input = crate::protocol::tools::IndexFolderInput {
            path: resolved.display().to_string(),
            idempotency_key: None,
            add: None,
            allow_protected_root: None,
        };
        let result = self
            .index_folder(rmcp::handler::server::wrapper::Parameters(input))
            .await;
        tracing::info!(outcome = %result, "workspace bind from client roots complete");
        Some(result)
    }

    /// Legacy-renderer dispatcher used by tests and the constrained A-019 relay.
    ///
    /// This broad dispatcher is not the production safety boundary. The facade
    /// relay checks its source-mutation-safe allowlist before calling here.
    ///
    /// Mirrors the tool-name match in `daemon::execute_tool_call`, but takes
    /// `&self` so parity tests can exercise handlers directly without a live
    /// daemon or MCP transport. Only the tools needed by the `tests/` suites
    /// are wired up here.
    #[doc(hidden)]
    pub async fn dispatch_tool_for_tests(
        &self,
        tool_name: &str,
        params: serde_json::Value,
    ) -> String {
        use rmcp::handler::server::wrapper::Parameters;
        fn decode<T: serde::de::DeserializeOwned>(params: serde_json::Value) -> Result<T, String> {
            serde_json::from_value(params).map_err(|e| format!("invalid tool parameters: {e}"))
        }
        macro_rules! call {
            ($method:ident, $input:ty) => {{
                match decode::<$input>(params) {
                    Ok(input) => self.$method(Parameters(input)).await,
                    Err(e) => e,
                }
            }};
        }
        match tool_name {
            "replace_symbol_body" => call!(replace_symbol_body, edit::ReplaceSymbolBodyInput),
            "insert_symbol" => call!(insert_symbol, edit::InsertSymbolInput),
            "delete_symbol" => call!(delete_symbol, edit::DeleteSymbolInput),
            "edit_within_symbol" => call!(edit_within_symbol, edit::EditWithinSymbolInput),
            "batch_edit" => call!(batch_edit, edit::BatchEditInput),
            "batch_rename" => call!(batch_rename, edit::BatchRenameInput),
            "batch_insert" => call!(batch_insert, edit::BatchInsertInput),
            "search_files" => call!(search_files, tools::SearchFilesInput),
            "search_text" => call!(search_text, tools::SearchTextInput),
            "search_knowledge" => call!(search_knowledge, tools::SearchKnowledgeInput),
            "review_knowledge" => call!(review_knowledge, tools::ReviewKnowledgeInput),
            "curate_knowledge" => call!(curate_knowledge, tools::CurateKnowledgeInput),
            "search_symbols" => call!(search_symbols, tools::SearchSymbolsInput),
            "get_file_context" => call!(get_file_context, tools::GetFileContextInput),
            "get_file_content" => call!(get_file_content, tools::GetFileContentInput),
            "get_symbol" => call!(get_symbol, tools::GetSymbolInput),
            "get_symbol_context" => call!(get_symbol_context, tools::GetSymbolContextInput),
            "find_references" => call!(find_references, tools::FindReferencesInput),
            "find_dependents" => call!(find_dependents, tools::FindDependentsInput),
            "inspect_match" => call!(inspect_match, tools::InspectMatchInput),
            "analyze_file_impact" => call!(analyze_file_impact, tools::AnalyzeFileImpactInput),
            "edit_plan" => call!(edit_plan, tools::EditPlanInput),
            "index_folder" => call!(index_folder, tools::IndexFolderInput),
            "detect_impact" => call!(detect_impact, tools::DetectImpactInput),
            "what_changed" => call!(what_changed, tools::WhatChangedInput),
            "diff_symbols" => call!(diff_symbols, tools::DiffSymbolsInput),
            "explore" => call!(explore, tools::ExploreInput),
            "ask" => call!(ask, tools::SmartQueryInput),
            "get_repo_map" => call!(get_repo_map, tools::GetRepoMapInput),
            "context_inventory" => self.context_inventory().await,
            "symforge_retrieve" => call!(symforge_retrieve, read_tools::SymforgeRetrieveInput),
            "health" => call!(health, tools::HealthInput),
            "health_compact" => self.health_compact().await,
            "conventions" => self.conventions().await,
            "secret_findings" => call!(
                secret_findings,
                crate::codemode::backend::SecretFindingsInput
            ),
            other => format!("dispatch_tool_for_tests: unknown tool '{other}'"),
        }
    }

    /// Test-only dispatcher that preserves public `CallToolResult` status metadata.
    ///
    /// This intentionally wires only handlers that already emit the SFB09 result-status
    /// contract. It lets conformance tests replay canonical JSON requests without
    /// starting an MCP transport or accepting string-only fake success paths.
    #[doc(hidden)]
    pub async fn dispatch_tool_result_for_tests(
        &self,
        tool_name: &str,
        params: serde_json::Value,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        // Feature 034: mirror production call_tool withheld scope so unit
        // harnesses observe `symforge/withheld` meta on admission refusals.
        let mut result = withheld::with_withheld_scope(
            self.dispatch_tool_result_for_tests_inner(tool_name, params),
        )
        .await?;
        mask_strict_tool_result(&mut result);
        Ok(result)
    }

    async fn dispatch_tool_result_for_tests_inner(
        &self,
        tool_name: &str,
        params: serde_json::Value,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        use rmcp::handler::server::wrapper::Parameters;

        fn invalid_request_result(
            tool_name: &str,
            message: impl Into<String>,
        ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
            let text = format!(
                "Invalid request for tool `{tool_name}`: {}\nRecovery: compare the request JSON with the advertised input schema from tool_definitions().",
                message.into()
            );
            Ok(
                result_status::ResultStatus::new(result_status::OutcomeClass::InvalidRequest)
                    .into_call_tool_result(text),
            )
        }

        fn decode<T: serde::de::DeserializeOwned>(params: serde_json::Value) -> Result<T, String> {
            serde_json::from_value(params).map_err(|e| format!("invalid tool parameters: {e}"))
        }

        macro_rules! call_statused {
            ($method:ident, $input:ty) => {{
                match decode::<$input>(params) {
                    Ok(input) => self.$method(Parameters(input)).await,
                    Err(error) => invalid_request_result(tool_name, error),
                }
            }};
        }

        match tool_name {
            "replace_symbol_body" => {
                call_statused!(replace_symbol_body_tool, edit::ReplaceSymbolBodyInput)
            }
            "batch_edit" => call_statused!(batch_edit_tool, edit::BatchEditInput),
            "insert_symbol" => call_statused!(insert_symbol_tool, edit::InsertSymbolInput),
            "delete_symbol" => call_statused!(delete_symbol_tool, edit::DeleteSymbolInput),
            "edit_within_symbol" => {
                call_statused!(edit_within_symbol_tool, edit::EditWithinSymbolInput)
            }
            "batch_rename" => call_statused!(batch_rename_tool, edit::BatchRenameInput),
            "batch_insert" => call_statused!(batch_insert_tool, edit::BatchInsertInput),
            "search_files" => call_statused!(search_files_tool, tools::SearchFilesInput),
            "search_text" => call_statused!(search_text_tool, tools::SearchTextInput),
            "search_symbols" => call_statused!(search_symbols_tool, tools::SearchSymbolsInput),
            "get_file_content" => {
                call_statused!(get_file_content_tool, tools::GetFileContentInput)
            }
            "get_symbol" => call_statused!(get_symbol_tool, tools::GetSymbolInput),
            "get_symbol_context" => {
                call_statused!(get_symbol_context_tool, tools::GetSymbolContextInput)
            }
            "find_references" => call_statused!(find_references_tool, tools::FindReferencesInput),
            "symforge" => call_statused!(symforge_facade_tool, crate::stel::SymforgeCallInput),
            "symforge_edit" => {
                call_statused!(symforge_edit_facade_tool, crate::stel::StelEditRequest)
            }
            "status" => call_statused!(status_stel_tool, crate::stel::StelStatusRequest),
            "secret_findings" => call_statused!(
                secret_findings_tool,
                crate::codemode::backend::SecretFindingsInput
            ),
            "secret_remediate" => {
                call_statused!(
                    secret_remediate_tool,
                    secret_remediate::SecretRemediateInput
                )
            }
            "code_search" => {
                call_statused!(code_search_tool, code_mode_tools::CodeSearchInput)
            }
            "code_execute" => {
                call_statused!(code_execute_tool, code_mode_tools::CodeExecuteInput)
            }
            other => {
                let text = format!(
                    "Unsupported tool `{other}` in public conformance harness.\nRecovery: add a statused dispatcher branch before adding the case, or remove the case from the public corpus."
                );
                Ok(
                    result_status::ResultStatus::new(result_status::OutcomeClass::InvalidRequest)
                        .into_call_tool_result(text),
                )
            }
        }
    }
}

/// Wire `SymForgeServer` as an MCP `ServerHandler`.
///
/// The `#[tool_handler]` macro delegates tool dispatch to `self.tool_router`
/// and supplies the `call_tool` / `list_tools` implementations automatically.
///
/// The prompt methods are hand-written (no `#[prompt_handler]`): unlike
/// `#[tool_handler]`, which defers to a manually defined method, the 3.x
/// `#[prompt_handler]` macro REPLACES a manual `list_prompts` in the annotated
/// impl block with its generated body (rmcp-macros 3.1.0
/// `prompt_handler.rs:85-87`), which would silently clobber the FR-310
/// cache-hint override. `get_prompt`/`list_prompts` below carry the exact
/// router delegation the macro would have generated.
#[tool_handler(router = self.tool_router)]
impl ServerHandler for SymForgeServer {
    fn get_info(&self) -> ServerConfig {
        // Override rmcp's `from_build_env` default, which expands
        // `CARGO_CRATE_NAME`/`CARGO_PKG_VERSION` inside the rmcp crate and would
        // otherwise identify this server as "rmcp"/<rmcp version>. `env!` here
        // expands in the symforge crate, staying in sync with Cargo.toml.
        let mut capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_prompts()
            .enable_resources();
        if skills::any_skill_allowed_on_current_surface() {
            capabilities = capabilities.enable_skills_with_directory_read();
        }
        let config = ServerConfig::new(capabilities.build()).with_server_info(
            rmcp::model::Implementation::new("symforge", env!("CARGO_PKG_VERSION")),
        );
        // SF-ADOPT-04: same env-driven profile `list_tools` serves, so the
        // instructions only name tools this connection can call (#874: with a
        // tool allow-list set, a generated line names exactly those tools).
        match surface_probe::connection_instructions() {
            Some(text) => config.with_instructions(text),
            None => config,
        }
    }

    /// FR-307 allow-list freeze (spec 025). rmcp 3.5.0's default already
    /// returns `KNOWN_VERSIONS` including `V_2026_07_28`; this override pins
    /// TODAY'S set explicitly so a future rmcp `"3.5"` semver update cannot
    /// auto-advertise a protocol revision symforge has never tested. Protocol
    /// exposure changes only by deliberate edit here. Extend, never shrink.
    fn supported_protocol_versions(
        &self,
    ) -> std::borrow::Cow<'static, [rmcp::model::ProtocolVersion]> {
        use rmcp::model::ProtocolVersion;
        std::borrow::Cow::Borrowed(&[
            ProtocolVersion::V_2024_11_05,
            ProtocolVersion::V_2025_03_26,
            ProtocolVersion::V_2025_06_18,
            ProtocolVersion::V_2025_11_25,
            ProtocolVersion::V_2026_07_28,
        ])
    }

    fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListResourcesResult, rmcp::ErrorData>> + Send + '_
    {
        // FR-310/FR-311: static list surface — constructor seeds
        // `result_type: Some(COMPLETE)` (FR-305 pinned shape); 1h TTL, Public
        // (`resource_definitions()` embeds no workspace data). The #874 tool
        // allow-list filter is per process, so Public still holds.
        // #875: a multi-repository serve lists repository resources per alias.
        // The list is a function of the process's fixed set, so Public still holds.
        let resources = match self.serve_projects.as_ref() {
            Some(projects) if projects.serves_several() => {
                projects.per_alias_resources(self.advertised_resource_definitions())
            }
            _ => self.advertised_resource_definitions(),
        };
        std::future::ready(Ok(ListResourcesResult::with_all_items(resources)
            .with_ttl_ms(3_600_000)
            .with_cache_scope(rmcp::model::CacheScope::Public)))
    }

    fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListResourceTemplatesResult, rmcp::ErrorData>>
    + Send
    + '_ {
        // FR-310/FR-311: static list surface — same cache policy as
        // `list_resources`.
        let templates = match self.serve_projects.as_ref() {
            Some(projects) if projects.serves_several() => {
                projects.project_templates(self.advertised_resource_template_definitions())
            }
            _ => self.advertised_resource_template_definitions(),
        };
        std::future::ready(Ok(ListResourceTemplatesResult::with_all_items(templates)
            .with_ttl_ms(3_600_000)
            .with_cache_scope(rmcp::model::CacheScope::Public)))
    }

    fn list_skills(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<rmcp::model::ListSkillsResult, rmcp::ErrorData>> + Send + '_
    {
        std::future::ready(skills::embedded_catalog().list_skills(request))
    }

    fn get_skill(
        &self,
        request: rmcp::model::GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<rmcp::model::GetSkillResult, rmcp::ErrorData>> + Send + '_
    {
        std::future::ready(skills::embedded_catalog().get_skill(&request.uri))
    }

    fn read_resource_directory(
        &self,
        request: rmcp::model::ReadResourceDirectoryRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<rmcp::model::ReadResourceDirectoryResult, rmcp::ErrorData>>
    + Send
    + '_ {
        std::future::ready(skills::embedded_catalog().read_resource_directory(&request))
    }

    fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<
        Output = Result<rmcp::model::ReadResourceResponse, rmcp::ErrorData>,
    > + Send
    + '_ {
        let uri = request.uri;
        // INV-1: the response enum exists only at this trait boundary; all
        // internal resource logic (and the spec-023 admission gating it wraps)
        // stays on `ReadResourceResult`.
        //
        // FR-319: resource reads never pass through `ResultStatus`, so project
        // evidence is attached here at the seam, inside the same evidence
        // scope `tools/call` uses (an inner daemon-proxied handler may
        // overwrite the seeded local evidence with its receipt).
        async move {
            if let Some(skill_read) = skills::embedded_catalog().read_resource(&uri) {
                return skill_read.map(rmcp::model::ReadResourceResponse::Complete);
            }
            if let Some(refusal) = self.stale_connector_refusal().await {
                return Err(rmcp::ErrorData::internal_error(refusal, None));
            }
            // #875: a multi-repository serve routes the read by its `project` query.
            // The reply keeps the URI the client asked for, `?project=` included, so
            // two repositories' contents never share one URI.
            let requested = uri.clone();
            let (server, uri) = match self.serve_projects.as_ref() {
                Some(projects) => projects.route_resource(self, &uri)?,
                None => (self, uri),
            };
            result_status::with_project_evidence_scope(server.local_project_evidence(), async {
                server.read_resource_uri(&uri).await.map(|mut result| {
                    if uri != requested {
                        for contents in &mut result.contents {
                            match contents {
                                rmcp::model::ResourceContents::TextResourceContents {
                                    uri, ..
                                }
                                | rmcp::model::ResourceContents::BlobResourceContents {
                                    uri, ..
                                } => *uri = requested.clone(),
                                // ponytail: a future content kind keeps its own URI.
                                _ => {}
                            }
                        }
                    }
                    result_status::attach_project_evidence_meta(&mut result.meta);
                    rmcp::model::ReadResourceResponse::Complete(result)
                })
            })
            .await
        }
    }

    /// MCP `tools/call` dispatch with a central compact-surface gate (P1-A).
    ///
    /// The `#[tool_handler]` macro only generates `call_tool` when the impl block
    /// does not already define one; by providing this method we replace the
    /// generated body while preserving its exact router delegation. The added
    /// gate enforces FR-008 at dispatch (not just at `tools/list`): when the
    /// active surface is [`crate::protocol::surface_probe::SurfaceProfile::Compact`], a `tools/call` for any tool
    /// name NOT in the advertised compact-3 set
    /// ([`crate::stel::surface::COMPACT_TOOL_NAMES`]) is rejected with an MCP
    /// `InvalidRequest` error. Core, Full and Meta surfaces are unaffected, so the
    /// default full surface and the opt-in core profile (which lists only
    /// some tools) reach every legacy tool; `SYMFORGE_SURFACE=compact` is the opt-in escape hatch
    /// that gates them. This is shared by both transports because stdio and the HTTP `/mcp`
    /// serve path dispatch through the same `ServerHandler::call_tool`.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        surface_probe::enforce_compact_surface(request.name.as_ref())?;
        let _open_call = stale_connector::OpenCall::begin();
        if let Some(refusal) = self.stale_connector_refusal().await {
            return Ok(stale_connector_answer(refusal));
        }
        let tool = request.name.clone();
        let version = context.protocol_version();
        // #875: a `symforge serve` with operator-fixed repositories routes the
        // call to one of them here, after the gate above and before any evidence,
        // so each answer names its own repository. The gate runs exactly once.
        let mut response = match self.serve_projects.as_ref() {
            Some(projects) => projects.route_tool_call(self, request, context).await?,
            None => self.dispatch_gated_tool_call(request, context).await?,
        };
        attach_structured_output(tool.as_ref(), version.as_ref(), &mut response);
        mask_strict_secret_values(&mut response);
        Ok(response)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        let mut tools = surface_probe::advertised_tools();
        // 2025-06-18+ defines `outputSchema`; older revisions get today's bytes.
        // The list is still a function of (process, revision) alone, never of
        // the caller, so the Public cache below still holds per revision.
        if surface_probe::defines_structured_output(context.protocol_version().as_ref()) {
            tools = surface_probe::with_output_schemas(tools);
        }
        // FR-305 pinned struct shape: the constructor seeds
        // `result_type: Some(COMPLETE)`. FR-310/FR-311: 1h TTL, Public — the
        // surface is fixed per-process (`SYMFORGE_SURFACE` is env-driven), and a
        // Public cache assumes ONE profile per HTTP origin (FR-311c). If core,
        // full and compact servers share an origin, a cached list from one is
        // served to the others: core<->full only hides or shows callable tools
        // (core refuses nothing); a core or full list reaching a compact client
        // discloses schemas the compact dispatch gate will refuse; a compact
        // list reaching core or full hides callable tools. Ordering is
        // deterministic (router insertion order), verified by test (SC-313).
        // The #874 tool allow-list (`SYMFORGE_TOOLS` / `serve --tools`) keeps
        // Public correct for the same reason: it is per process, never per
        // request or per API key, so one origin still serves one list.
        Ok(ListToolsResult::with_all_items(tools)
            .with_ttl_ms(3_600_000)
            .with_cache_scope(rmcp::model::CacheScope::Public))
    }

    /// Hand-written prompt dispatch — identical to what `#[prompt_handler]`
    /// would generate (see the impl-block doc comment for why the macro is not
    /// used).
    async fn get_prompt(
        &self,
        request: rmcp::model::GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetPromptResponse, rmcp::ErrorData> {
        if let Some(projects) = self.serve_projects.as_ref()
            && projects.serves_several()
        {
            return Err(rmcp::ErrorData::invalid_request(
                projects.prompts_refusal(),
                None,
            ));
        }
        let prompt_context = rmcp::handler::server::prompt::PromptContext::new(
            self,
            request.name,
            request.arguments,
            context,
        );
        self.prompt_router.get_prompt(prompt_context).await
    }

    /// Manual `list_prompts` override (FR-310): the macro body plus the
    /// FR-311 static-list cache hints.
    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListPromptsResult, rmcp::ErrorData> {
        // #875: a multi-repository serve lists none (it refuses them); the
        // list stays constant per process, so the Public cache still holds.
        let prompts = match self.serve_projects.as_ref() {
            Some(projects) if projects.serves_several() => Vec::new(),
            _ => self.prompt_router.list_all(),
        };
        Ok(rmcp::model::ListPromptsResult::with_all_items(prompts)
            .with_ttl_ms(3_600_000)
            .with_cache_scope(rmcp::model::CacheScope::Public))
    }

    /// React to the client's `notifications/initialized`.
    ///
    /// After the handshake completes, the client's MCP `roots` capability (the
    /// open workspace folder it declared) becomes queryable via `roots/list`.
    /// We use it to bind the workspace when the launch CWD and
    /// `SYMFORGE_WORKSPACE_ROOT` resolved nothing at startup — the keystone
    /// "index won't load" case for home-CWD launchers (Cursor). Precedence
    /// (`SYMFORGE_WORKSPACE_ROOT` > client roots > launch-CWD walk) is enforced
    /// inside [`Self::bind_workspace_from_client_roots`], which is a deliberate
    /// no-op whenever startup already bound a root.
    ///
    /// Scope (FR-316, spec 025): this hook fires only for stdio /
    /// legacy-lifecycle clients that send `notifications/initialized`. The
    /// stateless HTTP `/mcp` path serves requests directly with no handshake
    /// enforcement, so this hook never runs there; modern discover-lifecycle
    /// clients are bound by the fallback chain (`SYMFORGE_WORKSPACE_ROOT` >
    /// `index_folder` > CWD walk), with the residual wrong-binding case
    /// disclosed via `_meta` project evidence (FR-319).
    async fn on_initialized(&self, context: rmcp::service::NotificationContext<RoleServer>) {
        tracing::info!("client initialized");
        self.bind_workspace_from_client_roots(&context.peer).await;
    }
}

pub(crate) fn stale_connector_answer(refusal: String) -> rmcp::model::CallToolResponse {
    let mut result = result_status::ResultStatus::new(result_status::OutcomeClass::InternalFailure)
        .into_call_tool_result(refusal);
    result_status::attach_project_evidence_meta(&mut result.meta);
    rmcp::model::CallToolResponse::Complete(result)
}

fn mask_strict_secret_values(response: &mut rmcp::model::CallToolResponse) {
    if let rmcp::model::CallToolResponse::Complete(result) = response {
        mask_strict_tool_result(result);
    }
}

fn mask_strict_tool_result(result: &mut rmcp::model::CallToolResult) {
    use rmcp::model::{ContentBlock, MetaObject, ResourceContents};

    fn mask_string(text: &mut String) {
        if let Some(masked) = crate::knowledge::masking::mask_strict(text) {
            *text = masked;
        }
    }

    fn masked_json_string(text: &str) -> Option<String> {
        crate::knowledge::masking::mask_strict(&format!("={text}")).map(|masked| masked[1..].into())
    }

    fn mask_json(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(text) => {
                if let Some(masked) = masked_json_string(text) {
                    *text = masked;
                }
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(mask_json),
            serde_json::Value::Object(fields) => mask_fields(fields),
            _ => {}
        }
    }

    fn mask_fields(fields: &mut serde_json::Map<String, serde_json::Value>) {
        let mut renamed = Vec::new();
        fields.retain(|key, value| {
            mask_json(value);
            if let Some(masked) = masked_json_string(key) {
                renamed.push((key.clone(), masked, std::mem::take(value)));
                false
            } else {
                true
            }
        });
        renamed.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        for (_, masked, value) in renamed {
            let mut key = masked.clone();
            let mut index = 2;
            while fields.contains_key(&key) {
                key = format!("{masked}#{index}");
                index += 1;
            }
            fields.insert(key, value);
        }
    }

    fn mask_meta(meta: &mut Option<MetaObject>) {
        if let Some(meta) = meta {
            mask_fields(&mut meta.0);
        }
    }

    if let Some(value) = &mut result.structured_content {
        mask_json(value);
    }
    mask_meta(&mut result.meta);

    for block in &mut result.content {
        let (meta, annotations) = match block {
            ContentBlock::Text(block) => {
                mask_string(&mut block.text);
                (&mut block.meta, &mut block.annotations)
            }
            ContentBlock::Image(block) => {
                mask_string(&mut block.mime_type);
                (&mut block.meta, &mut block.annotations)
            }
            ContentBlock::Audio(block) => {
                mask_string(&mut block.mime_type);
                (&mut block.meta, &mut block.annotations)
            }
            ContentBlock::Resource(block) => {
                match &mut block.resource {
                    ResourceContents::TextResourceContents {
                        uri,
                        mime_type,
                        text,
                        meta,
                        ..
                    } => {
                        mask_string(text);
                        mask_string(uri);
                        mime_type.iter_mut().for_each(mask_string);
                        mask_meta(meta);
                    }
                    ResourceContents::BlobResourceContents {
                        uri,
                        mime_type,
                        meta,
                        ..
                    } => {
                        mask_string(uri);
                        mime_type.iter_mut().for_each(mask_string);
                        mask_meta(meta);
                    }
                    _ => {}
                }
                (&mut block.meta, &mut block.annotations)
            }
            ContentBlock::ResourceLink(link) => {
                mask_string(&mut link.uri);
                mask_string(&mut link.name);
                link.title.iter_mut().for_each(mask_string);
                link.description.iter_mut().for_each(mask_string);
                link.mime_type.iter_mut().for_each(mask_string);
                for icon in link.icons.iter_mut().flatten() {
                    mask_string(&mut icon.src);
                    icon.mime_type.iter_mut().for_each(mask_string);
                    icon.sizes.iter_mut().flatten().for_each(mask_string);
                }
                (&mut link.meta, &mut link.annotations)
            }
            _ => continue,
        };
        mask_meta(meta);
        if let Some(last_modified) = annotations
            .as_mut()
            .and_then(|annotations| annotations.last_modified.as_mut())
        {
            mask_string(last_modified);
        }
    }
}

/// `structuredContent` for a [`surface_probe::STRUCTURED_OUTPUT_TOOLS`] result on
/// a revision that defines it: a copy of the project evidence this result's
/// `_meta` already carries, so it reports exactly what the call observed and is
/// scoped to the repository the call was routed to. The text content is never
/// touched. An error result (a refusal) gets none, and an existing value or a
/// result without evidence is left as it is rather than filled in.
pub(crate) fn attach_structured_output(
    tool: &str,
    version: Option<&rmcp::model::ProtocolVersion>,
    response: &mut rmcp::model::CallToolResponse,
) {
    if !surface_probe::STRUCTURED_OUTPUT_TOOLS.contains(&tool)
        || !surface_probe::defines_structured_output(version)
    {
        return;
    }
    let rmcp::model::CallToolResponse::Complete(result) = response else {
        return;
    };
    if result.is_error == Some(true) || result.structured_content.is_some() {
        return;
    }
    result.structured_content = result
        .meta
        .as_ref()
        .and_then(|meta| meta.0.get(result_status::PROJECT_EVIDENCE_META_KEY))
        .filter(|evidence| evidence.is_object())
        .cloned();
}

/// Whether `tool` answers from the index, so its answer must say what is still
/// unpublished. `status` is left out: it counts while it renders.
pub(crate) fn answers_from_index(tool: &str) -> bool {
    tool != "context_inventory"
        && (matches!(
            tool,
            "symforge" | "health_compact" | "trace_symbol" | "detect_changes"
        ) || crate::codemode::read_routes::compatibility_read_op(tool).is_some()
            || crate::codemode::CodeToolOp::from_name(tool).is_some_and(|op| !op.is_mutating()))
}

impl SymForgeServer {
    /// The `tools/call` body behind the surface gate: argument checks, evidence,
    /// dispatch, result typing and the repeat notice. Reached from `call_tool`
    /// after `enforce_compact_surface`, directly or through serve routing.
    pub(crate) async fn dispatch_gated_tool_call(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        if !answers_from_index(request.name.as_ref()) {
            return self.dispatch_checked_tool_call(request, context).await;
        }
        // Sampled before the handler loads its generation, as `read_noting_pending` does.
        let before = self.index.data_plane().pending_paths().len();
        let mut response = self.dispatch_checked_tool_call(request, context).await?;
        if let rmcp::model::CallToolResponse::Complete(result) = &mut response {
            // A refused argument list never reached the index.
            let count = if result_status::observed_outcome_class(result.meta.as_ref())
                == Some(result_status::OutcomeClass::InvalidRequest)
            {
                0
            } else {
                before.max(result_status::pending_changes_in(result.meta.as_ref()))
            };
            if let Some(note) = crate::live_index::store::SharedIndexHandle::pending_note_for(count)
            {
                result_status::set_pending_changes(&mut result.meta, count);
                // A nested call hands its count to the script, which owns the one note line.
                if !code_mode_tools::nested_dispatch_active() {
                    result.content.push(rmcp::model::ContentBlock::text(note));
                }
            }
        }
        Ok(response)
    }

    async fn dispatch_checked_tool_call(
        &self,
        mut request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        // Feature 036 (FR-001/FR-002): an argument the tool does not define, or one
        // outside its mode, refuses the call here, BEFORE the repeat tracker observes it,
        // so a refused call can never count toward the repeat notice. A mode that a lone
        // argument selects is written into the arguments for the handler.
        let (selected_modes, value_notes) =
            match self.refuse_invalid_arguments(request.name.as_ref(), &mut request.arguments) {
                Ok(selected) => selected,
                Err(mut refusal) => {
                    // Like every other result, a refusal names the project it was judged for.
                    let evidence = self
                        .initial_project_evidence_for_call(request.arguments.as_ref())
                        .await;
                    result_status::with_project_evidence_scope(evidence, async {
                        result_status::attach_project_evidence_meta(&mut refusal.meta);
                    })
                    .await;
                    return Ok(rmcp::model::CallToolResponse::Complete(refusal));
                }
            };
        if self.daemon_client.is_none()
            && let Some(op) =
                crate::codemode::read_routes::compatibility_read_op(request.name.as_ref())
            && let Some(args) = request.arguments.as_mut()
        {
            let result = crate::codemode::read_routes::has_absolute_read_path(op, args).and_then(
                |absolute| {
                    if !absolute {
                        return Ok(());
                    }
                    let root = self.capture_repo_root();
                    let authority = self
                        .index
                        .with_admitted_replay_source(|_, _, authority| Arc::clone(authority))
                        .ok()
                        .flatten();
                    crate::codemode::read_routes::route_bound_read_paths(
                        op,
                        args,
                        root.as_deref(),
                        authority.as_deref(),
                    )
                },
            );
            if let Err(error) = result {
                return Ok(rmcp::model::CallToolResponse::Complete(
                    result_status::ResultStatus::new(result_status::OutcomeClass::InvalidRequest)
                        .into_call_tool_result(format!("Error: {}: {}", error.kind, error.message)),
                ));
            }
        }
        if let Some(response) = elicitation::confirm(self, &request, &context).await {
            return Ok(response);
        }
        // The admitted A-019 relay deliberately returns exact legacy renderer
        // bytes with no semantic result status. Record that fact from the typed
        // request before the router consumes it: the central plain-String
        // error heuristic must not reinterpret valid source text such as a file
        // beginning `Error:`. Denied or malformed relay requests remain outside
        // this exemption and retain their typed InvalidRequest result.
        let admitted_raw_measurement_relay = request.name.as_ref() == "symforge"
            && request
                .arguments
                .as_ref()
                .and_then(|arguments| {
                    serde_json::from_value::<crate::stel::SymforgeCallInput>(
                        serde_json::Value::Object(arguments.clone()),
                    )
                    .ok()
                })
                .and_then(|input| Some((input.probe_legacy_tool?, input.probe_legacy_args?)))
                .is_some_and(|(tool, args)| Self::facade_probe_is_measurement_safe(&tool, &args));
        // Feature 032 (US1): observe the lane and fingerprint the request
        // BEFORE `ToolCallContext::new` moves it. `None` means this call never
        // touches the tracker: an inert lane (no observable session identity),
        // an ineligible tool, or a set-valued `projects` fan-out.
        //
        // F2: the tracker's incarnation epoch is read HERE, before dispatch,
        // and carried on the key. rmcp runs each request in its own task, so a
        // concurrent request's transition `clear()` can land between this read
        // and the post-dispatch record; a key stamped with the superseded
        // epoch is refused there instead of anchoring a run across the change.
        // The epoch is read under the same lock that owns the run map — one
        // owner, so a reader can never see a bumped epoch beside stale runs.
        // Read unconditionally rather than behind an eligibility pre-check so
        // `RepeatKey::observe` stays the single owner of "does this call touch
        // the tracker"; an uncontended `parking_lot` lock on a `u64` is far
        // below the per-call budget of a handler that queries the index.
        let repeat_key = repeat::RepeatKey::observe(
            repeat::SessionDiscriminator::observe(self.transport_lane, &context),
            self.repeat_tracker.lock().epoch(),
            request.name.as_ref(),
            request.arguments.as_ref(),
        );
        let initial_project_evidence = self
            .initial_project_evidence_for_call(request.arguments.as_ref())
            .await;
        let tool_name = request.name.clone();
        let nested_input_required = code_mode_tools::NestedInputRequiredSlot::default();
        let mut code_request_context = context.clone();
        code_request_context
            .extensions
            .insert(code_mode_tools::RequestRetryState {
                request_state: request.request_state.clone(),
                input_responses: request.input_responses.clone(),
            });
        code_request_context
            .extensions
            .insert(nested_input_required.clone());
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        // Task 7: bind the selected-project evidence slot for this dispatch,
        // seeded with the LOCAL bound project; the daemon proxy layer
        // overwrites it with the daemon's receipt when it answers. Statused
        // results attach whatever is current at render time.
        result_status::with_project_evidence_scope(initial_project_evidence, async {
            withheld::with_withheld_scope(async {
                // The outcome the tool's own code decided, when it recorded one.
                let (response, recorded) =
                    result_status::with_read_outcome_scope(code_mode_tools::with_request_context(
                        code_request_context,
                        self.tool_router.call(tcc),
                    ))
                    .await;
                if let Some(input_required) = nested_input_required.take() {
                    return Ok(rmcp::model::CallToolResponse::InputRequired(input_required));
                }
                // FR-319 central evidence attachment (plan D1): statused results
                // already attached evidence inside `into_call_tool_result`
                // (single-writer wins — this seam never overwrites); plain-String
                // tools gain it here, and an unbound server discloses the explicit
                // unbound marker. Runs INSIDE the scope so a daemon receipt
                // recorded during the call is what gets attached. Wildcard arm per
                // FR-A2: this server only ever emits `Complete`.
                response.map(|response| match response {
                    rmcp::model::CallToolResponse::Complete(mut result) => {
                        result_status::attach_project_evidence_meta(&mut result.meta);
                        if result.is_error == Some(true) {
                            append_required_fields_hint(
                                self.tool_router.get(&tool_name),
                                &mut result,
                            );
                        }
                        // Semantic-error typing (worktree-routing incident): most
                        // primitive tools return plain String bodies, so a
                        // routing refusal or tool error reached the wire as
                        // isError:false — an authoritative-looking "failure read
                        // as success". Reclassify centrally via the ONE shared
                        // error-shape predicate so every tool inherits it without
                        // per-handler signature churn.
                        // Covered facade steps type their own status; their
                        // bodies can contain text that resembles a status line.
                        let typed_facade_step =
                            crate::stel::planner::FacadeStepTool::from_name(tool_name.as_ref())
                                .is_some();
                        // Typed status is authoritative on covered tools. Missing
                        // status is an internal failure, never a text-classified answer.
                        if !admitted_raw_measurement_relay
                            && (recorded.is_some() || typed_facade_step)
                            && result_status::observed_outcome_class(result.meta.as_ref()).is_none()
                        {
                            let class = recorded
                                .map(|outcome| outcome.class())
                                .unwrap_or(OutcomeClass::InternalFailure);
                            if class.is_error() {
                                result.is_error = Some(true);
                            }
                            result.meta.get_or_insert_with(Default::default).0.insert(
                                result_status::RESULT_STATUS_META_KEY.to_string(),
                                serde_json::to_value(result_status::ResultStatus::new(class))
                                    .expect("ResultStatus must serialize to JSON"),
                            );
                        }
                        let typed_result = typed_facade_step || recorded.is_some();
                        if !admitted_raw_measurement_relay
                            && !typed_result
                            && result.is_error != Some(true)
                        {
                            let body = result
                                .content
                                .iter()
                                .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
                                .collect::<Vec<_>>()
                                .join("\n");
                            if !body.is_empty() && tools::is_error_output(&body) {
                                result.is_error = Some(true);
                            } else if tools::is_index_unavailable_output(&body) {
                                // The index could not serve (loading, not loaded,
                                // degraded), so the call did not run. Statused tools
                                // already type this `internal_failure`; a plain-String
                                // tool reached the wire as isError:false, which reads
                                // exactly like a real empty answer. Never overwrite a
                                // status a statused tool wrote itself.
                                result.is_error = Some(true);
                                result
                                    .meta
                                    .get_or_insert_with(Default::default)
                                    .0
                                    .entry(result_status::RESULT_STATUS_META_KEY.to_string())
                                    .or_insert_with(|| {
                                        serde_json::to_value(result_status::ResultStatus::new(
                                            OutcomeClass::InternalFailure,
                                        ))
                                        .expect("ResultStatus must serialize to JSON")
                                    });
                            }
                        }
                        // Feature 036: a mode the server chose for the caller is named in
                        // the answer. After the error classification above (the note
                        // must not reach `is_error_output`), before the repeat tracker
                        // reads the body.
                        tool_contract::append_selection_note(&mut result, &selected_modes);
                        tool_contract::append_value_notes(&mut result, &value_notes);
                        // Feature 032 (US1): AFTER evidence attachment (the
                        // tracker reads the evidence this response actually
                        // carries) and AFTER the error reclassification (the
                        // notice text must never reach `is_error_output`). The
                        // lock is taken and released right here, synchronously.
                        if let Some(key) = repeat_key {
                            let observation = repeat::ServeObservation::from_result(&result);
                            let notice = self.repeat_tracker.lock().record_serve(key, observation);
                            if let Some(notice) = notice {
                                notice.attach(&mut result);
                            }
                        }
                        // Feature 034: plain-String tools may still hold pending
                        // withheld meta (statused path already drained it).
                        withheld::drain_pending_into_meta(&mut result.meta);
                        rmcp::model::CallToolResponse::Complete(result)
                    }
                    other => other,
                })
            })
            .await
        })
        .await
    }
}

/// rmcp's prefix for a tool-argument decode failure (`missing field`, wrong type).
const PARAMETER_DECODE_ERROR_PREFIX: &str = "failed to deserialize parameters:";

/// The required top-level fields of `tool`'s input schema, in schema order.
fn required_field_names(tool: &Tool) -> Vec<&str> {
    tool.input_schema
        .get("required")
        .and_then(serde_json::Value::as_array)
        .map(|names| names.iter().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default()
}

/// A parameter decode failure reaches the caller as serde text alone
/// (`missing field ...`), which does not say what the tool expects. Reword it through the
/// shared `decode_failure_text` (the embed lane prints the same bytes): serde's text first,
/// with every argument VALUE serde quoted in it removed, then one line naming the tool's
/// required top-level fields when it has any. Results that are not decode failures are
/// left byte-for-byte untouched.
fn append_required_fields_hint(tool: Option<&Tool>, result: &mut rmcp::model::CallToolResult) {
    for block in &mut result.content {
        if let rmcp::model::ContentBlock::Text(text) = block
            && let Some(message) = text.text.strip_prefix(PARAMETER_DECODE_ERROR_PREFIX)
        {
            let required = tool.map(required_field_names).unwrap_or_default();
            let name = tool.map_or("", |tool| tool.name.as_ref());
            text.text = crate::index_lifecycle::guidance::request_refusal::decode_failure_text(
                name,
                message.trim_start(),
                &required,
            );
            return;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::extract::{Path as AxumPath, State};
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::routing::post;
    use axum::{Json, Router};
    use rmcp::handler::server::wrapper::Parameters;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    fn only_text(result: &rmcp::model::CallToolResult) -> &str {
        match result.content.as_slice() {
            [rmcp::model::ContentBlock::Text(text)] => &text.text,
            other => panic!("expected exactly one text block, got {other:?}"),
        }
    }

    #[test]
    fn masking_strict_backstop_covers_tool_resource_and_json_strings() {
        use rmcp::model::{CallToolResult, ContentBlock, MetaObject, Resource};
        use serde_json::json;

        let token = ["gh", "p_", &"0".repeat(30), "2C8GjS"].concat();
        let second = ["gh", "o_", &"0".repeat(30), "2C8GjS"].concat();
        let aws = ["AK", "IA", &"Z".repeat(16)].concat();
        let stars = "*".repeat(token.len());
        let media = ContentBlock::image("YWJjZA==", "image/png");
        let mut result = CallToolResult::success(vec![
            ContentBlock::embedded_text("symforge://fixture", format!("result {token}")),
            ContentBlock::resource_link(
                Resource::new("symforge://fixture", "example")
                    .with_description(format!("example {token}")),
            ),
            media.clone(),
        ]);
        result.structured_content = Some(json!({
            "rows": [{
                "value": token.clone(),
                "AWS_ACCESS_KEY_ID": aws.clone(),
                "count": 1,
                (token.clone()): 3,
                (second): 2,
                (stars.clone()): 1,
                (aws.clone()): 4
            }]
        }));
        result.meta = Some(MetaObject(
            serde_json::from_value(json!({"custom": [token.clone(), true]})).unwrap(),
        ));

        mask_strict_tool_result(&mut result);

        assert_eq!(
            result.content[0],
            ContentBlock::embedded_text("symforge://fixture", format!("result {stars}"))
        );
        assert_eq!(
            result.content[1]
                .as_resource_link()
                .unwrap()
                .description
                .as_deref(),
            Some(format!("example {stars}").as_str())
        );
        assert_eq!(result.content[2], media);
        assert_eq!(
            result.structured_content,
            Some(json!({
                "rows": [{
                    "value": stars,
                    "AWS_ACCESS_KEY_ID": "*".repeat(20),
                    "count": 1,
                    (stars.clone()): 1,
                    (format!("{stars}#2")): 2,
                    (format!("{stars}#3")): 3,
                    ("*".repeat(20)): 4
                }]
            }))
        );
        assert_eq!(
            result.meta.as_ref().unwrap().0["custom"],
            json!([stars, true])
        );
        for (raw, expected) in [
            (json!(aws), json!("*".repeat(20))),
            (json!([aws, true]), json!(["*".repeat(20), true])),
        ] {
            result.structured_content = Some(raw);
            mask_strict_tool_result(&mut result);
            assert_eq!(result.structured_content, Some(expected));
        }
    }

    #[test]
    fn decode_error_gains_the_required_field_names_after_the_serde_text() {
        let router = SymForgeServer::tool_router();
        let serde_text = "failed to deserialize parameters: missing field `name`";
        let mut result =
            rmcp::model::CallToolResult::error(vec![rmcp::model::ContentBlock::text(serde_text)]);

        append_required_fields_hint(router.get("find_references"), &mut result);

        let text = only_text(&result);
        assert!(
            text.starts_with(serde_text),
            "serde text must stay first: {text}"
        );
        assert!(
            text.ends_with("\nRequired fields for `find_references`: name."),
            "one line naming the required fields must follow: {text}"
        );
    }

    #[test]
    fn non_decode_errors_and_unknown_tools_are_left_untouched() {
        let router = SymForgeServer::tool_router();
        let mut other = rmcp::model::CallToolResult::error(vec![rmcp::model::ContentBlock::text(
            "Error: symbol not found",
        )]);
        append_required_fields_hint(router.get("find_references"), &mut other);
        assert_eq!(only_text(&other), "Error: symbol not found");

        let mut unknown =
            rmcp::model::CallToolResult::error(vec![rmcp::model::ContentBlock::text(
                "failed to deserialize parameters: x",
            )]);
        append_required_fields_hint(router.get("no_such_tool"), &mut unknown);
        assert_eq!(only_text(&unknown), "failed to deserialize parameters: x");
    }

    #[derive(Clone)]
    struct FakeToolState {
        calls: Arc<AtomicUsize>,
        body: Arc<String>,
        read_outcome_header: Option<String>,
    }

    async fn fake_tool_handler(
        State(state): State<FakeToolState>,
        _body: axum::body::Bytes,
    ) -> (HeaderMap, String) {
        state.calls.fetch_add(1, Ordering::Relaxed);
        let mut headers = HeaderMap::new();
        if let Some(outcome) = state.read_outcome_header {
            headers.insert(
                result_status::READ_OUTCOME_HEADER,
                HeaderValue::from_str(&outcome).expect("valid fake outcome header"),
            );
        }
        (headers, state.body.as_ref().clone())
    }

    async fn spawn_fake_tool_server(
        body: &str,
    ) -> (
        String,
        tokio::sync::oneshot::Sender<()>,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        spawn_fake_tool_server_with_read_outcome_header(body, None).await
    }

    async fn spawn_fake_tool_server_with_read_outcome_header(
        body: &str,
        read_outcome_header: Option<&str>,
    ) -> (
        String,
        tokio::sync::oneshot::Sender<()>,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake daemon tool server");
        let base_url = format!("http://{}", listener.local_addr().expect("listener addr"));
        let calls = Arc::new(AtomicUsize::new(0));
        let state = FakeToolState {
            calls: Arc::clone(&calls),
            body: Arc::new(body.to_string()),
            read_outcome_header: read_outcome_header.map(str::to_string),
        };
        let app = Router::new()
            .route(
                "/v1/sessions/{session_id}/tools/{tool_name}",
                post(fake_tool_handler),
            )
            .with_state(state);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        // Join handle: callers await after shutdown so the listen socket is gone
        // before the next suite-ordered test rebinds (SO_REUSEADDR race).
        let server_task = tokio::spawn(async move {
            let shutdown = async move {
                let _ = shutdown_rx.await;
            };
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await;
        });
        (base_url, shutdown_tx, calls, server_task)
    }

    #[derive(Clone)]
    struct BlockingIndexFolderState {
        calls: Arc<AtomicUsize>,
        paths: Arc<Mutex<Vec<String>>>,
        first_entered: Arc<tokio::sync::Notify>,
        second_entered: Arc<tokio::sync::Notify>,
        release_first: Arc<tokio::sync::Notify>,
    }

    #[tokio::test]
    async fn code_mode_fences_local_fallback_reads_after_a_daemon_open() {
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let symbol = format!("probe_{}", std::process::id());
        std::fs::write(root.join("lib.rs"), format!("pub fn {symbol}() {{}}\n")).unwrap();
        let local = crate::live_index::LiveIndex::load(&root).unwrap();
        let (base_url, stop, calls, daemon) =
            spawn_fake_tool_server("Indexed 1 files, 1 symbols.").await;
        let control = tempfile::tempdir().unwrap();
        let client = crate::daemon::DaemonSessionClient::new_for_test_at(
            base_url,
            crate::daemon::project_key(&root),
            "fixture".to_owned(),
            "fixture".to_owned(),
            crate::domain::ControlStateDir::new(control.path().to_path_buf()),
        );
        let mut server = SymForgeServer::new(
            local,
            "fixture".to_owned(),
            Arc::new(Mutex::new(WatcherInfo::default())),
            Some(root.clone()),
            None,
        );
        server.daemon_client = Some(Arc::new(tokio::sync::RwLock::new(client)));
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (reader, mut writer) = tokio::io::split(client_io);
        let mut lines = BufReader::new(reader).lines();
        let initialize = async {
            let request = json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "fixture", "version": "0.1.0"}
                }
            });
            writer
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            let _ = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
                .await
                .unwrap();
        };
        let (service, ()) = tokio::join!(rmcp::serve_server(server, server_io), initialize);
        let service = service.unwrap();
        let context = rmcp::service::RequestContext::new(
            rmcp::model::RequestId::Number(2),
            service.peer().clone(),
        );
        let query = serde_json::to_string(&symbol).unwrap();
        let folder = serde_json::to_string(&root).unwrap();
        let code = format!(
            "before = len(search_symbols(query={query}))\n\
             opened = index_folder(path={folder})\n\
             after = len(search_symbols(query={query}))\n\
             {{\"before\": before, \"after\": after, \"opened\": opened.startswith(\"Indexed \")}}"
        );
        let result = surface_probe::with_connection_tools(
            Some(surface_probe::ToolAllowList::parse(
                "code_execute,index_folder,search_symbols",
            )),
            code_mode_tools::with_request_context(
                context,
                service.service().code_execute_tool(Parameters(
                    code_mode_tools::CodeExecuteInput {
                        code,
                        project: None,
                        timeout_ms: None,
                    },
                )),
            ),
        )
        .await
        .unwrap();
        writer.shutdown().await.unwrap();
        service.waiting().await.unwrap();
        let _ = stop.send(());
        daemon.await.unwrap();

        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(result.is_error, Some(false));
        let meta = result.meta.unwrap().0;
        let code_meta = &meta[code_mode_tools::CODE_EXECUTE_META_KEY];
        assert_eq!(code_meta["calls"], 3);
        assert!(
            code_meta["notes"]
                .to_string()
                .contains("fresh_run_required")
        );
    }

    async fn blocking_index_folder_handler(
        State(state): State<BlockingIndexFolderState>,
        Json(args): Json<serde_json::Value>,
    ) -> String {
        let call = state.calls.fetch_add(1, Ordering::SeqCst);
        state.paths.lock().push(
            args.get("path")
                .and_then(serde_json::Value::as_str)
                .expect("index_folder path")
                .to_string(),
        );
        if call == 0 {
            state.first_entered.notify_one();
            state.release_first.notified().await;
        } else {
            state.second_entered.notify_one();
        }
        "Indexed 0 files, 0 symbols.".to_string()
    }

    async fn spawn_blocking_index_folder_server() -> (
        String,
        tokio::sync::oneshot::Sender<()>,
        BlockingIndexFolderState,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind blocking index-folder server");
        let base_url = format!("http://{}", listener.local_addr().expect("listener addr"));
        let state = BlockingIndexFolderState {
            calls: Arc::new(AtomicUsize::new(0)),
            paths: Arc::new(Mutex::new(Vec::new())),
            first_entered: Arc::new(tokio::sync::Notify::new()),
            second_entered: Arc::new(tokio::sync::Notify::new()),
            release_first: Arc::new(tokio::sync::Notify::new()),
        };
        let app = Router::new()
            .route(
                "/v1/sessions/{session_id}/tools/index_folder",
                post(blocking_index_folder_handler),
            )
            .with_state(state.clone());
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let shutdown = async move {
                let _ = shutdown_rx.await;
            };
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await;
        });
        (base_url, shutdown_tx, state)
    }

    #[derive(Clone)]
    struct ProjectEchoState {
        requests: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        evidence_project_override: Option<String>,
        omit_evidence_for_tool: Option<String>,
        different_generation_for_tool: Option<String>,
        malformed_evidence_for_tool: Option<String>,
        incoherent_evidence_for_tool: Option<String>,
    }

    async fn project_echo_handler(
        AxumPath((_session_id, tool_name)): AxumPath<(String, String)>,
        State(state): State<ProjectEchoState>,
        Json(args): Json<serde_json::Value>,
    ) -> (HeaderMap, String) {
        state
            .requests
            .lock()
            .push((tool_name.clone(), args.clone()));
        let project = args
            .get("project")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("<daemon-home>");
        let evidence_project = state
            .evidence_project_override
            .as_deref()
            .unwrap_or(project);
        let canonical_root = format!("C:/FOREIGN_ROOT/{evidence_project}");
        let evidence = crate::protocol::result_status::ProjectEvidence {
            project_id: if state.incoherent_evidence_for_tool.as_deref() == Some(tool_name.as_str())
            {
                "project-v1-incoherent".to_string()
            } else {
                crate::daemon::project_key(std::path::Path::new(&canonical_root))
            },
            project_name: evidence_project.to_string(),
            canonical_root: Some(canonical_root),
            generation: if state.different_generation_for_tool.as_deref()
                == Some(tool_name.as_str())
            {
                8
            } else {
                7
            },
            index_state: "Ready".to_string(),
            trust: "Ready".to_string(),
            load_source: "fake-daemon".to_string(),
            index_files: 11,
            index_symbols: 13,
            stale_because: None,
            secrets_warning: None,
            pending_changes: None,
            freshness: None,
        };
        let mut headers = HeaderMap::new();
        if state.malformed_evidence_for_tool.as_deref() == Some(tool_name.as_str()) {
            headers.insert(
                crate::protocol::result_status::PROJECT_EVIDENCE_HEADER,
                HeaderValue::from_static("{"),
            );
        } else if state.omit_evidence_for_tool.as_deref() != Some(tool_name.as_str()) {
            headers.insert(
                crate::protocol::result_status::PROJECT_EVIDENCE_HEADER,
                HeaderValue::from_str(
                    &serde_json::to_string(&evidence).expect("serialize fake project evidence"),
                )
                .expect("fake project evidence is a valid header value"),
            );
        }
        // A current daemon types every answer it serves.
        headers.insert(
            crate::protocol::result_status::READ_OUTCOME_HEADER,
            HeaderValue::from_str(
                &serde_json::to_string(&crate::protocol::result_status::ReadOutcome::Found)
                    .expect("serialize read outcome"),
            )
            .expect("read outcome is a valid header value"),
        );
        let body = if tool_name == "index_folder" {
            "Indexed 0 files, 0 symbols.".to_string()
        } else {
            format!("selected-project={project}; tool={tool_name}")
        };
        (headers, body)
    }

    async fn spawn_project_echo_tool_server() -> (
        String,
        tokio::sync::oneshot::Sender<()>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        spawn_project_echo_tool_server_with_policy(None, None, None, None, None).await
    }

    /// Runs each call on `server` and returns its text with the
    /// `pending_changes` its project evidence carries.
    pub(crate) async fn call_each(
        server: SymForgeServer,
        calls: &[(&'static str, serde_json::Value)],
    ) -> Vec<(String, Option<u64>)> {
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (reader, mut writer) = tokio::io::split(client_io);
        let mut lines = BufReader::new(reader).lines();
        let initialize = async {
            let request = json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "fixture", "version": "0.1.0"}
                }
            });
            writer
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            let _ = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
                .await
                .unwrap();
        };
        let (service, ()) = tokio::join!(rmcp::serve_server(server, server_io), initialize);
        let service = service.unwrap();
        let mut answers = Vec::new();
        for (tool, arguments) in calls {
            let context = rmcp::service::RequestContext::new(
                rmcp::model::RequestId::Number(2),
                service.peer().clone(),
            );
            let request = rmcp::model::CallToolRequestParams::new(*tool)
                .with_arguments(arguments.as_object().unwrap().clone());
            let response = service
                .service()
                .dispatch_gated_tool_call(request, context)
                .await
                .unwrap();
            let rmcp::model::CallToolResponse::Complete(result) = response else {
                panic!("{tool} did not complete");
            };
            let text = result
                .content
                .iter()
                .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
                .collect::<Vec<_>>()
                .join("\n");
            let pending = result.meta.as_ref().and_then(|meta| {
                meta.0
                    .get(result_status::PROJECT_EVIDENCE_META_KEY)?
                    .get("pending_changes")?
                    .as_u64()
            });
            answers.push((text, pending));
        }
        answers
    }

    /// Every route that reads the index says so once; `status` with the same
    /// count in its evidence; answers that read nothing say nothing.
    pub(crate) async fn assert_answers_say_catching_up(server: SymForgeServer) {
        use serde_json::json;

        let calls = [
            ("explore", json!({"query": "ready"})),
            ("ask", json!({"query": "who calls ready"})),
            ("edit_plan", json!({"target": "ready"})),
            ("health", json!({})),
            ("get_symbol", json!({"path": "lib.rs", "name": "ready"})),
            ("code_execute", json!({"code": "explore(query='ready')"})),
            ("status", json!({})),
            ("context_inventory", json!({})),
            ("get_symbol", json!({"no_such_argument": 1})),
        ];
        let answers = call_each(server, &calls).await;
        for (index, ((tool, _), (text, pending))) in calls.iter().zip(&answers).enumerate() {
            let expected = usize::from(index < 7);
            assert_eq!(
                text.matches("Index catching up: 1 changed").count(),
                expected,
                "{tool}: {text}"
            );
            if *tool == "status" {
                assert_eq!(*pending, Some(1), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn index_answers_say_while_the_index_is_catching_up() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(root.join("lib.rs"), "pub fn ready() {}\n").unwrap();
        let server = SymForgeServer::new(
            crate::live_index::LiveIndex::load(&root).unwrap(),
            "fixture".to_owned(),
            Arc::new(Mutex::new(WatcherInfo::default())),
            Some(root),
            None,
        );
        let index = server.index.data_plane();
        index.mark_pending(index.current_project_generation(), ["never.rs"]);

        assert_answers_say_catching_up(server).await;
    }

    async fn spawn_project_echo_tool_server_with_evidence_project(
        evidence_project_override: Option<&str>,
    ) -> (
        String,
        tokio::sync::oneshot::Sender<()>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        spawn_project_echo_tool_server_with_policy(
            evidence_project_override,
            None,
            None,
            None,
            None,
        )
        .await
    }

    async fn spawn_project_echo_tool_server_with_policy(
        evidence_project_override: Option<&str>,
        omit_evidence_for_tool: Option<&str>,
        different_generation_for_tool: Option<&str>,
        malformed_evidence_for_tool: Option<&str>,
        incoherent_evidence_for_tool: Option<&str>,
    ) -> (
        String,
        tokio::sync::oneshot::Sender<()>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind project echo daemon tool server");
        let base_url = format!("http://{}", listener.local_addr().expect("listener addr"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                "/v1/sessions/{session_id}/tools/{tool_name}",
                post(project_echo_handler),
            )
            .with_state(ProjectEchoState {
                requests: Arc::clone(&requests),
                evidence_project_override: evidence_project_override.map(str::to_string),
                omit_evidence_for_tool: omit_evidence_for_tool.map(str::to_string),
                different_generation_for_tool: different_generation_for_tool.map(str::to_string),
                malformed_evidence_for_tool: malformed_evidence_for_tool.map(str::to_string),
                incoherent_evidence_for_tool: incoherent_evidence_for_tool.map(str::to_string),
            });
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        // Join handle: callers await after shutdown so the listen socket is gone
        // before the next suite-ordered test rebinds (SO_REUSEADDR race).
        let server_task = tokio::spawn(async move {
            let shutdown = async move {
                let _ = shutdown_rx.await;
            };
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await;
        });
        (base_url, shutdown_tx, requests, server_task)
    }

    #[derive(Clone)]
    struct FailingAskThenEchoState {
        requests: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        ask_entered: Arc<tokio::sync::Notify>,
        release_ask: Arc<tokio::sync::Notify>,
    }

    async fn failing_ask_then_echo_handler(
        AxumPath((_session_id, tool_name)): AxumPath<(String, String)>,
        State(state): State<FailingAskThenEchoState>,
        Json(args): Json<serde_json::Value>,
    ) -> Result<String, StatusCode> {
        state
            .requests
            .lock()
            .push((tool_name.clone(), args.clone()));
        if tool_name == "ask" {
            state.ask_entered.notify_one();
            state.release_ask.notified().await;
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }

        let project = args
            .get("project")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("<daemon-active>");
        Ok(format!("selected-project={project}; tool={tool_name}"))
    }

    async fn spawn_failing_ask_then_echo_server() -> (
        String,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
        FailingAskThenEchoState,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind failing ask daemon tool server");
        let base_url = format!("http://{}", listener.local_addr().expect("listener addr"));
        let state = FailingAskThenEchoState {
            requests: Arc::new(Mutex::new(Vec::new())),
            ask_entered: Arc::new(tokio::sync::Notify::new()),
            release_ask: Arc::new(tokio::sync::Notify::new()),
        };
        let app = Router::new()
            .route(
                "/v1/sessions/{session_id}/tools/{tool_name}",
                post(failing_ask_then_echo_handler),
            )
            .with_state(state.clone());
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let shutdown = async move {
                let _ = shutdown_rx.await;
            };
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await;
        });
        (base_url, shutdown_tx, task, state)
    }

    #[tokio::test]
    async fn daemon_proxy_resolves_index_folder_path_once_before_dispatch_and_mirroring() {
        let cwd = std::env::current_dir().expect("test current directory");
        let target = tempfile::Builder::new()
            .prefix("symforge-index-folder-relative-")
            .tempdir_in(&cwd)
            .expect("relative index target under the adapter cwd");
        let relative = target
            .path()
            .strip_prefix(&cwd)
            .expect("temp target is beneath adapter cwd")
            .to_string_lossy()
            .into_owned();
        assert!(
            std::path::Path::new(&relative).is_relative(),
            "fixture must exercise a relative caller spelling: {relative}"
        );

        let (base_url, shutdown, requests, server_task) = spawn_project_echo_tool_server().await;
        let client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let client_state = client.clone();
        let server = SymForgeServer::new_daemon_proxy(client);

        let result = server
            .index_folder(Parameters(crate::protocol::tools::IndexFolderInput {
                path: relative,
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(result.starts_with("Indexed 0 files"), "{result}");

        let expected = target.path().canonicalize().expect("canonical test target");
        {
            let captured = requests.lock();
            assert_eq!(captured.len(), 1);
            assert_eq!(captured[0].0, "index_folder");
            let forwarded = captured[0]
                .1
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(std::path::PathBuf::from)
                .expect("index_folder forwards a path string");
            assert!(
                forwarded.is_absolute(),
                "the daemon must never resolve the caller's relative spelling: {}",
                forwarded.display()
            );
            assert_eq!(forwarded, expected);
            assert_eq!(
                client_state.activated_root().as_deref(),
                Some(expected.as_path()),
                "the adapter ACTIVE mirror must record the exact root sent to the daemon"
            );
        }

        let missing = target.path().join("missing-project");
        let missing_relative = missing
            .strip_prefix(&cwd)
            .expect("missing target is beneath adapter cwd")
            .to_string_lossy()
            .into_owned();
        assert!(!missing.try_exists().expect("observe missing fixture"));
        let refused = server
            .index_folder(Parameters(crate::protocol::tools::IndexFolderInput {
                path: missing_relative,
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(refused.starts_with("Path does not exist:"), "{refused}");
        assert_eq!(
            requests.lock().len(),
            1,
            "an unresolved relative path must fail before any daemon request"
        );
        assert_eq!(
            client_state.activated_root().as_deref(),
            Some(expected.as_path()),
            "a failed preflight must preserve the prior ACTIVE mirror"
        );

        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_index_folder_serializes_response_and_active_mirror_order() {
        let first_root = tempfile::TempDir::new().expect("first index root");
        let second_root = tempfile::TempDir::new().expect("second index root");
        let first_root = first_root
            .path()
            .canonicalize()
            .expect("canonical first root");
        let second_root = second_root
            .path()
            .canonicalize()
            .expect("canonical second root");
        let (base_url, shutdown, fake) = spawn_blocking_index_folder_server().await;
        let client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let client_state = client.clone();
        let server = SymForgeServer::new_daemon_proxy(client);

        let first = tokio::spawn({
            let server = server.clone();
            let path = first_root.to_string_lossy().into_owned();
            async move {
                server
                    .index_folder(Parameters(crate::protocol::tools::IndexFolderInput {
                        path,
                        idempotency_key: None,
                        add: None,
                        allow_protected_root: None,
                    }))
                    .await
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            fake.first_entered.notified(),
        )
        .await
        .expect("first daemon request entered");

        // Queue a daemon-client writer behind the in-flight proxy read. Once
        // the HTTP response is released, Tokio's fair RwLock gives the queued
        // writer priority, deterministically holding the first index call in
        // the response-to-mirror gap.
        let writer_started = Arc::new(tokio::sync::Notify::new());
        let writer_acquired = Arc::new(tokio::sync::Notify::new());
        let release_writer = Arc::new(tokio::sync::Notify::new());
        let writer = tokio::spawn({
            let slot = server.daemon_client_slot().expect("daemon client slot");
            let writer_started = Arc::clone(&writer_started);
            let writer_acquired = Arc::clone(&writer_acquired);
            let release_writer = Arc::clone(&release_writer);
            async move {
                writer_started.notify_one();
                let _guard = slot.write().await;
                writer_acquired.notify_one();
                release_writer.notified().await;
            }
        });
        writer_started.notified().await;
        tokio::task::yield_now().await;
        fake.release_first.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            writer_acquired.notified(),
        )
        .await
        .expect("queued writer acquired after the proxy response");
        assert!(
            client_state.activation_lane().try_lock().is_err(),
            "the activation lane must remain held until the ACTIVE mirror write completes"
        );

        let second = tokio::spawn({
            let server = server.clone();
            let path = second_root.to_string_lossy().into_owned();
            async move {
                server
                    .index_folder(Parameters(crate::protocol::tools::IndexFolderInput {
                        path,
                        idempotency_key: None,
                        add: None,
                        allow_protected_root: None,
                    }))
                    .await
            }
        });
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                fake.second_entered.notified(),
            )
            .await
            .is_err(),
            "the second default open must not reach the daemon while the first mirror is pending"
        );

        release_writer.notify_one();
        writer.await.expect("writer task");
        let first_result = first.await.expect("first index task");
        assert!(
            first_result.starts_with("Indexed 0 files"),
            "{first_result}"
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            fake.second_entered.notified(),
        )
        .await
        .expect("second daemon request entered after the first mirror");
        let second_result = second.await.expect("second index task");
        assert!(
            second_result.starts_with("Indexed 0 files"),
            "{second_result}"
        );

        assert_eq!(
            fake.paths.lock().as_slice(),
            &[
                first_root.to_string_lossy().into_owned(),
                second_root.to_string_lossy().into_owned(),
            ]
        );
        assert_eq!(
            client_state.activated_root().as_deref(),
            Some(second_root.as_path()),
            "daemon and adapter ACTIVE order must match completed call order"
        );
        let _ = shutdown.send(());
    }

    #[tokio::test]
    async fn daemon_proxy_ask_routes_the_whole_query_after_the_local_no_echo_guard() {
        let (base_url, shutdown, requests, server_task) = spawn_project_echo_tool_server().await;
        let client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(client);

        let explicit = server
            .ask(Parameters(crate::protocol::tools::SmartQueryInput {
                project: Some("foreign-project".to_string()),
                query: "which tool should I use for impact analysis?".to_string(),
                max_tokens: None,
            }))
            .await;
        assert_eq!(
            explicit, "selected-project=foreign-project; tool=ask",
            "the selected daemon project must own ask route classification"
        );

        let implicit = server
            .ask(Parameters(crate::protocol::tools::SmartQueryInput {
                project: None,
                query: "which tool should I use for code search?".to_string(),
                max_tokens: None,
            }))
            .await;
        assert_eq!(
            implicit, "selected-project=<daemon-home>; tool=ask",
            "an omitted selector must still proxy the whole ask request"
        );

        let canary = ["runtime", "-", "ask", "-", "canary"].concat();
        let rejected = server
            .ask(Parameters(crate::protocol::tools::SmartQueryInput {
                project: Some("foreign-project".to_string()),
                query: format!("token={canary}"),
                max_tokens: None,
            }))
            .await;
        assert!(rejected.contains("sensitive query rejected"), "{rejected}");
        assert!(!rejected.contains(&canary), "sensitive input must not echo");

        {
            let captured = requests.lock();
            assert_eq!(
                captured.len(),
                2,
                "the safety guard must reject before the daemon hop"
            );
            assert!(captured.iter().all(|(tool, _)| tool == "ask"));
            assert_eq!(captured[0].1["project"], "foreign-project");
            assert!(captured[1].1["project"].is_null());
        }
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_proxy_ask_fallback_keeps_explicit_home_for_nested_route() {
        let home = tempfile::TempDir::new().expect("HOME project root");
        let sibling = tempfile::TempDir::new().expect("sibling project root");
        let home = home.path().canonicalize().expect("canonical HOME root");
        let sibling = sibling
            .path()
            .canonicalize()
            .expect("canonical sibling root");
        let home_id = crate::daemon::project_key(&home);
        let sibling_id = crate::daemon::project_key(&sibling);
        let (base_url, shutdown, daemon_task, fake) = spawn_failing_ask_then_echo_server().await;
        let client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            home_id.clone(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        client.record_opened_root(home.clone());
        client.record_opened_root(sibling.clone());
        client.record_active_root(sibling);
        let server = SymForgeServer::new_daemon_proxy(client);
        *server.repo_root.write() = Some(home);
        {
            let mut degraded = server.daemon_degraded.lock();
            degraded.degraded = true;
            degraded.last_reconnect_attempt = Some(std::time::Instant::now());
        }

        let ask = tokio::spawn({
            let server = server.clone();
            let home_id = home_id.clone();
            async move {
                server
                    .ask(Parameters(crate::protocol::tools::SmartQueryInput {
                        project: Some(home_id),
                        query: "find symbol ask_fallback_target".to_string(),
                        max_tokens: None,
                    }))
                    .await
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            fake.ask_entered.notified(),
        )
        .await
        .expect("outer ask reached daemon");
        fake.release_ask.notify_one();
        let result = ask.await.expect("ask task");

        assert!(
            result.contains(&format!("selected-project={home_id}; tool=search_symbols")),
            "the nested route must stay pinned to the HOME used for fallback: {result}"
        );
        assert!(
            !result.contains(&format!("selected-project={sibling_id}")),
            "the nested route must not inherit daemon ACTIVE: {result}"
        );
        {
            let requests = fake.requests.lock();
            assert_eq!(requests.len(), 2, "outer ask plus one nested route");
            assert_eq!(requests[0].0, "ask");
            assert_eq!(requests[0].1["project"], home_id);
            assert_eq!(requests[1].0, "search_symbols");
            assert_eq!(requests[1].1["project"], home_id);
        }

        let _ = shutdown.send(());
        tokio::time::timeout(std::time::Duration::from_secs(1), daemon_task)
            .await
            .expect("fake daemon shutdown")
            .expect("fake daemon task");
    }

    #[tokio::test]
    async fn daemon_proxy_ask_fallback_pins_omitted_home_across_active_retarget() {
        let home = tempfile::TempDir::new().expect("HOME project root");
        let sibling = tempfile::TempDir::new().expect("sibling project root");
        let home = home.path().canonicalize().expect("canonical HOME root");
        let sibling = sibling
            .path()
            .canonicalize()
            .expect("canonical sibling root");
        let home_id = crate::daemon::project_key(&home);
        let sibling_id = crate::daemon::project_key(&sibling);
        let (base_url, shutdown, daemon_task, fake) = spawn_failing_ask_then_echo_server().await;
        let client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            home_id.clone(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        client.record_opened_root(home.clone());
        client.record_opened_root(sibling.clone());
        client.record_active_root(home.clone());
        let client_state = client.clone();
        let server = SymForgeServer::new_daemon_proxy(client);
        *server.repo_root.write() = Some(home);
        {
            let mut degraded = server.daemon_degraded.lock();
            degraded.degraded = true;
            degraded.last_reconnect_attempt = Some(std::time::Instant::now());
        }

        let ask = tokio::spawn({
            let server = server.clone();
            async move {
                server
                    .ask(Parameters(crate::protocol::tools::SmartQueryInput {
                        project: None,
                        query: "find symbol ask_fallback_target".to_string(),
                        max_tokens: None,
                    }))
                    .await
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            fake.ask_entered.notified(),
        )
        .await
        .expect("outer ask reached daemon after snapshotting HOME");
        client_state.record_active_root(sibling);
        fake.release_ask.notify_one();
        let result = ask.await.expect("ask task");

        assert!(
            result.contains(&format!("selected-project={home_id}; tool=search_symbols")),
            "the nested route must stay pinned to the snapshotted HOME: {result}"
        );
        assert!(
            !result.contains(&format!("selected-project={sibling_id}")),
            "the nested route must not inherit the concurrently activated sibling: {result}"
        );
        {
            let requests = fake.requests.lock();
            assert_eq!(requests.len(), 2, "outer ask plus one nested route");
            assert_eq!(requests[0].0, "ask");
            assert_eq!(requests[0].1["project"], home_id);
            assert_eq!(requests[1].0, "search_symbols");
            assert_eq!(requests[1].1["project"], home_id);
        }

        let _ = shutdown.send(());
        tokio::time::timeout(std::time::Duration::from_secs(1), daemon_task)
            .await
            .expect("fake daemon shutdown")
            .expect("fake daemon task");
    }

    async fn spawn_truncated_project_evidence_server(
        evidence: crate::protocol::result_status::ProjectEvidence,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind truncated daemon tool server");
        let base_url = format!("http://{}", listener.local_addr().expect("listener addr"));
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept daemon tool call");
            let mut request_prefix = [0u8; 4096];
            let _ = socket
                .read(&mut request_prefix)
                .await
                .expect("read daemon request prefix");
            let receipt = serde_json::to_string(&evidence).expect("serialize project evidence");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\n{}: {}\r\n\
                 content-length: 256\r\nconnection: close\r\n\r\npartial-body",
                crate::protocol::result_status::PROJECT_EVIDENCE_HEADER,
                receipt
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write deliberately truncated daemon response");
            socket.shutdown().await.expect("close truncated response");
        });
        (base_url, task)
    }

    #[tokio::test]
    async fn daemon_receipt_is_not_recorded_before_body_is_observed() {
        let target_evidence = crate::protocol::result_status::ProjectEvidence {
            project_id: "foreign-project-id".to_string(),
            project_name: "foreign-project".to_string(),
            canonical_root: Some("C:/FOREIGN_ROOT/foreign-project".to_string()),
            generation: 7,
            index_state: "Ready".to_string(),
            trust: "Ready".to_string(),
            load_source: "truncated-daemon".to_string(),
            index_files: 11,
            index_symbols: 13,
            stale_because: None,
            secrets_warning: None,
            pending_changes: None,
            freshness: None,
        };
        let (base_url, server_task) =
            spawn_truncated_project_evidence_server(target_evidence).await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let home_evidence = crate::protocol::result_status::ProjectEvidence {
            project_id: "home-project-id".to_string(),
            project_name: "home-project".to_string(),
            canonical_root: Some("C:/HOME_ROOT/home-project".to_string()),
            generation: 3,
            index_state: "Ready".to_string(),
            trust: "Ready".to_string(),
            load_source: "home-seed".to_string(),
            index_files: 5,
            index_symbols: 8,
            stale_because: None,
            secrets_warning: None,
            pending_changes: None,
            freshness: None,
        };

        crate::protocol::result_status::with_project_evidence_scope(Some(home_evidence), async {
            // The facade clears HOME immediately before a foreign daemon hop.
            crate::protocol::result_status::clear_project_evidence();
            daemon_client
                .call_tool_value("find_references", serde_json::json!({}))
                .await
                .expect_err("a truncated response body must fail observation");
            assert!(
                crate::protocol::result_status::current_project_evidence().is_none(),
                "a receipt is not trustworthy until its response body is fully observed"
            );
        })
        .await;
        server_task.await.expect("truncated daemon server task");
    }

    #[tokio::test]
    async fn daemon_proxy_success_without_receipt_does_not_reuse_home_evidence() {
        // Isolation: seed coherent HOME evidence (project_id == project_key(root))
        // so a missed clear-at-hop cannot hide behind validate()'s incoherence
        // reject. Use a private control-state dir via new_for_test_at so this
        // case never shares the process-global OnceLock placement with sibling
        // daemon tests. Await the fake server JoinHandle after shutdown so the
        // listen socket is gone before the next suite-ordered test rebinds.
        let control_home = tempfile::TempDir::new().expect("isolated control-state home");
        let control_state = crate::domain::ControlStateDir::new(control_home.path().to_path_buf());
        let (base_url, shutdown, calls, server_task) =
            spawn_fake_tool_server("daemon-read-without-receipt").await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test_at(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
            control_state,
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let home_root = tempfile::TempDir::new().expect("coherent home root");
        let home_root_path = home_root.path().to_path_buf();
        let home_id = crate::daemon::project_key(&home_root_path);
        let home_canon = crate::daemon::normalized_path_string(&home_root_path);
        let home_evidence = crate::protocol::result_status::ProjectEvidence {
            project_id: home_id,
            project_name: "home-project".to_string(),
            canonical_root: Some(home_canon),
            generation: 3,
            index_state: "Ready".to_string(),
            trust: "Ready".to_string(),
            load_source: "home-seed".to_string(),
            index_files: 5,
            index_symbols: 8,
            stale_because: None,
            secrets_warning: None,
            pending_changes: None,
            freshness: None,
        };

        crate::protocol::result_status::with_project_evidence_scope(Some(home_evidence), async {
            let body = server
                .proxy_tool_call("find_references", &serde_json::json!({ "name": "cfg_if" }))
                .await;
            assert_eq!(body.as_deref(), Some("daemon-read-without-receipt"));
            let leftover = crate::protocol::result_status::current_project_evidence();
            assert!(
                leftover.is_none(),
                "a successful proxy response without a daemon receipt must not reuse HOME; leftover={leftover:?}"
            );
        })
        .await;
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let _ = shutdown.send(());
        server_task.await.expect("fake tool server task");
        drop((control_home, home_root));
    }

    #[tokio::test]
    async fn daemon_proxy_facade_calls_fail_closed_on_missing_or_malformed_outcome_header() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        ); // these tests exercise the granular tools
        for (header, body) in [
            (
                None,
                "Error: this source file begins with an error-like line",
            ),
            (
                Some("{"),
                "Index is loading... this is source text, not daemon status",
            ),
            (None, "No matches found for query `Error: missing file`"),
        ] {
            let control_home = tempfile::TempDir::new().expect("isolated control-state home");
            let control_state =
                crate::domain::ControlStateDir::new(control_home.path().to_path_buf());
            let (base_url, shutdown, calls, server_task) =
                spawn_fake_tool_server_with_read_outcome_header(body, header).await;
            let daemon_client = crate::daemon::DaemonSessionClient::new_for_test_at(
                base_url,
                "home-project-id".to_string(),
                "session-id".to_string(),
                "home-project".to_string(),
                control_state,
            );
            let server = SymForgeServer::new_daemon_proxy(daemon_client);

            let result = server
                .get_file_content_tool(Parameters(
                    serde_json::from_value(serde_json::json!({ "path": "notes/error.txt" }))
                        .expect("file content input"),
                ))
                .await
                .expect("get_file_content tool result");
            assert_eq!(only_text(&result), body);
            assert_eq!(result.is_error, Some(true));
            assert_eq!(
                result_status::observed_outcome_class(result.meta.as_ref()),
                Some(result_status::OutcomeClass::InternalFailure)
            );

            let (facade_body, facade_class) = server
                .facade_step(
                    "get_file_content",
                    serde_json::json!({ "path": "notes/error.txt" }),
                )
                .await;
            assert_eq!(facade_body, body);
            assert_eq!(facade_class, result_status::OutcomeClass::InternalFailure);

            let uri = "symforge://file/content?path=notes%2Ferror.txt";
            let resource_error = server
                .read_resource_uri(uri)
                .await
                .expect_err("typed read without a valid outcome must fail closed");
            assert_eq!(resource_error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
            assert_eq!(resource_error.message, body);
            assert_eq!(
                resource_error.data,
                Some(serde_json::json!({
                    "uri": uri,
                    "reason": "index_unavailable",
                    "retryable": false,
                }))
            );

            for tool in crate::stel::planner::FacadeStepTool::ALL {
                let tool = tool.as_str();
                let (proxied_body, outcome) = result_status::with_read_outcome_scope(
                    server.proxy_tool_call(tool, &serde_json::json!({})),
                )
                .await;
                assert_eq!(proxied_body.as_deref(), Some(body), "{tool}");
                assert_eq!(
                    outcome.map(result_status::ReadOutcome::class),
                    Some(result_status::OutcomeClass::InternalFailure),
                    "{tool} must not classify source text when its typed header is absent or malformed"
                );
            }

            let (checkpoint_body, checkpoint_outcome) = result_status::with_read_outcome_scope(
                server.proxy_tool_call("checkpoint_now", &serde_json::json!({})),
            )
            .await;
            assert_eq!(checkpoint_body.as_deref(), Some(body));
            assert_eq!(
                checkpoint_outcome.map(result_status::ReadOutcome::class),
                Some(result_status::OutcomeClass::InternalFailure)
            );

            assert_eq!(
                calls.load(Ordering::Relaxed),
                4 + crate::stel::planner::FacadeStepTool::ALL.len(),
            );
            let _ = shutdown.send(());
            server_task.await.expect("fake daemon tool server task");
            drop(control_home);
        }
    }

    #[tokio::test]
    async fn daemon_proxy_rejects_mismatched_or_set_valued_project_evidence() {
        let (base_url, shutdown, requests, server_task) =
            spawn_project_echo_tool_server_with_evidence_project(Some("home-project")).await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let home_evidence = crate::protocol::result_status::ProjectEvidence {
            project_id: "home-project-id".to_string(),
            project_name: "home-project".to_string(),
            canonical_root: Some("C:/HOME".to_string()),
            generation: 3,
            index_state: "Ready".to_string(),
            trust: "Ready".to_string(),
            load_source: "home-seed".to_string(),
            index_files: 5,
            index_symbols: 8,
            stale_because: None,
            secrets_warning: None,
            pending_changes: None,
            freshness: None,
        };
        let cases = [
            serde_json::json!({
                "path": "src/lib.rs",
                "project": "foreign-project",
            }),
            serde_json::json!({
                "query": "thing",
                "projects": ["foreign-project", "other-project"],
            }),
            serde_json::json!({
                "query": "thing",
                "project": 7,
            }),
            serde_json::json!({
                "query": "thing",
                "projects": [],
            }),
            serde_json::json!({
                "query": "thing",
                "projects": [""],
            }),
            serde_json::json!({
                "query": "thing",
                "projects": "foreign-project",
            }),
        ];

        for params in cases {
            let (body, evidence, meta) =
                crate::protocol::result_status::with_project_evidence_scope(
                    Some(home_evidence.clone()),
                    async {
                        let body = server
                            .proxy_tool_call("search_text", &params)
                            .await
                            .expect("fake daemon response");
                        let evidence = crate::protocol::result_status::current_project_evidence();
                        let mut meta = None;
                        crate::protocol::result_status::attach_project_evidence_meta(&mut meta);
                        (body, evidence, meta)
                    },
                )
                .await;
            assert!(body.contains("tool=search_text"), "fake body: {body}");
            assert!(
                evidence.is_none(),
                "a scalar mismatch or set-valued result cannot carry one project receipt"
            );
            let meta = serde_json::to_value(meta).expect("serialize project evidence metadata");
            assert_eq!(
                meta["symforge/project_evidence"],
                serde_json::json!({
                    "bound": false,
                    "reason": "project_evidence_unavailable",
                }),
                "the public seam must disclose unavailable evidence exactly: {meta}"
            );
        }
        assert_eq!(requests.lock().len(), 6);
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_proxy_binds_an_omitted_selector_to_the_active_project() {
        let (base_url, shutdown, requests, server_task) =
            spawn_project_echo_tool_server_with_evidence_project(Some("home-project")).await;
        let active = tempfile::TempDir::new().expect("active sibling root");
        let client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        client.record_opened_root(active.path().to_path_buf());
        client.record_active_root(active.path().to_path_buf());
        let expected_active_id = client.active_project_id();
        assert_ne!(expected_active_id, client.project_id());
        let server = SymForgeServer::new_daemon_proxy(client);

        let (body, evidence, meta) =
            crate::protocol::result_status::with_project_evidence_scope(None, async {
                let body = server
                    .proxy_tool_call(
                        "replace_symbol_body",
                        &serde_json::json!({
                            "path": "src/lib.rs",
                            "name": "thing",
                            "body": "fn thing() {}",
                            "project": null,
                        }),
                    )
                    .await
                    .expect("fake daemon response");
                let evidence = crate::protocol::result_status::current_project_evidence();
                let mut meta = None;
                crate::protocol::result_status::attach_project_evidence_meta(&mut meta);
                (body, evidence, meta)
            })
            .await;

        assert!(
            body.contains("tool=replace_symbol_body"),
            "fake body: {body}"
        );
        assert!(
            evidence.is_none(),
            "an omitted selector must accept only the ACTIVE project's canonical receipt"
        );
        let meta = serde_json::to_value(meta).expect("serialize project evidence metadata");
        assert_eq!(
            meta["symforge/project_evidence"],
            serde_json::json!({
                "bound": false,
                "reason": "project_evidence_unavailable",
            })
        );
        {
            let captured = requests.lock();
            assert_eq!(captured.len(), 1);
            assert_eq!(
                captured[0].1["project"], expected_active_id,
                "the omitted edit must be pinned to the ACTIVE snapshot before dispatch"
            );
        }

        for tool_name in [
            "inspect_match",
            "checkpoint_now",
            "detect_impact",
            "conventions",
            "health",
            "health_compact",
            "status",
            "context_inventory",
            "symforge_retrieve",
        ] {
            let body = server
                .proxy_tool_call(tool_name, &serde_json::json!({}))
                .await
                .expect("fake daemon response");
            assert!(body.contains(&format!("tool={tool_name}")), "{body}");
        }
        {
            let requests = requests.lock();
            assert_eq!(requests.len(), 10);
            for (tool_name, args) in requests.iter().skip(1) {
                assert_eq!(
                    args[crate::daemon::PRIVATE_PROJECT_ROUTE_PIN],
                    expected_active_id,
                    "selector-less {tool_name} must carry the canonical ACTIVE snapshot"
                );
                assert!(
                    args.get("project").is_none(),
                    "the private route pin must not widen the public {tool_name} schema"
                );
            }
        }
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn call_scope_does_not_seed_home_evidence_for_omitted_active_sibling_requests() {
        let active = tempfile::TempDir::new().expect("active sibling root");
        let client = crate::daemon::DaemonSessionClient::new_for_test(
            "http://127.0.0.1:1".to_string(),
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        client.record_opened_root(active.path().to_path_buf());
        client.record_active_root(active.path().to_path_buf());
        let server = SymForgeServer::new_daemon_proxy(client);
        let omitted = serde_json::json!({"query": "invalid early request"})
            .as_object()
            .expect("arguments object")
            .clone();
        assert!(
            server
                .initial_project_evidence_for_call(Some(&omitted))
                .await
                .is_none(),
            "an omitted selector targets ACTIVE, so an active sibling cannot inherit HOME evidence"
        );
    }

    #[tokio::test]
    async fn daemon_proxy_rejects_a_coherent_receipt_for_an_unresolved_selector() {
        let (base_url, shutdown, requests, server_task) = spawn_project_echo_tool_server().await;
        let active = tempfile::TempDir::new().expect("active sibling root");
        let client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        client.record_opened_root(active.path().to_path_buf());
        client.record_active_root(active.path().to_path_buf());
        let server = SymForgeServer::new_daemon_proxy(client);

        crate::protocol::result_status::with_project_evidence_scope(None, async {
            let body = server
                .proxy_tool_call(
                    "search_text",
                    &serde_json::json!({
                        "query": "thing",
                        "project": "not-an-open-project",
                    }),
                )
                .await
                .expect("fake daemon response");
            assert!(body.contains("selected-project=not-an-open-project"));
            assert!(
                crate::protocol::result_status::current_project_evidence().is_none(),
                "a syntactically coherent receipt cannot authorize an unresolved selector"
            );
        })
        .await;
        assert_eq!(requests.lock().len(), 1);
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_proxy_never_falls_back_to_home_for_an_active_sibling() {
        let active = tempfile::TempDir::new().expect("active sibling root");
        let client = crate::daemon::DaemonSessionClient::new_for_test(
            "http://127.0.0.1:1".to_string(),
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        client.record_opened_root(active.path().to_path_buf());
        client.record_active_root(active.path().to_path_buf());
        assert!(!client.active_project_is_home());
        let server = SymForgeServer::new_daemon_proxy(client);
        {
            let mut degraded = server.daemon_degraded.lock();
            degraded.degraded = true;
            degraded.last_reconnect_attempt = Some(std::time::Instant::now());
        }

        let (result, evidence) = crate::protocol::result_status::with_project_evidence_scope(
            server.local_project_evidence(),
            async {
                let result = server
                    .proxy_tool_call(
                        "search_text",
                        &serde_json::json!({"query": "active sibling marker"}),
                    )
                    .await;
                let evidence = crate::protocol::result_status::current_project_evidence();
                (result, evidence)
            },
        )
        .await;
        let refusal = result.expect(
            "an unqualified ACTIVE-sibling call must refuse instead of falling back to HOME",
        );
        assert!(
            refusal.starts_with("Error: project_routing:")
                && refusal.contains("ACTIVE daemon project"),
            "unexpected active-project fallback refusal: {refusal}"
        );
        assert!(
            evidence.is_none(),
            "a failed ACTIVE-sibling route must never retain HOME evidence"
        );
    }

    /// Feature 032 (F3): repeat runs accumulate only on a lane an entry point
    /// positively DECLARED single-client. Every constructor therefore leaves
    /// the lane shared/inert; only [`SymForgeServer::with_stdio_transport_lane`]
    /// moves it, and only the two stdio entry points in `src/cli/entry.rs`
    /// call that. A new transport that forgets to declare itself gets no
    /// notice rather than one shared accumulating bucket.
    #[test]
    fn constructed_servers_default_to_an_inert_transport_lane() {
        let local = make_local_server(None);
        assert_eq!(
            local.transport_lane,
            repeat::TransportLane::Shared,
            "new_with_state_placement must leave the lane inert"
        );
        assert_eq!(
            local.clone().transport_lane,
            repeat::TransportLane::Shared,
            "a clone (the HTTP factory clones per request) inherits the lane"
        );

        let proxy =
            SymForgeServer::new_daemon_proxy(crate::daemon::DaemonSessionClient::new_for_test(
                "http://127.0.0.1:1".to_string(),
                "project-id".to_string(),
                "session-id".to_string(),
                "project-name".to_string(),
            ));
        assert_eq!(
            proxy.transport_lane,
            repeat::TransportLane::Shared,
            "new_daemon_proxy_with_state_placement must leave the lane inert"
        );

        // Positive control: the declaration is what moves it, and it survives
        // the clone the transports take.
        let declared = local.with_stdio_transport_lane();
        assert_eq!(declared.transport_lane, repeat::TransportLane::Stdio);
        assert_eq!(
            declared.clone().transport_lane,
            repeat::TransportLane::Stdio
        );
    }

    /// Feature 032 (F2): seed one repeat run at count 2 on `server`, as the
    /// seam would after two identical eligible serves, and return its key.
    fn seed_repeat_run(server: &SymForgeServer) -> repeat::RepeatKey {
        let args: rmcp::model::JsonObject =
            serde_json::from_value(serde_json::json!({ "query": "anchor" })).expect("object");
        let epoch = server.repeat_tracker.lock().epoch();
        let key = repeat::RepeatKey::observe(
            repeat::LaneWitness::assume(repeat::SessionDiscriminator::Stdio),
            epoch,
            "search_symbols",
            Some(&args),
        )
        .expect("an eligible stdio call keys the tracker");
        let evidence = result_status::ProjectEvidence {
            project_id: "project-v1-seed".to_string(),
            project_name: "seed".to_string(),
            canonical_root: Some("C:/seed".to_string()),
            generation: 1,
            index_state: "Ready".to_string(),
            trust: "Ready".to_string(),
            load_source: "memory".to_string(),
            index_files: 1,
            index_symbols: 1,
            stale_because: None,
            secrets_warning: None,
            pending_changes: None,
            freshness: None,
        };
        let observed = || {
            repeat::ServeObservation::observed_for_test(repeat::ObservedServe::for_test(
                evidence.clone(),
                &[rmcp::model::ContentBlock::text("body")],
            ))
        };
        let mut tracker = server.repeat_tracker.lock();
        assert!(tracker.record_serve(key.clone(), observed()).is_none());
        assert!(tracker.record_serve(key.clone(), observed()).is_none());
        assert_eq!(tracker.len(), 1, "one run seeded at count 2");
        key
    }

    #[tokio::test]
    async fn daemon_degraded_clears_on_next_success() {
        let (base_url, shutdown, calls, server_task) = spawn_fake_tool_server("daemon-ok").await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "project-id".to_string(),
            "session-id".to_string(),
            "project-name".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        server.daemon_degraded.lock().degraded = true;
        // Feature 032 (F2): runs accumulated while degraded (locally served)
        // must not survive the switch back to daemon-served responses.
        let _seeded = seed_repeat_run(&server);

        let result = server
            .proxy_tool_call("health", &serde_json::json!({}))
            .await;
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");

        assert_eq!(result.as_deref(), Some("daemon-ok"));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "degraded proxy should still probe the daemon once"
        );
        assert!(
            !server.daemon_degraded.lock().degraded,
            "successful proxy call should clear daemon_degraded"
        );
        assert!(
            server.repeat_tracker.lock().is_empty(),
            "the degraded -> daemon-served transition must clear every repeat run"
        );
    }

    /// Feature 032 (F2): the FIRST daemon failure of a healthy adapter flips
    /// serving from the daemon to a local fallback (or a replacement daemon).
    /// Runs observed against the dead daemon's index must not survive it: a
    /// replacement can return evidence byte-equal to the dead daemon's
    /// (generation is a per-process counter).
    #[tokio::test]
    async fn daemon_failure_transition_clears_repeat_runs() {
        // No listener on port 1: the probe fails fast, the reconnect fails
        // (auto-spawn disabled in tests), and the call falls back locally.
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            "http://127.0.0.1:1".to_string(),
            "project-id".to_string(),
            "session-id".to_string(),
            "project-name".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        assert!(!server.daemon_degraded.lock().degraded, "starts healthy");
        let _seeded = seed_repeat_run(&server);

        let result = server
            .proxy_tool_call("health", &serde_json::json!({}))
            .await;

        assert!(result.is_none(), "the failed daemon falls back locally");
        assert!(server.daemon_degraded.lock().degraded);
        assert!(
            server.repeat_tracker.lock().is_empty(),
            "the daemon-served -> locally-served transition must clear every repeat run"
        );
    }

    /// Sticky-degraded fix: inside the reconnect cooldown a degraded client
    /// serves the local fallback WITHOUT a reconnect attempt (no storm);
    /// observable via the untouched attempt marker.
    #[tokio::test]
    async fn degraded_dead_endpoint_respects_reconnect_cooldown() {
        // No listener on port 1: the probe fails fast with a connect error.
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            "http://127.0.0.1:1".to_string(),
            "project-id".to_string(),
            "session-id".to_string(),
            "project-name".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let attempt = std::time::Instant::now();
        {
            let mut state = server.daemon_degraded.lock();
            state.degraded = true;
            state.last_reconnect_attempt = Some(attempt);
        }

        let result = server
            .proxy_tool_call("health", &serde_json::json!({}))
            .await;

        assert!(result.is_none(), "cooldown must serve the local fallback");
        let state = server.daemon_degraded.lock();
        assert!(state.degraded, "failed probe keeps the degraded state");
        assert_eq!(
            state.last_reconnect_attempt,
            Some(attempt),
            "cooldown must suppress the reconnect attempt (no storm)"
        );
        assert_eq!(
            state.last_endpoint.as_deref(),
            Some("http://127.0.0.1:1"),
            "the failed endpoint must be recorded for health"
        );
    }

    /// Sticky-degraded fix: PAST the cooldown a degraded client MUST attempt
    /// bounded rediscovery (reconnect) instead of probing the dead endpoint
    /// forever. Here the replacement is absent (auto-spawn disabled in
    /// tests), so the attempt fails — but it must be ATTEMPTED, which the
    /// bumped attempt marker proves.
    #[tokio::test]
    async fn degraded_dead_endpoint_rediscovers_after_cooldown() {
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            "http://127.0.0.1:1".to_string(),
            "project-id".to_string(),
            "session-id".to_string(),
            "project-name".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let past_attempt = std::time::Instant::now()
            - DAEMON_RECONNECT_COOLDOWN
            - std::time::Duration::from_secs(1);
        {
            let mut state = server.daemon_degraded.lock();
            state.degraded = true;
            state.last_reconnect_attempt = Some(past_attempt);
        }

        let result = server
            .proxy_tool_call("health", &serde_json::json!({}))
            .await;

        assert!(
            result.is_none(),
            "failed rediscovery still falls back local"
        );
        let state = server.daemon_degraded.lock();
        let bumped = state
            .last_reconnect_attempt
            .expect("past cooldown must attempt bounded rediscovery");
        assert!(
            bumped > past_attempt,
            "the reconnect attempt marker must advance past the cooldown"
        );
        assert!(
            state.degraded,
            "failed rediscovery keeps the degraded state"
        );
    }

    /// Feature 013 US1 (T021): a daemon-PROXY server with a durable
    /// `StelLedgerStore` attached records the `symforge` economics event through
    /// to that store. This is the load-bearing invariant the daemon-default
    /// stdio wiring relies on: in the operator's real (daemon-backed) deployment
    /// the `symforge` compact tool — the ONLY ledger-recording tool — runs on
    /// the PROXY (the daemon worker's `execute_tool_call` has no `symforge`
    /// arm), so the durable store must be attached on the proxy path
    /// (`run_remote_mcp_server_async`) for durable accumulation to work. Here a
    /// fake daemon returns the served body for proxied primitives; the proxy
    /// itself captures the economics and write-throughs to the attached store.
    ///
    /// We call `symforge_stel_handler` directly (the inner handler, below the
    /// `SYMFORGE_SURFACE` facade gate) so the test needs no process-global env
    /// mutation and is deterministic under the parallel harness.
    #[tokio::test]
    async fn daemon_proxy_with_durable_store_records_symforge_event_through() {
        // Fake daemon returns a non-empty body for any proxied primitive so the
        // serve path produces a real served body to finalize.
        let (base_url, shutdown, _calls, server_task) =
            spawn_fake_tool_server("references to cfg_if:\n  src/lib.rs:1").await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "project-id".to_string(),
            "session-id".to_string(),
            "project-name".to_string(),
        );

        // Attach an in-memory durable store on the PROXY path — exactly what
        // `run_remote_mcp_server_async` does (T021), just in-memory for the test.
        let store = Arc::new(
            crate::stel::ledger_store::StelLedgerStore::open_in_memory("stdio-daemon-test")
                .expect("in-memory durable store"),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client)
            .with_stel_ledger_store(Arc::clone(&store));

        // The proxy holds the store; durable accumulation starts at zero.
        assert_eq!(store.summary().expect("summary").total_events, 0);

        // Drive a real economics invocation through the inner handler (skips the
        // env-gated facade). The proxy fetches the served body from the fake
        // daemon, then captures + write-throughs the economics event.
        let request = crate::stel::StelRequest {
            query: "who references cfg_if".to_string(),
            ..Default::default()
        };
        let _ = server
            .symforge_stel_handler(&request)
            .await
            .expect("symforge_stel_handler dispatch");
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");

        // The in-memory ledger recorded one event synchronously...
        assert_eq!(
            server.stel_ledger().lock().len(),
            1,
            "the proxy's in-memory ledger must record the event"
        );

        // ...and the DURABLE store on the proxy eventually holds it (the write is
        // offloaded onto spawn_blocking — poll briefly). This is the T021 proof:
        // durable accumulation works on the daemon-backed stdio path.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let total = loop {
            let total = store.summary().map(|s| s.total_events).unwrap_or(0);
            if total >= 1 || std::time::Instant::now() >= deadline {
                break total;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(
            total, 1,
            "the durable store attached on the daemon-proxy path must record the symforge event"
        );
        let recent = store.recent(10).expect("recent durable rows");
        assert_eq!(recent.len(), 1);
        assert_eq!(
            recent[0].session_id, "stdio-daemon-test",
            "the durable row carries the proxy store's session id"
        );
    }

    #[tokio::test]
    async fn daemon_facade_omission_routes_active_selectorless_steps_without_public_project() {
        let (base_url, shutdown, requests, server_task) = spawn_project_echo_tool_server().await;
        let active = tempfile::tempdir().expect("active project root");
        let active_root = active.path().canonicalize().expect("canonical active root");
        let active_id = crate::daemon::project_key(&active_root);
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        daemon_client.record_opened_root(active_root.clone());
        daemon_client.record_active_root(active_root);
        let server = SymForgeServer::new_daemon_proxy(daemon_client);

        for (query, intent) in [
            (
                "show the repository blast radius",
                crate::stel::IntentBucket::Impact,
            ),
            (
                "show current context inventory",
                crate::stel::IntentBucket::Meta,
            ),
        ] {
            let request = crate::stel::StelRequest {
                query: query.to_string(),
                intent: Some(intent),
                ..Default::default()
            };
            let result = server
                .symforge_stel_handler(&request)
                .await
                .expect("omitted-project facade dispatch");
            let serialized = serde_json::to_value(&result).expect("serialize facade result");
            let text = serialized["content"][0]["text"]
                .as_str()
                .expect("facade result text");
            assert!(
                !text.contains("cannot be routed through this plan"),
                "an omitted selector must use session routing instead of the explicit-selector refusal: {text}"
            );
        }

        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
        let captured = requests.lock();
        assert_eq!(captured.len(), 2, "both selectorless plans must dispatch");
        assert_eq!(captured[0].0, "detect_impact");
        assert_eq!(
            captured[0]
                .1
                .get(crate::daemon::PRIVATE_PROJECT_ROUTE_PIN)
                .and_then(serde_json::Value::as_str),
            Some(active_id.as_str()),
            "selectorless project-bound tools use the private ACTIVE pin"
        );
        assert!(captured[0].1.get("project").is_none());
        assert_eq!(captured[1].0, "context_inventory");
        assert!(captured[1].1.get("project").is_none());
        assert_eq!(
            captured[1]
                .1
                .get(crate::daemon::PRIVATE_PROJECT_ROUTE_PIN)
                .and_then(serde_json::Value::as_str),
            Some(active_id.as_str()),
            "selectorless session metadata is privately pinned to the snapshotted ACTIVE project"
        );
    }

    #[tokio::test]
    async fn daemon_facade_routes_foreign_project_into_served_primitive() {
        let (base_url, shutdown, requests, server_task) = spawn_project_echo_tool_server().await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        server.daemon_degraded.lock().degraded = true;
        let home_root = tempfile::tempdir().expect("home-project root");
        server.set_repo_root(Some(home_root.path().to_path_buf()));
        let request = crate::stel::StelRequest {
            query: "who references cfg_if".to_string(),
            project: Some("foreign-project".to_string()),
            ..Default::default()
        };

        let result = crate::protocol::result_status::with_project_evidence_scope(
            None,
            server.symforge_stel_handler(&request),
        )
        .await
        .expect("healthy daemon facade dispatch");
        let serialized = serde_json::to_value(&result).expect("serialize facade result");
        let text = serialized["content"][0]["text"]
            .as_str()
            .expect("facade result has text");
        let home = home_root.path().display().to_string().replace('\\', "/");
        assert!(
            text.contains("project_root: C:/FOREIGN_ROOT/foreign-project"),
            "the facade must render the selected daemon project's root receipt: {text}"
        );
        assert!(
            !text.contains(&format!("project_root: {home}")),
            "the facade must not label a foreign result with its home root: {text}"
        );
        let evidence = &serialized["_meta"]["symforge/project_evidence"];
        assert_eq!(
            evidence["project_name"], "foreign-project",
            "typed evidence must name the selected daemon project: {serialized}"
        );
        assert_eq!(
            evidence["canonical_root"], "C:/FOREIGN_ROOT/foreign-project",
            "typed evidence must carry the selected daemon root: {serialized}"
        );
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");

        let requests = requests.lock();
        assert_eq!(
            requests.len(),
            1,
            "the healthy daemon facade must dispatch exactly one planned primitive"
        );
        let (tool, args) = &requests[0];
        assert_eq!(tool, "find_references");
        assert_eq!(
            args.get("project").and_then(serde_json::Value::as_str),
            Some("foreign-project"),
            "the facade must inject the selected project before daemon dispatch"
        );
        assert!(
            server.daemon_degradation_snapshot().is_none(),
            "a successful routed probe must recover the compact facade"
        );
    }

    #[tokio::test]
    async fn daemon_facade_never_reuses_home_evidence_when_foreign_receipt_is_missing() {
        let (base_url, shutdown, calls, server_task) =
            spawn_fake_tool_server("references to cfg_if:\n  foreign/src/lib.rs:1").await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let home_root = tempfile::tempdir().expect("home-project root");
        server.set_repo_root(Some(home_root.path().to_path_buf()));
        let home = home_root.path().display().to_string().replace('\\', "/");
        let home_evidence = crate::protocol::result_status::ProjectEvidence {
            project_id: "home-project-id".to_string(),
            project_name: "home-project".to_string(),
            canonical_root: Some(home.clone()),
            generation: 3,
            index_state: "Ready".to_string(),
            trust: "Ready".to_string(),
            load_source: "home-seed".to_string(),
            index_files: 5,
            index_symbols: 8,
            stale_because: None,
            secrets_warning: None,
            pending_changes: None,
            freshness: None,
        };
        let request = crate::stel::StelRequest {
            query: "who references cfg_if".to_string(),
            project: Some("foreign-project".to_string()),
            ..Default::default()
        };

        let result = crate::protocol::result_status::with_project_evidence_scope(
            Some(home_evidence),
            async {
                let mut result = server.symforge_stel_handler(&request).await?;
                crate::protocol::result_status::attach_project_evidence_meta(&mut result.meta);
                Ok::<_, rmcp::ErrorData>(result)
            },
        )
        .await
        .expect("foreign facade dispatch without daemon evidence receipt");
        let serialized = serde_json::to_value(&result).expect("serialize foreign facade result");
        let text = serialized["content"][0]["text"]
            .as_str()
            .expect("foreign facade result has text");
        assert!(
            text.contains(
                "project_root: (routed project foreign-project; daemon receipt unavailable)"
            ),
            "missing target evidence must be disclosed without substituting HOME: {text}"
        );
        assert!(
            !text.contains(&home),
            "foreign response body must never inherit the adapter home root: {text}"
        );
        assert_eq!(
            serialized["_meta"]["symforge/project_evidence"],
            serde_json::json!({
                "bound": false,
                "reason": "project_evidence_unavailable",
            }),
            "foreign result without a target receipt must disclose unavailable evidence: {serialized}"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_facade_rejects_a_mismatched_foreign_project_receipt() {
        let (base_url, shutdown, requests, server_task) =
            spawn_project_echo_tool_server_with_evidence_project(Some("home-project")).await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let request = crate::stel::StelRequest {
            query: "who references cfg_if".to_string(),
            project: Some("foreign-project".to_string()),
            ..Default::default()
        };

        let result = crate::protocol::result_status::with_project_evidence_scope(None, async {
            let mut result = server.symforge_stel_handler(&request).await?;
            crate::protocol::result_status::attach_project_evidence_meta(&mut result.meta);
            Ok::<_, rmcp::ErrorData>(result)
        })
        .await
        .expect("foreign facade dispatch with mismatched daemon receipt");
        let serialized = serde_json::to_value(&result).expect("serialize foreign facade result");
        let text = serialized["content"][0]["text"]
            .as_str()
            .expect("foreign facade result has text");
        assert!(
            text.contains(
                "project_root: (routed project foreign-project; daemon receipt unavailable)"
            ),
            "a mismatched receipt must be rejected rather than relabeled: {text}"
        );
        assert!(
            !text.contains("C:/FOREIGN_ROOT/home-project"),
            "a mismatched receipt must not leak into the response body: {text}"
        );
        assert_eq!(
            serialized["_meta"]["symforge/project_evidence"],
            serde_json::json!({
                "bound": false,
                "reason": "project_evidence_unavailable",
            }),
            "a mismatched receipt must disclose unavailable typed evidence: {serialized}"
        );
        assert_eq!(requests.lock().len(), 1);
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_facade_requires_one_consistent_receipt_for_every_foreign_step() {
        let (base_url, shutdown, requests, server_task) =
            spawn_project_echo_tool_server_with_policy(
                None,
                Some("search_files"),
                None,
                None,
                None,
            )
            .await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let request = crate::stel::StelRequest {
            query: "widget routing".to_string(),
            project: Some("foreign-project".to_string()),
            ..Default::default()
        };

        let result = crate::protocol::result_status::with_project_evidence_scope(None, async {
            let mut result = server.symforge_stel_handler(&request).await?;
            crate::protocol::result_status::attach_project_evidence_meta(&mut result.meta);
            Ok::<_, rmcp::ErrorData>(result)
        })
        .await
        .expect("foreign fused-find facade dispatch");
        let serialized = serde_json::to_value(&result).expect("serialize foreign facade result");
        let text = serialized["content"][0]["text"]
            .as_str()
            .expect("foreign facade result has text");
        assert!(
            text.contains("selected-project=foreign-project; tool=search_files")
                && text.contains("selected-project=foreign-project; tool=search_text"),
            "both foreign steps must remain visible in the semantic body: {text}"
        );
        assert!(
            text.contains(
                "project_root: (routed project foreign-project; daemon receipt unavailable)"
            ),
            "one unattested step makes the aggregate receipt unavailable: {text}"
        );
        assert_eq!(
            serialized["_meta"]["symforge/project_evidence"],
            serde_json::json!({
                "bound": false,
                "reason": "project_evidence_unavailable",
            }),
            "the public seam must disclose unavailable aggregate evidence exactly: {serialized}"
        );
        {
            let captured = requests.lock();
            assert_eq!(captured.len(), 2);
            assert_eq!(captured[0].0, "search_files");
            assert_eq!(captured[1].0, "search_text");
        }
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_facade_requires_one_consistent_receipt_for_every_home_step() {
        let (base_url, shutdown, requests, server_task) =
            spawn_project_echo_tool_server_with_policy(
                None,
                Some("search_files"),
                None,
                None,
                None,
            )
            .await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let request = crate::stel::StelRequest {
            query: "widget routing".to_string(),
            ..Default::default()
        };

        let result = crate::protocol::result_status::with_project_evidence_scope(None, async {
            let mut result = server.symforge_stel_handler(&request).await?;
            crate::protocol::result_status::attach_project_evidence_meta(&mut result.meta);
            Ok::<_, rmcp::ErrorData>(result)
        })
        .await
        .expect("home fused-find facade dispatch");
        let serialized = serde_json::to_value(&result).expect("serialize home facade result");
        assert_eq!(
            serialized["_meta"]["symforge/project_evidence"],
            serde_json::json!({
                "bound": false,
                "reason": "project_evidence_unavailable",
            }),
            "one unattested HOME step makes the aggregate receipt unavailable: {serialized}"
        );
        {
            let captured = requests.lock();
            assert_eq!(captured.len(), 2);
            assert_eq!(captured[0].0, "search_files");
            assert_eq!(captured[1].0, "search_text");
        }
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_facade_rejects_same_project_receipts_from_different_generations() {
        let (base_url, shutdown, requests, server_task) =
            spawn_project_echo_tool_server_with_policy(None, None, Some("search_text"), None, None)
                .await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let request = crate::stel::StelRequest {
            query: "widget routing".to_string(),
            project: Some("foreign-project".to_string()),
            ..Default::default()
        };

        let result = crate::protocol::result_status::with_project_evidence_scope(None, async {
            let mut result = server.symforge_stel_handler(&request).await?;
            crate::protocol::result_status::attach_project_evidence_meta(&mut result.meta);
            Ok::<_, rmcp::ErrorData>(result)
        })
        .await
        .expect("foreign fused-find facade dispatch");
        let serialized = serde_json::to_value(&result).expect("serialize foreign facade result");
        let text = serialized["content"][0]["text"]
            .as_str()
            .expect("foreign facade result has text");
        assert!(
            text.contains(
                "project_root: (routed project foreign-project; daemon receipt unavailable)"
            ),
            "same-project receipts from different generations cannot attest one body: {text}"
        );
        assert_eq!(
            serialized["_meta"]["symforge/project_evidence"],
            serde_json::json!({
                "bound": false,
                "reason": "project_evidence_unavailable",
            }),
            "cross-generation aggregate evidence must be unavailable: {serialized}"
        );
        {
            let captured = requests.lock();
            assert_eq!(captured.len(), 2);
            assert_eq!(captured[0].0, "search_files");
            assert_eq!(captured[1].0, "search_text");
        }
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_facade_does_not_reuse_home_evidence_for_a_malformed_receipt() {
        let (base_url, shutdown, requests, server_task) =
            spawn_project_echo_tool_server_with_policy(
                None,
                None,
                None,
                Some("find_references"),
                None,
            )
            .await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let home_evidence = crate::protocol::result_status::ProjectEvidence {
            project_id: "home-project-id".to_string(),
            project_name: "home-project".to_string(),
            canonical_root: Some("C:/HOME".to_string()),
            generation: 3,
            index_state: "Ready".to_string(),
            trust: "Ready".to_string(),
            load_source: "home-seed".to_string(),
            index_files: 5,
            index_symbols: 8,
            stale_because: None,
            secrets_warning: None,
            pending_changes: None,
            freshness: None,
        };
        let request = crate::stel::StelRequest {
            query: "who references cfg_if".to_string(),
            project: Some("foreign-project".to_string()),
            ..Default::default()
        };

        let result = crate::protocol::result_status::with_project_evidence_scope(
            Some(home_evidence),
            async {
                let mut result = server.symforge_stel_handler(&request).await?;
                crate::protocol::result_status::attach_project_evidence_meta(&mut result.meta);
                Ok::<_, rmcp::ErrorData>(result)
            },
        )
        .await
        .expect("foreign facade dispatch with malformed receipt");
        let serialized = serde_json::to_value(&result).expect("serialize foreign facade result");
        let text = serialized["content"][0]["text"]
            .as_str()
            .expect("foreign facade result has text");
        assert!(
            text.contains(
                "project_root: (routed project foreign-project; daemon receipt unavailable)"
            ) && !text.contains("C:/HOME"),
            "malformed target evidence must never retain HOME: {text}"
        );
        assert_eq!(
            serialized["_meta"]["symforge/project_evidence"],
            serde_json::json!({
                "bound": false,
                "reason": "project_evidence_unavailable",
            }),
            "malformed target evidence must be unavailable at the public seam: {serialized}"
        );
        assert_eq!(requests.lock().len(), 1);
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_facade_rejects_a_selector_matching_receipt_with_an_incoherent_root() {
        let (base_url, shutdown, requests, server_task) =
            spawn_project_echo_tool_server_with_policy(
                None,
                None,
                None,
                None,
                Some("find_references"),
            )
            .await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let request = crate::stel::StelRequest {
            query: "who references cfg_if".to_string(),
            project: Some("foreign-project".to_string()),
            ..Default::default()
        };

        let result = crate::protocol::result_status::with_project_evidence_scope(None, async {
            let mut result = server.symforge_stel_handler(&request).await?;
            crate::protocol::result_status::attach_project_evidence_meta(&mut result.meta);
            Ok::<_, rmcp::ErrorData>(result)
        })
        .await
        .expect("foreign facade dispatch with incoherent receipt");
        let serialized = serde_json::to_value(&result).expect("serialize foreign facade result");
        let text = serialized["content"][0]["text"]
            .as_str()
            .expect("foreign facade result has text");
        assert!(
            text.contains(
                "project_root: (routed project foreign-project; daemon receipt unavailable)"
            ),
            "a selector name cannot bless an incoherent ID/root pair: {text}"
        );
        assert_eq!(
            serialized["_meta"]["symforge/project_evidence"],
            serde_json::json!({
                "bound": false,
                "reason": "project_evidence_unavailable",
            }),
            "an incoherent receipt must be unavailable: {serialized}"
        );
        assert_eq!(requests.lock().len(), 1);
        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_facade_never_augments_foreign_impact_with_home_cochanges() {
        use crate::live_index::git_temporal::{
            CoChangeEntry, CommitSummary, GitFileHistory, GitTemporalIndex, GitTemporalState,
            GitTemporalStats,
        };

        let (base_url, shutdown, requests, server_task) = spawn_project_echo_tool_server().await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let server = SymForgeServer::new_daemon_proxy(daemon_client);
        let home_root = tempfile::tempdir().expect("home-project root");
        server.set_repo_root(Some(home_root.path().to_path_buf()));
        let home_history = GitFileHistory {
            commit_count: 7,
            churn_score: 0.9,
            last_commit: CommitSummary {
                hash: "abc1234".to_string(),
                timestamp: "2026-06-01T12:00:00Z".to_string(),
                author: "Tester".to_string(),
                message_head: "touch widget".to_string(),
                days_ago: 2.0,
            },
            contributors: vec![],
            co_changes: vec![CoChangeEntry {
                path: "src/HOME_ONLY_PARTNER.rs".to_string(),
                coupling_score: 0.71,
                shared_commits: 5,
            }],
            weak_co_changes: vec![],
        };
        server
            .index
            .data_plane()
            .update_git_temporal(GitTemporalIndex {
                files: std::collections::HashMap::from([(
                    "src/widget.rs".to_string(),
                    home_history,
                )]),
                stats: GitTemporalStats {
                    total_commits_analyzed: 14,
                    analysis_window_days: 90,
                    hotspots: vec![],
                    most_coupled: vec![],
                    computed_at: std::time::SystemTime::now(),
                    compute_duration: std::time::Duration::ZERO,
                },
                state: GitTemporalState::Ready,
            });

        let foreign = crate::stel::StelRequest {
            query: "impact cfg_if".to_string(),
            intent: Some(crate::stel::IntentBucket::Impact),
            symbol: Some("cfg_if".to_string()),
            path: Some("src/widget.rs".to_string()),
            project: Some("foreign-project".to_string()),
            ..Default::default()
        };
        let result = crate::protocol::result_status::with_project_evidence_scope(
            None,
            server.symforge_stel_handler(&foreign),
        )
        .await
        .expect("foreign impact facade dispatch");
        let serialized = serde_json::to_value(&result).expect("serialize foreign impact result");
        let text = serialized["content"][0]["text"]
            .as_str()
            .expect("foreign impact result has text");
        assert!(
            text.contains("selected-project=foreign-project; tool=find_dependents"),
            "the foreign impact result must come from the selected daemon project: {text}"
        );
        assert!(
            !text.contains("HOME_ONLY_PARTNER") && !text.contains("Co-changing files"),
            "foreign impact must not be augmented from the facade's home index: {text}"
        );

        let home = crate::stel::StelRequest {
            project: None,
            path: Some("src/widget.rs".to_string()),
            ..foreign
        };
        let result = crate::protocol::result_status::with_project_evidence_scope(
            None,
            server.symforge_stel_handler(&home),
        )
        .await
        .expect("home impact facade dispatch");
        let serialized = serde_json::to_value(&result).expect("serialize home impact result");
        let text = serialized["content"][0]["text"]
            .as_str()
            .expect("home impact result has text");
        assert!(
            text.contains("HOME_ONLY_PARTNER") && text.contains("Co-changing files"),
            "home impact must retain the existing local co-change augmentation: {text}"
        );

        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
        let requests = requests.lock();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, "find_dependents");
        assert_eq!(requests[1].0, "find_dependents");
        assert_eq!(
            requests[0]
                .1
                .get("project")
                .and_then(serde_json::Value::as_str),
            Some("foreign-project")
        );
    }

    #[tokio::test]
    async fn daemon_facade_never_rewrites_foreign_find_with_a_home_anchor() {
        let home_root = tempfile::tempdir().expect("home project root");
        std::fs::create_dir_all(home_root.path().join("src")).expect("home src directory");
        std::fs::write(
            home_root.path().join("src/homeanchor.rs"),
            "pub fn homeanchor() {}\n",
        )
        .expect("home anchor source");

        let (base_url, shutdown, requests, server_task) = spawn_project_echo_tool_server().await;
        let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
            base_url,
            "home-project-id".to_string(),
            "session-id".to_string(),
            "home-project".to_string(),
        );
        let mut server = SymForgeServer::new_daemon_proxy(daemon_client);
        server.index = crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
            crate::live_index::LiveIndex::load(home_root.path()).expect("load home project index"),
        );

        let foreign = crate::stel::StelRequest {
            query: "homeanchor routing".to_string(),
            project: Some("foreign-project".to_string()),
            ..Default::default()
        };
        let result = crate::protocol::result_status::with_project_evidence_scope(
            None,
            server.symforge_stel_handler(&foreign),
        )
        .await
        .expect("foreign fused-find facade dispatch");
        let serialized = serde_json::to_value(&result).expect("serialize fused-find result");
        let text = serialized["content"][0]["text"]
            .as_str()
            .expect("fused-find result has text");
        assert!(
            text.contains("project_root: C:/FOREIGN_ROOT/foreign-project"),
            "equal receipts from every foreign step may attest the aggregate: {text}"
        );
        assert_eq!(
            serialized["_meta"]["symforge/project_evidence"]["project_name"],
            "foreign-project"
        );
        let foreign_requests = requests.lock().clone();
        assert_eq!(foreign_requests.len(), 2);
        let (tool, args) = &foreign_requests[0];
        assert_eq!(tool, "search_files");
        assert_eq!(
            args.get("project").and_then(serde_json::Value::as_str),
            Some("foreign-project")
        );
        assert_eq!(
            args.get("query").and_then(serde_json::Value::as_str),
            Some("homeanchor routing"),
            "a foreign find must retain the caller's query"
        );
        assert!(
            args.get("anchor_path")
                .is_none_or(serde_json::Value::is_null)
                && args.get("rank_by").is_none_or(serde_json::Value::is_null),
            "a foreign find must not carry a home-derived co-change anchor: {args}"
        );
        assert_eq!(foreign_requests[1].0, "search_text");
        assert_eq!(
            foreign_requests[1]
                .1
                .get("project")
                .and_then(serde_json::Value::as_str),
            Some("foreign-project")
        );

        requests.lock().clear();
        let home = crate::stel::StelRequest {
            project: None,
            ..foreign
        };
        crate::protocol::result_status::with_project_evidence_scope(
            None,
            server.symforge_stel_handler(&home),
        )
        .await
        .expect("home fused-find facade dispatch");
        let home_requests = requests.lock().clone();
        assert_eq!(home_requests.len(), 2);
        let (tool, args) = &home_requests[0];
        assert_eq!(tool, "search_files");
        assert_eq!(
            args.get("query").and_then(serde_json::Value::as_str),
            Some("homeanchor")
        );
        assert_eq!(
            args.get("anchor_path").and_then(serde_json::Value::as_str),
            Some("src/homeanchor.rs")
        );
        assert_eq!(
            args.get("rank_by").and_then(serde_json::Value::as_str),
            Some("path+cochange")
        );

        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    #[tokio::test]
    async fn daemon_facade_never_grounds_foreign_economics_from_home_bytes() {
        let home_root = tempfile::tempdir().expect("home project root");
        std::fs::create_dir_all(home_root.path().join("src")).expect("home src directory");
        let mut source = "// home-only economics bytes\n".repeat(4_096);
        source.push_str("pub fn shared() {}\n");
        std::fs::write(home_root.path().join("src/shared.rs"), source).expect("large home source");

        let (base_url, shutdown, _requests, server_task) = spawn_project_echo_tool_server().await;
        let make_server = || {
            let daemon_client = crate::daemon::DaemonSessionClient::new_for_test(
                base_url.clone(),
                "home-project-id".to_string(),
                "session-id".to_string(),
                "home-project".to_string(),
            );
            let mut server = SymForgeServer::new_daemon_proxy(daemon_client);
            server.index =
                crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                    crate::live_index::LiveIndex::load(home_root.path())
                        .expect("load home project index"),
                );
            server
        };

        let foreign = crate::stel::StelRequest {
            query: "read shared file".to_string(),
            intent: Some(crate::stel::IntentBucket::Read),
            path: Some("src/shared.rs".to_string()),
            project: Some("foreign-project".to_string()),
            ..Default::default()
        };
        let floor_plan = crate::stel::planner::build_plan(&foreign);
        assert!(floor_plan.steps[0].index_refs.is_empty());
        let floor = crate::stel::controller::estimate_economics(&floor_plan);

        let foreign_server = make_server();
        crate::protocol::result_status::with_project_evidence_scope(
            None,
            foreign_server.symforge_stel_handler(&foreign),
        )
        .await
        .expect("foreign read facade dispatch");
        let foreign_event = foreign_server
            .stel_ledger()
            .lock()
            .last()
            .expect("foreign facade ledger event");
        assert_eq!(
            foreign_event.manual_baseline_tokens, floor.predicted_manual_tokens,
            "foreign economics must retain the ungrounded target-plan floor"
        );
        assert_eq!(
            foreign_event.predicted_response_tokens, floor.predicted_response_tokens,
            "foreign response economics must not use home file bytes"
        );

        let home_server = make_server();
        let home = crate::stel::StelRequest {
            project: None,
            ..foreign
        };
        crate::protocol::result_status::with_project_evidence_scope(
            None,
            home_server.symforge_stel_handler(&home),
        )
        .await
        .expect("home read facade dispatch");
        let home_event = home_server
            .stel_ledger()
            .lock()
            .last()
            .expect("home facade ledger event");
        assert_ne!(
            home_event.manual_baseline_tokens, floor.predicted_manual_tokens,
            "home reads must retain real-byte economics grounding"
        );

        let _ = shutdown.send(());
        server_task.await.expect("fake daemon server task");
    }

    // ── ensure_local_index: root-mismatch invalidation (M2) ──────────────────

    /// Build a local-mode server (no daemon proxy) starting from an empty index,
    /// targeting `repo_root`. Mirrors the production `SymForgeServer::new` wiring
    /// used by the local stdio path.
    fn make_local_server(repo_root: Option<std::path::PathBuf>) -> SymForgeServer {
        let index = crate::live_index::LiveIndex::empty();
        let watcher_info = Arc::new(Mutex::new(WatcherInfo::default()));
        SymForgeServer::new(
            index,
            "test_project".to_string(),
            watcher_info,
            repo_root,
            None,
        )
    }

    /// Write a single `.rs` file under `dir` so a real local reload produces a
    /// non-empty index whose contents identify the project.
    fn seed_project(dir: &std::path::Path, file_name: &str, body: &str) {
        std::fs::write(dir.join(file_name), body).expect("seed project source file");
    }

    /// Core M2 regression: a changed `repo_root` (WITHOUT `reset_to_empty`) must
    /// force `ensure_local_index` to reload the new root instead of serving the
    /// previous project. Fails without the root-mismatch guard.
    #[tokio::test]
    async fn ensure_local_index_reloads_on_root_mismatch_without_reset() {
        let dir_a = tempfile::TempDir::new().expect("temp dir A");
        let dir_b = tempfile::TempDir::new().expect("temp dir B");
        seed_project(dir_a.path(), "alpha.rs", "fn alpha_only() {}\n");
        seed_project(dir_b.path(), "beta.rs", "fn beta_only() {}\n");

        // 1. Load project A.
        let server = make_local_server(Some(dir_a.path().to_path_buf()));
        server.ensure_local_index().await;

        let published_a = server.index.data_plane().published_state();
        assert!(
            published_a.file_count > 0,
            "project A should have loaded a non-empty index"
        );
        assert_eq!(
            published_a.indexed_root.as_deref(),
            Some(crate::live_index::store::normalize_root(dir_a.path()).as_path()),
            "loaded index must record project A's normalized root"
        );
        assert!(
            server
                .index
                .data_plane()
                .read()
                .get_file("alpha.rs")
                .is_some(),
            "project A's file should be present after the first load"
        );

        // Feature 032 (F2): runs observed against project A's index must not
        // survive the reload into project B's.
        let _seeded = seed_repeat_run(&server);

        // 2. Switch the target root to B WITHOUT calling reset_to_empty.
        server.set_repo_root(Some(dir_b.path().to_path_buf()));

        // 3. The next ensure_local_index must detect the root mismatch and reload B.
        server.ensure_local_index().await;
        assert!(
            server.repeat_tracker.lock().is_empty(),
            "a local index reload is a new incarnation: every repeat run must be cleared"
        );

        let published_b = server.index.data_plane().published_state();
        assert_eq!(
            published_b.indexed_root.as_deref(),
            Some(crate::live_index::store::normalize_root(dir_b.path()).as_path()),
            "after a root switch, ensure_local_index must serve project B's root"
        );
        assert!(
            server
                .index
                .data_plane()
                .read()
                .get_file("beta.rs")
                .is_some(),
            "project B's file must be present after the root-mismatch reload"
        );
        assert!(
            server
                .index
                .data_plane()
                .read()
                .get_file("alpha.rs")
                .is_none(),
            "project A's stale file must be gone after switching to project B"
        );
    }

    /// Steady-state guard: repeated `ensure_local_index` calls against the SAME
    /// root must NOT rebuild the index. A spurious reload bumps the project
    /// generation, so an unchanged generation (and unchanged recorded root)
    /// proves no reload occurred — verifying normalization makes the common path
    /// cheap rather than reloading on every call.
    #[tokio::test]
    async fn ensure_local_index_does_not_reload_on_repeated_same_root_calls() {
        let dir_a = tempfile::TempDir::new().expect("temp dir A");
        seed_project(dir_a.path(), "alpha.rs", "fn alpha_only() {}\n");

        let server = make_local_server(Some(dir_a.path().to_path_buf()));

        // First call performs the one and only load.
        server.ensure_local_index().await;
        let gen_after_first = server.index.data_plane().current_project_generation();
        let root_after_first = server
            .index
            .data_plane()
            .published_state()
            .indexed_root
            .clone();
        assert!(
            server.index.data_plane().published_state().file_count > 0,
            "first ensure_local_index call should have loaded project A"
        );

        // Feature 032 (F2) negative control: no reload means no incarnation
        // change, so runs observed against this index survive.
        let _seeded = seed_repeat_run(&server);

        // Repeated calls with the same root must be no-ops (no reload).
        for _ in 0..3 {
            server.ensure_local_index().await;
        }

        assert_eq!(
            server.repeat_tracker.lock().len(),
            1,
            "a same-root no-op must leave repeat runs untouched"
        );
        assert_eq!(
            server.index.data_plane().current_project_generation(),
            gen_after_first,
            "repeated same-root ensure_local_index calls must not reload (project generation must not change)"
        );
        assert_eq!(
            server.index.data_plane().published_state().indexed_root,
            root_after_first,
            "repeated same-root calls must leave the recorded root unchanged"
        );
    }

    /// SF-STRESS-022: `initialize` serverInfo must identify symforge, not the
    /// rmcp framework default. Without `with_server_info`, rmcp's
    /// `Implementation::from_build_env` reports "rmcp"/<rmcp version>.
    #[test]
    fn get_info_reports_symforge_name_and_crate_version() {
        let server = make_local_server(None);
        let info = ServerHandler::get_info(&server);
        assert_eq!(
            info.server_info.name, "symforge",
            "serverInfo.name must identify symforge, not the rmcp framework"
        );
        assert_eq!(
            info.server_info.version,
            env!("CARGO_PKG_VERSION"),
            "serverInfo.version must track the symforge crate version"
        );
    }
}

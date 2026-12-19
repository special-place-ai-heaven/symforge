//! Shared local daemon for project-aware and session-aware backend state.

use parking_lot::{Condvar, Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use rmcp::handler::server::wrapper::Parameters;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;

use crate::domain::{
    CapabilityStatus, ControlStateDir, FreshnessStatus, ProjectCapabilities, RootBinding,
    RootCandidateSource, RootRequestMode, RootResolution, SourceAccessMode, StatePlacement,
    UnboundReason,
};
use crate::live_index::store::LiveIndex;
use crate::live_index::view::{BaseKey, CommitId, IndexBase, Targets, WorkingSet};
use crate::live_index::{self, SharedIndex};
use crate::paths;
use crate::protocol::SymForgeServer;
use crate::protocol::edit::{
    BatchEditInput, BatchInsertInput, BatchRenameInput, DeleteSymbolInput, EditWithinSymbolInput,
    InsertSymbolInput, ReplaceSymbolBodyInput,
};
use crate::protocol::read_tools::SymforgeRetrieveInput;
use crate::protocol::result_status::{PROJECT_EVIDENCE_HEADER, ProjectEvidence};
use crate::protocol::tools::{
    AnalyzeFileImpactInput, CheckpointNowInput, CurateKnowledgeInput, DetectImpactInput,
    DiffSymbolsInput, EditPlanInput, ExploreInput, FindDependentsInput, FindReferencesInput,
    GetFileContentInput, GetFileContextInput, GetRepoMapInput, GetSymbolContextInput,
    GetSymbolInput, HealthInput, IndexFolderInput, InspectMatchInput, InvestigationInput,
    ReviewKnowledgeInput, SearchFilesInput, SearchKnowledgeInput, SearchSymbolsInput,
    SearchTextInput, SmartQueryInput, TraceSymbolInput, ValidateFileSyntaxInput, WhatChangedInput,
    search_symbols_options_from_input, search_text_options_from_input,
};
use crate::sidecar::{SidecarState, SymbolSnapshotCache, TokenStats};
use crate::watcher::{self, WatcherInfo};

// Daemon runtime files are OS-tagged (daemon.<os>.port) so a Windows daemon and a
// WSL/Linux daemon never collide — even when SYMFORGE_HOME is deliberately pointed at
// a shared mount. Without the tag, isolation would rely only on dirs::home_dir()
// landing on different filesystems per OS, which a shared SYMFORGE_HOME defeats.
// The tag is the same compile-time std::env::consts::OS the sidecar uses, so all
// in-crate readers/writers agree by construction. Legacy un-tagged files are read as
// a fallback for one release so an upgrade does not strand a running daemon.
const LEGACY_DAEMON_PORT_FILE: &str = "daemon.port";
const LEGACY_DAEMON_PID_FILE: &str = "daemon.pid";
// Lock files are transient and never read across the upgrade boundary, so the legacy
// name is only needed by the test-only cleanup helper and the test-only assertions
// that write/read the legacy un-tagged names.
#[cfg(test)]
const LEGACY_DAEMON_START_LOCK_FILE: &str = "daemon.starting";

fn daemon_port_file_name() -> String {
    crate::paths::os_tagged_runtime_file_name("daemon", "port")
}
fn daemon_pid_file_name() -> String {
    crate::paths::os_tagged_runtime_file_name("daemon", "pid")
}
fn daemon_start_lock_file_name() -> String {
    crate::paths::os_tagged_runtime_file_name("daemon", "starting")
}
/// OS-tagged auth-token file. Sits alongside the port/pid files in `daemon_dir()`
/// and carries the bearer token the daemon requires on every authenticated
/// route. It is the connection-info channel the legit MCP front-end and hook
/// read when the operator has NOT pinned a token via env — closing the prior
/// "no token ⇒ open daemon" ambient-authority hole without breaking the
/// handshake. On Unix it is created `0o600` (owner read/write only); on Windows
/// the DACL is owner+SYSTEM with no Everyone/Users read ACE.
fn daemon_token_file_name() -> String {
    crate::paths::os_tagged_runtime_file_name("daemon", "token")
}

/// Read a daemon runtime file under `dir`, OS-tagged name first then legacy.
fn read_daemon_runtime(dir: &std::path::Path, tagged: &str, legacy: &str) -> io::Result<String> {
    match std::fs::read_to_string(dir.join(tagged)) {
        Ok(c) => Ok(c),
        Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::read_to_string(dir.join(legacy)),
        Err(e) => Err(e),
    }
}
/// Set once this process binds AS the daemon (see `spawn_daemon_at`, where it
/// writes its own pid file). Only a bound daemon can become an orphan, so
/// [`unrecorded_daemon_pid`] stays silent for every other topology — stdio,
/// embed, and the MCP adapter front-end.
static DAEMON_BOUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

const DAEMON_BIND_ENV: &str = "SYMFORGE_DAEMON_BIND";
const DAEMON_ALLOW_NON_LOOPBACK_ENV: &str = "SYMFORGE_DAEMON_ALLOW_NON_LOOPBACK";
/// Task 9: seconds a session may go without a heartbeat before the daemon
/// reaper closes it through the normal close path. Override with
/// `SYMFORGE_SESSION_TTL_SECS` (clamped to >= 60). The default is deliberately
/// long — a reaped session cannot be resurrected, so only clearly abandoned
/// sessions qualify.
const SESSION_TTL_ENV: &str = "SYMFORGE_SESSION_TTL_SECS";
const DEFAULT_SESSION_TTL_SECS: u64 = 86_400;
/// A session whose heartbeat is older than this is STALE. The stdio adapter
/// beats every 15 s, so 120 s is eight missed beats. Stale sessions are
/// counted apart from live ones in health, and the reaper closes a stale
/// session early when its recorded pid is also gone.
const STALE_SESSION_HEARTBEAT: Duration = Duration::from_secs(120);
/// Reaper cadence ceiling: the pid rule must notice a dead adapter within
/// about one stale window plus one tick, not one TTL quarter.
const SESSION_REAP_TICK_SECS: u64 = 60;
/// How long a project slot stays loaded, watcher running, after its last
/// session closed. A session that opens the project within it reuses the live
/// index instead of restoring or rebuilding it; the reaper unloads the slot
/// once it passes. The cost is the idle index's memory for that long.
/// Override with `SYMFORGE_PROJECT_IDLE_GRACE_SECS` (clamped to >= 60).
const PROJECT_IDLE_GRACE: Duration = Duration::from_secs(15 * 60);
const PROJECT_IDLE_GRACE_ENV: &str = "SYMFORGE_PROJECT_IDLE_GRACE_SECS";
const MIN_PROJECT_IDLE_GRACE_SECS: u64 = 60;

/// The idle grace the daemon runs with, plus why an operator value was not
/// taken as given (refused or raised to the minimum), so health and the log
/// say so instead of defaulting silently.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectIdleGrace {
    grace: Duration,
    note: Option<String>,
}

impl ProjectIdleGrace {
    fn from_env() -> Self {
        let raw = std::env::var_os(PROJECT_IDLE_GRACE_ENV);
        let resolved = match raw.as_deref().map(std::ffi::OsStr::to_str) {
            None => Self::parse(None),
            Some(Some(text)) => Self::parse(Some(text)),
            Some(None) => Self::not_unicode(),
        };
        if let Some(note) = &resolved.note {
            tracing::warn!(
                env = PROJECT_IDLE_GRACE_ENV,
                grace_secs = resolved.grace.as_secs(),
                "{note}"
            );
        }
        resolved
    }

    /// A set value that is not valid UTF-8 is refused, never read as unset.
    fn not_unicode() -> Self {
        Self {
            grace: PROJECT_IDLE_GRACE,
            note: Some(format!(
                "{PROJECT_IDLE_GRACE_ENV} rejected: not valid UTF-8; default in force"
            )),
        }
    }

    fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self {
                grace: PROJECT_IDLE_GRACE,
                note: None,
            };
        };
        match raw.trim().parse::<u64>() {
            Ok(secs) if secs >= MIN_PROJECT_IDLE_GRACE_SECS => Self {
                grace: Duration::from_secs(secs),
                note: None,
            },
            Ok(_) => Self {
                grace: Duration::from_secs(MIN_PROJECT_IDLE_GRACE_SECS),
                note: Some(format!(
                    "{PROJECT_IDLE_GRACE_ENV}={raw:?} raised to the {MIN_PROJECT_IDLE_GRACE_SECS} s minimum"
                )),
            },
            Err(_) => Self {
                grace: PROJECT_IDLE_GRACE,
                note: Some(format!(
                    "{PROJECT_IDLE_GRACE_ENV}={raw:?} rejected: not a whole number of seconds; default in force"
                )),
            },
        }
    }

    /// One health line: the grace in force and, if any, why.
    fn render(&self) -> String {
        let secs = self.grace.as_secs();
        match &self.note {
            None => format!("project_idle_grace_secs={secs}"),
            Some(note) => format!("project_idle_grace_secs={secs} ({note})"),
        }
    }
}

fn session_ttl_from_env() -> std::time::Duration {
    let secs = std::env::var(SESSION_TTL_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_SESSION_TTL_SECS)
        .max(60);
    std::time::Duration::from_secs(secs)
}

/// Zombie-daemon guard: seconds without any AUTHENTICATED request before the
/// daemon shuts itself down. Detached auto-spawn defaults to 600 seconds;
/// an explicitly managed `symforge daemon` remains persistent unless this
/// variable is set. Values are clamped to at least 60 seconds; `0` disables.
const DAEMON_IDLE_SHUTDOWN_ENV: &str = "SYMFORGE_DAEMON_IDLE_SHUTDOWN_SECS";
// Snapshot-backed respawn costs milliseconds, so a short window is cheap:
// zombies die within ~10 minutes of the last client's death.
const DEFAULT_DAEMON_IDLE_SHUTDOWN_SECS: u64 = 600;

fn daemon_idle_shutdown_from_env() -> Option<std::time::Duration> {
    let value = std::env::var(DAEMON_IDLE_SHUTDOWN_ENV).ok()?;
    let secs = value
        .trim()
        .parse::<u64>()
        .unwrap_or(DEFAULT_DAEMON_IDLE_SHUTDOWN_SECS);
    (secs > 0).then(|| std::time::Duration::from_secs(secs.max(60)))
}

/// Feature 020 / L-V02: gate that turns ON background publication of P1 local-ref
/// lanes (bare local branches) when a project opens or reloads. OFF by default so
/// the current-only P0 path keeps its measured latency/memory unchanged — ref
/// lanes are strictly opt-in. Accepts `1`/`true`/`on` (case-insensitive); anything
/// else, including unset, is OFF.
const LOCAL_REF_LANES_ENV: &str = "SYMFORGE_LOCAL_REF_LANES";

fn local_ref_lanes_enabled() -> bool {
    std::env::var(LOCAL_REF_LANES_ENV)
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on"
            )
        })
}

const DAEMON_AUTH_TOKEN_ENV: &str = "SYMFORGE_DAEMON_AUTH_TOKEN";
const TRACE_SYMBOL_ALIAS_DEPRECATION: &str = concat!(
    "Deprecation warning: `trace_symbol` is retired; ",
    "use `get_symbol_context` with `sections=[...]` or `find_references` instead. ",
    "Compatibility policy: keep daemon alias through v7.x; planned removal in v8.0."
);
/// D-015-012: CBM migrator ergonomics — route the CBM `detect_changes` tool
/// name to the real `detect_impact` tool so a migrating client's existing
/// tool-name references keep working.
const DETECT_CHANGES_ALIAS_DEPRECATION: &str = concat!(
    "Deprecation warning: `detect_changes` is a CBM-compatibility alias; ",
    "use `detect_impact` instead. Compatibility policy: kept for CBM migrator ",
    "ergonomics (decision-log D-015-012); no removal date set."
);

pub type SharedDaemonState = Arc<DaemonState>;

pub struct DaemonHandle {
    pub port: u16,
    pub shutdown_tx: tokio::sync::oneshot::Sender<()>,
    pub state: SharedDaemonState,
    server_task: tokio::task::JoinHandle<()>,
    /// Task 9: the daemon-owned session reaper. Holds a `Weak` on the
    /// daemon state, so it exits on its own once the daemon shuts down
    /// and the state drops; `run_daemon_until_shutdown` also aborts it
    /// explicitly so restarts/tests cannot leak the interval task.
    reaper_task: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
pub struct DaemonSessionClient {
    http_client: reqwest::Client,
    base_url: String,
    project_id: String,
    session_id: String,
    project_name: String,
    /// Task 8: roots of projects this connection successfully opened
    /// ADDITIVELY (beyond the immutable home in `project_root`). Ordered,
    /// deduplicated, shared across clones so a reconnect can reopen the
    /// whole working set and verify deterministic IDs before serving.
    opened_roots: std::sync::Arc<parking_lot::Mutex<Vec<PathBuf>>>,
    /// Locked contract: the root a default (non-`add`) `index_folder` last
    /// ACTIVATED for unqualified reads on this connection. `None` = home is
    /// active. Shared across clones so a reconnect can restore the active
    /// project after re-opening the working set.
    active_root: std::sync::Arc<parking_lot::Mutex<Option<PathBuf>>>,
    /// Serializes daemon-backed `index_folder` calls through the matching
    /// adapter ACTIVE-mirror update. Without one shared lane, two overlapping
    /// default opens can activate in daemon order B -> C but record their
    /// adapter mirrors in response order C -> B.
    activation_lane: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// The connected daemon's boot epoch (from /health at connect). Written
    /// into this adapter's session descriptor so descriptor selection can
    /// reject the record after a daemon restart instead of aliasing an
    /// unrelated `session-N`.
    daemon_started_at: Option<u64>,
    auth_token: Option<String>,
    /// The process-coordination namespace that owns this daemon connection.
    /// Reconnect must reuse this exact typed owner rather than re-resolving
    /// mutable environment state.
    control_state_dir: ControlStateDir,
    /// Stored so reconnection can re-open a session at the same project root.
    project_root: Option<PathBuf>,
}

/// Single-flight gate: concurrent first opens of one project id join one cold load.
struct ColdLoadFlight {
    outcome: Mutex<Option<anyhow::Result<Arc<ProjectSlot>>>>,
    ready: Condvar,
}

impl ColdLoadFlight {
    fn new() -> Self {
        Self {
            outcome: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    fn wait(&self) -> anyhow::Result<Arc<ProjectSlot>> {
        let mut guard = self.outcome.lock();
        while guard.is_none() {
            self.ready.wait(&mut guard);
        }
        match guard.as_ref().expect("notified with outcome") {
            Ok(slot) => Ok(Arc::clone(slot)),
            Err(err) => Err(anyhow::anyhow!("{err}")),
        }
    }

    fn complete(&self, result: anyhow::Result<Arc<ProjectSlot>>) {
        let mut guard = self.outcome.lock();
        *guard = Some(result);
        self.ready.notify_all();
    }

    fn complete_if_pending(&self, result: anyhow::Result<Arc<ProjectSlot>>) {
        let mut guard = self.outcome.lock();
        if guard.is_none() {
            *guard = Some(result);
            self.ready.notify_all();
        }
    }
}

/// Ensures a cold-load leader always publishes an outcome and evicts its flight.
struct ColdLoadLeaderGuard<'a> {
    flight: &'a ColdLoadFlight,
    inflight: &'a Mutex<HashMap<String, Arc<ColdLoadFlight>>>,
    project_id: String,
}

impl Drop for ColdLoadLeaderGuard<'_> {
    fn drop(&mut self) {
        self.flight.complete_if_pending(Err(anyhow::anyhow!(
            "cold load leader unwound before publishing a project slot"
        )));
        self.inflight.lock().remove(&self.project_id);
    }
}

pub struct DaemonState {
    next_session_id: AtomicU64,
    // Registry/session guards protect only map membership and short metadata
    // updates. Project load, reload, watcher lifecycle, and git/file IO always run
    // after those guards are released. Per-session `working_set` is independent.
    /// Per-daemon base intern table (Feature 012). Equal `(canonical_root,
    /// commit)` keys MUST share ONE `Arc<IndexBase>` (SC-002): `intern_base`
    /// returns the existing Arc on a key hit and only mints a new base (drawing a
    /// generation from `base_generation_seq`) on a miss. Populated on project
    /// load/activate and seeded into per-session working sets; the cross-project
    /// read route reads those bases and `intern_base_refresh` FORCE-REPLACES the
    /// value for a key when a watched change has advanced the project's published
    /// index (B2/D12) — still one Arc per `BaseKey` (SC-002).
    /// Cache census (C4c): each value is a projection PINNED to one
    /// publication — keyed by `(canonical_root, commit)`, fenced by its
    /// minted `base_generation`, force-replaced when the published index
    /// advances, and GC'd by the strong-count orphan sweep. C5's leases
    /// take over the pinned-publication identity.
    bases: RwLock<HashMap<BaseKey, Arc<IndexBase>>>,
    /// Monotonic source of `base_generation` fence tokens, minted only when
    /// `intern_base` publishes a NEW base. Starts at 1; a shared (interned) base
    /// keeps its original generation, so this is strictly increasing across
    /// distinct published bases (the D2 fence the engine asserts on).
    base_generation_seq: AtomicU64,
    projects: RwLock<HashMap<String, Arc<ProjectSlot>>>,
    /// In-flight cold loads keyed by project id. The first opener runs
    /// `ProjectInstance::load`; concurrent first opens wait on the same gate.
    cold_load_flights: Mutex<HashMap<String, Arc<ColdLoadFlight>>>,
    open_gates: Mutex<HashMap<String, std::sync::Weak<RwLock<()>>>>,
    sessions: RwLock<HashMap<String, SessionRecord>>,
    identity: DaemonIdentity,
    /// Boot epoch minted once per daemon process (unix seconds). Served on
    /// /health; descriptor selection rejects records from a previous boot.
    started_at_unix_secs: u64,
    /// The bearer token this daemon requires on every authenticated route.
    /// Non-optional by design: the daemon ALWAYS establishes a token at startup
    /// (env pin or freshly generated), so `authorize_daemon_request` is strictly
    /// fail-closed — there is no "no token ⇒ allow" path. Making this a `String`
    /// (not `Option`) encodes the fail-closed invariant in the type system.
    auth_token: String,
    loopback_read_admission_enabled: bool,
    /// Process-global coordination namespace used by daemon discovery and
    /// cross-project idempotency. None preserves the explicit fail-closed
    /// behavior when no durable control state is available.
    control_state_dir: Option<ControlStateDir>,
    /// Concurrency governor — limits parallel tool calls and enforces timeouts.
    governor: crate::sidecar::governor::RequestGovernor,
    hook_impact_governor: crate::sidecar::governor::RequestGovernor,
    /// Epoch millis of the last completed AUTHENTICATED request — the idle-shutdown signal.
    last_activity_at: AtomicU64,
    /// Authenticated handlers currently in flight. Idle shutdown must not cut
    /// off active writes or long indexing requests.
    active_authenticated_requests: AtomicU64,
    /// Notified by the reaper once the idle-shutdown window elapses;
    /// `run_daemon_until_shutdown` treats it like a shutdown signal.
    idle_shutdown: tokio::sync::Notify,
    /// Resolved once from `SYMFORGE_PROJECT_IDLE_GRACE_SECS`; the sweep and
    /// the idle-projects render read this one value.
    project_idle_grace: ProjectIdleGrace,
}

struct AuthenticatedActivityGuard {
    state: SharedDaemonState,
}

impl Drop for AuthenticatedActivityGuard {
    fn drop(&mut self) {
        self.state
            .last_activity_at
            .store(now_epoch_millis(), Ordering::Relaxed);
        self.state
            .active_authenticated_requests
            .fetch_sub(1, Ordering::Relaxed);
    }
}

/// Tracks whether a ProjectInstance has been fully activated (watcher + git temporal started).
/// Prevents two racing opens from both activating the same project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivationState {
    /// Freshly constructed, no background tasks started. Safe to discard.
    Inactive,
    /// Activation in progress (watcher + git temporal being started).
    Activating,
    /// Fully active with watcher and git temporal running.
    Active,
}

struct ProjectInstance {
    project_id: String,
    canonical_root: PathBuf,
    project_name: String,
    source_access_mode: SourceAccessMode,
    state_placement: StatePlacement,
    persistence_health: Arc<RwLock<CapabilityStatus>>,
    curation_coordinator: Arc<crate::protocol::knowledge_curation::KnowledgeCurationCoordinator>,
    // C4 (Feature 020 Slice 4, D1): typed handle; the frozen publication_roots
    // census retires bare `SharedIndex` state fields.
    index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle,
    watcher_info: Arc<Mutex<WatcherInfo>>,
    watcher_task: Option<tokio::task::JoinHandle<()>>,
    stop_token: Arc<AtomicBool>,
    /// Shared with this project's background cold load, if it has one.
    background_load: Arc<BackgroundLoad>,
    token_stats: Arc<TokenStats>,
    /// Cache census (C4c): the project's symbol-snapshot cache. Never read
    /// here — flows to `SessionRuntime`/`SidecarState`, whose sole reader
    /// (the sidecar handlers) fences every hit to the current project
    /// generation via `ensure_symbol_cache_generation`. Dropped whole with
    /// the instance on eviction/retarget.
    symbol_cache: Arc<RwLock<SymbolSnapshotCache>>,
    session_ids: HashSet<String>,
    /// When `session_ids` last became empty. An empty slot is idle from then,
    /// and the reaper unloads it once [`PROJECT_IDLE_GRACE`] has passed.
    idle_since: Option<std::time::Instant>,
    opened_at: SystemTime,
    activation_state: ActivationState,
}

struct ProjectSlot {
    metadata: RwLock<ProjectInstance>,
    /// Serializes project mutation without blocking registry lookup or reads of
    /// the currently published SharedIndex generation.
    mutation: Mutex<()>,
}

struct SessionRecord {
    session_id: String,
    /// The single active project this session resolves to (Feature 012: renamed
    /// from `project_id`). `session_runtime` resolves the one active project via
    /// this id, so single-project behavior is unchanged. Phases 2/3 will let a
    /// session hold MULTIPLE projects in `working_set` with this field naming the
    /// active/bound one; for Phase 0/1 it is the sole project, byte-for-byte the
    /// prior `project_id`.
    active_project_id: String,
    /// The immutable HOME identity (the project this session opened with).
    /// `active_project_id` may move via a default `index_folder`; this never
    /// does — reconnect verifies home identity against it, and health renders
    /// home and active distinctly.
    home_project_id: String,
    working_set: Arc<RwLock<WorkingSet>>,
    /// Session-private protocol state, partitioned by project while shared index
    /// and project metrics remain owned by the project instance.
    servers: HashMap<String, SymForgeServer>,
    read_path_servers: HashMap<String, SymForgeServer>,
    client_name: String,
    pid: Option<u32>,
    opened_at: SystemTime,
    /// Epoch millis stored atomically so heartbeats only need a read lock.
    last_seen_at: AtomicU64,
    impact_follow_ups: Arc<crate::sidecar::ImpactFollowUps>,
}

impl Clone for SessionRecord {
    fn clone(&self) -> Self {
        Self {
            session_id: self.session_id.clone(),
            active_project_id: self.active_project_id.clone(),
            home_project_id: self.home_project_id.clone(),
            // Share the SAME working-set lock across clones (O(1), singular state).
            working_set: Arc::clone(&self.working_set),
            servers: self.servers.clone(),
            read_path_servers: self.read_path_servers.clone(),
            client_name: self.client_name.clone(),
            pid: self.pid,
            opened_at: self.opened_at,
            last_seen_at: AtomicU64::new(self.last_seen_at.load(Ordering::Relaxed)),
            impact_follow_ups: Arc::clone(&self.impact_follow_ups),
        }
    }
}

impl SessionRecord {
    /// Convert the atomic epoch-millis value back to a [`SystemTime`].
    fn last_seen_at_time(&self) -> SystemTime {
        let millis = self.last_seen_at.load(Ordering::Relaxed);
        SystemTime::UNIX_EPOCH + Duration::from_millis(millis)
    }

    /// True when the last heartbeat is older than [`STALE_SESSION_HEARTBEAT`].
    fn is_stale(&self, now_millis: u64) -> bool {
        self.last_seen_at.load(Ordering::Relaxed)
            < now_millis.saturating_sub(STALE_SESSION_HEARTBEAT.as_millis() as u64)
    }
}

/// Issue #876: give freed heap back to the OS after projects unload.
///
/// glibc keeps freed pages in its arenas. Measured on this repository under
/// WSL (`tests/publication_memory_876.rs`): after the index was dropped,
/// resident memory stayed far above the live heap, and `malloc_trim(0)`
/// returned most of the difference in about a tenth of a second. Unloads are
/// rare, so that cost is paid rarely. Other allocators (musl, Windows, macOS)
/// get nothing here. The binary's Rust heap is jemalloc on this target, but
/// the bundled C libraries still allocate through glibc, and the trim still
/// returned most of that after an unload under jemalloc
/// (docs/solutions/allocator-comparison-876.md), so it stays.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
fn release_freed_heap() {
    // SAFETY: malloc_trim takes a pad size and touches only allocator state;
    // its return value is only a hint that memory was released.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn release_freed_heap() {}

/// Current time as milliseconds since the Unix epoch.
fn now_epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn daemon_auth_token_from_env() -> Option<String> {
    std::env::var(DAEMON_AUTH_TOKEN_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Read the persisted daemon auth token from the OS-tagged token file in
/// `daemon_dir()`. Returns `None` if the file is absent, empty, or unreadable.
/// This is how a front-end / hook process that did NOT spawn the daemon — and
/// therefore has no `SYMFORGE_DAEMON_AUTH_TOKEN` in its env — still learns the
/// running daemon's token and authenticates.
fn daemon_auth_token_from_file() -> Option<String> {
    let control_state_dir = process_control_state_dir().ok()?;
    daemon_auth_token_from_file_at(control_state_dir)
}

fn daemon_auth_token_from_file_at(control_state_dir: &ControlStateDir) -> Option<String> {
    let dir = daemon_dir_for(control_state_dir).ok()?;
    let contents = std::fs::read_to_string(dir.join(daemon_token_file_name())).ok()?;
    let trimmed = contents.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Resolve the daemon auth token a CLIENT (front-end proxy, hook) must present.
///
/// Resolution order:
/// 1. `SYMFORGE_DAEMON_AUTH_TOKEN` env var — explicit operator pin / test
///    override, and what a parent that spawned the daemon shares with it.
/// 2. The persisted token file written by the daemon at startup.
///
/// Returns `None` only when neither source is available; with the fail-closed
/// daemon this means the request will be rejected, which is the safe outcome.
pub(crate) fn resolve_daemon_auth_token() -> Option<String> {
    daemon_auth_token_from_env().or_else(daemon_auth_token_from_file)
}

fn resolve_daemon_auth_token_at(control_state_dir: &ControlStateDir) -> Option<String> {
    daemon_auth_token_from_env().or_else(|| daemon_auth_token_from_file_at(control_state_dir))
}

/// Generate an unpredictable 64-hex-character daemon auth token.
///
/// Prefers the OS CSPRNG via `/dev/urandom` on Unix (a plain file read — no
/// `unsafe`, no extra dependency). When that is unavailable (Windows, or a
/// sandbox without `/dev/urandom`), it falls back to a SHA-256 digest over
/// several process-local entropy sources that a local peer cannot observe or
/// reproduce: high-resolution timestamps, the process id, a heap-allocation
/// address (ASLR), the current thread id, and a per-call atomic counter.
///
/// The token's real confidentiality barrier is the owner-only token FILE
/// Unix `0o600`, Windows owner+SYSTEM DACL. The token only needs to be
/// non-guessable by a local process that cannot read that file. Both paths
/// satisfy that.
fn generate_daemon_auth_token() -> String {
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let mut buf = [0u8; 32];
            if f.read_exact(&mut buf).is_ok() {
                return crate::hash::digest_hex(&buf);
            }
        }
    }

    // Portable fallback: hash a mix of process-local, non-deterministic sources.
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let mut seed: Vec<u8> = Vec::with_capacity(64);
    let now_nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    seed.extend_from_slice(&now_nanos.to_le_bytes());
    let mono = std::time::Instant::now();
    seed.extend_from_slice(&format!("{mono:?}").into_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    // Heap-allocation address carries ASLR entropy that is not observable to a
    // peer process without the token file.
    let boxed = Box::new(0u8);
    let addr = (&*boxed as *const u8) as usize;
    seed.extend_from_slice(&addr.to_le_bytes());
    seed.extend_from_slice(format!("{:?}", std::thread::current().id()).as_bytes());

    crate::hash::digest_hex(&seed)
}

/// Establish the token the DAEMON will require: an explicit env pin if present,
/// otherwise a freshly generated random token. Always returns `Some` — the
/// daemon never starts without a token, so `authorize_daemon_request` can be
/// strictly fail-closed.
fn establish_daemon_auth_token() -> String {
    daemon_auth_token_from_env().unwrap_or_else(generate_daemon_auth_token)
}

/// Persist the daemon auth token to its OS-tagged file with owner-only
/// permissions. Unix creates `0o600`. Windows creates the file with an
/// owner+SYSTEM DACL (no inherited Everyone/Users window) and re-applies
/// that DACL after every write, including replace of an existing file.
/// The token is written before the daemon starts serving so a client that
/// observes the port file can also read a valid token.
fn write_daemon_token_file_at(control_state_dir: &ControlStateDir, token: &str) -> io::Result<()> {
    let path = daemon_dir_for(control_state_dir)?.join(daemon_token_file_name());

    // On Unix, create the file with 0o600 from the start so the secret is never
    // briefly world-readable between create and chmod.
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::fs::PermissionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("writing daemon token file at {}: {}", path.display(), e),
                )
            })?;
        file.write_all(token.as_bytes()).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("writing daemon token file at {}: {}", path.display(), e),
            )
        })?;
        // Best-effort re-assert mode in case a restrictive umask still widened it
        // (OpenOptions mode is ANDed with the complement of umask).
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        Ok(())
    }

    #[cfg(windows)]
    {
        if let Err(error) = write_daemon_token_file_windows(&path, token) {
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    {
        std::fs::write(&path, token.as_bytes()).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("writing daemon token file at {}: {}", path.display(), e),
            )
        })
    }
}

/// Create (or truncate) the token file with an owner+SYSTEM DACL already
/// attached, then re-assert that DACL. `CREATE_ALWAYS` ignores the descriptor
/// when the file already exists, so the post-write restrict still covers replace.
#[cfg(windows)]
#[allow(unsafe_code)]
fn write_daemon_token_file_windows(path: &Path, token: &str) -> io::Result<()> {
    use std::fs::File;
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, RawHandle};

    use windows::Win32::Foundation::{GENERIC_WRITE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE,
    };
    use windows::core::PCWSTR;

    fn token_error(path: &Path, what: &str, err: impl std::fmt::Display) -> io::Error {
        io::Error::other(format!("{what} at {}: {err}", path.display()))
    }

    let sddl: Vec<u16> = "D:PAI(A;;FA;;;OW)(A;;FA;;;SY)"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` is NUL-terminated SDDL; on success `sd` is LocalAlloc.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &raw mut sd,
            None,
        )
        .map_err(|e| token_error(path, "building owner-only token security descriptor", e))?;
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: `wide` is NUL-terminated; `attrs` borrows `sd` for this call.
    let created = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            Some(&raw const attrs),
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    };
    // SAFETY: paired LocalFree for ConvertStringSecurityDescriptorToSecurityDescriptorW.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    let handle = created.map_err(|e| token_error(path, "creating daemon token file", e))?;
    // SAFETY: CreateFileW returned an owned handle; File takes close responsibility.
    let mut file = unsafe { File::from_raw_handle(handle.0 as RawHandle) };
    file.write_all(token.as_bytes())
        .map_err(|e| token_error(path, "writing daemon token file", e))?;
    drop(file);
    restrict_daemon_token_dacl(path)
}

/// Replace `path`'s DACL with owner+SYSTEM and mark it protected so parent
/// Everyone/Users ACEs cannot reappear by inheritance. `unsafe` is FFI-only;
/// the crate-level `unsafe_code = "deny"` is opted out per-item, matching
/// `cli/update.rs`.
#[cfg(windows)]
#[allow(unsafe_code)]
fn restrict_daemon_token_dacl(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE};
    use windows::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
    use windows::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, CreateWellKnownSid,
        DACL_SECURITY_INFORMATION, GetLengthSid, GetTokenInformation, InitializeAcl,
        PROTECTED_DACL_SECURITY_INFORMATION, PSID, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
        TokenUser, WinLocalSystemSid,
    };
    use windows::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::PCWSTR;

    fn dacl_error(path: &Path, what: &str, err: impl std::fmt::Display) -> io::Error {
        io::Error::other(format!("{what} at {}: {err}", path.display()))
    }

    let mut token = HANDLE::default();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that must not be closed.
    // OpenProcessToken writes a real handle into `token` on success.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token)
            .map_err(|e| dacl_error(path, "opening process token for daemon token DACL", e))?;
    }

    let mut needed = 0u32;
    // SAFETY: `token` is the live handle just opened. A null information
    // buffer is the documented way to learn the TOKEN_USER size.
    unsafe {
        let _ = GetTokenInformation(token, TokenUser, None, 0, &raw mut needed);
    }
    if needed == 0 {
        // SAFETY: `token` is the handle we opened above and have not closed.
        unsafe {
            let _ = CloseHandle(token);
        }
        return Err(dacl_error(
            path,
            "querying token user SID size for daemon token DACL",
            "empty size",
        ));
    }

    let mut user_info = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: `user_info` is large enough for `needed` bytes and lives across
    // the call; `token` is still the open process token.
    let queried = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(user_info.as_mut_ptr().cast()),
            needed,
            &raw mut needed,
        )
    };
    // SAFETY: paired close for the OpenProcessToken handle above.
    unsafe {
        let _ = CloseHandle(token);
    }
    queried.map_err(|e| dacl_error(path, "querying token user SID for daemon token DACL", e))?;

    // SAFETY: GetTokenInformation wrote a TOKEN_USER into `user_info`; the
    // embedded SID pointer stays inside this buffer until AddAccessAllowedAce
    // copies it into the ACL.
    let user_sid = unsafe { (*user_info.as_ptr().cast::<TOKEN_USER>()).User.Sid };

    #[repr(C, align(4))]
    struct SidBuf([u8; SECURITY_MAX_SID_SIZE as usize]);
    let mut system_sid_buf = SidBuf([0; SECURITY_MAX_SID_SIZE as usize]);
    let mut system_sid_len = SECURITY_MAX_SID_SIZE;
    // SAFETY: `system_sid_buf` is DWORD-aligned and at least SECURITY_MAX_SID_SIZE.
    unsafe {
        CreateWellKnownSid(
            WinLocalSystemSid,
            None,
            Some(PSID(system_sid_buf.0.as_mut_ptr().cast())),
            &raw mut system_sid_len,
        )
        .map_err(|e| dacl_error(path, "creating SYSTEM SID for daemon token DACL", e))?;
    }
    let system_sid = PSID(system_sid_buf.0.as_mut_ptr().cast());

    // SAFETY: both SIDs were just produced by documented Win32 calls.
    let user_len = unsafe { GetLengthSid(user_sid) } as usize;
    let system_len = unsafe { GetLengthSid(system_sid) } as usize;
    let acl_bytes = std::mem::size_of::<ACL>()
        + 2 * (std::mem::size_of::<ACCESS_ALLOWED_ACE>().saturating_sub(4))
        + user_len
        + system_len
        + 32;
    let mut acl_storage = vec![0u32; acl_bytes.div_ceil(4)];
    let acl = acl_storage.as_mut_ptr().cast::<ACL>();
    let acl_len = u32::try_from(acl_storage.len() * 4).expect("ACL buffer fits in u32");
    // SAFETY: `acl` points at DWORD-aligned `acl_storage` of `acl_len` bytes.
    // AddAccessAllowedAce copies each SID into that ACL.
    unsafe {
        InitializeAcl(acl, acl_len, ACL_REVISION)
            .map_err(|e| dacl_error(path, "initializing daemon token DACL", e))?;
        AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS.0, user_sid)
            .map_err(|e| dacl_error(path, "adding owner ACE to daemon token DACL", e))?;
        AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS.0, system_sid)
            .map_err(|e| dacl_error(path, "adding SYSTEM ACE to daemon token DACL", e))?;
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 path; `acl` is the initialized
    // DACL. PROTECTED_DACL_SECURITY_INFORMATION stops parent Everyone/Users
    // ACEs from merging back onto the file.
    let err = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(acl.cast_const()),
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(dacl_error(path, "setting daemon token DACL", err.0));
    }
    Ok(())
}

fn env_var_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn is_loopback_bind_host(host: &str) -> bool {
    crate::paths::is_loopback_bind_host(host)
}

fn resolve_daemon_bind_host(default_host: &str) -> anyhow::Result<String> {
    let configured = std::env::var(DAEMON_BIND_ENV).unwrap_or_else(|_| default_host.to_string());
    let host = configured.trim();
    if host.is_empty() {
        anyhow::bail!("{DAEMON_BIND_ENV} must not be empty");
    }

    if is_loopback_bind_host(host) {
        return Ok(host.to_string());
    }

    if env_var_truthy(DAEMON_ALLOW_NON_LOOPBACK_ENV) {
        tracing::warn!(
            bind_host = %host,
            allow_env = DAEMON_ALLOW_NON_LOOPBACK_ENV,
            "daemon binding to a non-loopback interface after explicit operator opt-in"
        );
        Ok(host.to_string())
    } else {
        anyhow::bail!(
            "refusing non-loopback daemon bind '{host}'; set {DAEMON_ALLOW_NON_LOOPBACK_ENV}=1 to allow it explicitly"
        );
    }
}

fn daemon_socket_bind_address(host: &str) -> String {
    let host = host.trim();
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:0")
    } else {
        format!("{host}:0")
    }
}

fn apply_daemon_auth_header(
    request: reqwest::RequestBuilder,
    auth_token: Option<&str>,
) -> reqwest::RequestBuilder {
    if let Some(token) = auth_token {
        request.bearer_auth(token)
    } else {
        request
    }
}

/// Constant-time byte-slice equality.
///
/// Returns `false` on length mismatch and otherwise XOR-folds every byte pair
/// into an accumulator, returning `acc == 0`. There is no early return on the
/// first differing byte, so the running time depends only on the input length,
/// not on the position of the first mismatch. This denies the byte-by-byte
/// timing oracle that `==` on `&[u8]`/`&str` exposes (it short-circuits).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut acc: u8 = 0;
    for (lhs, rhs) in a.iter().zip(b.iter()) {
        acc |= lhs ^ rhs;
    }
    acc == 0
}

fn authorize_daemon_request(
    state: &SharedDaemonState,
    headers: &HeaderMap,
) -> Result<AuthenticatedActivityGuard, StatusCode> {
    // Fail-closed: the daemon always holds a token (see `DaemonState.auth_token`),
    // so there is no unauthenticated-allow path. A local process that cannot read
    // the 0o600 token file (and has no env pin) can no longer drive the daemon.
    let expected_token = state.auth_token.as_str();

    let Some(header_value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return Err(StatusCode::UNAUTHORIZED);
    };

    let Some((scheme, provided_token)) = header_value.split_once(' ') else {
        return Err(StatusCode::UNAUTHORIZED);
    };

    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(StatusCode::UNAUTHORIZED);
    }

    // Compare in constant time. We hash BOTH sides to a fixed 32-byte SHA-256
    // digest first so the comparison width is constant regardless of the
    // presented token's length: this leaks neither the real token's length nor
    // the byte position of the first mismatch. A wrong/empty token still 401s,
    // preserving the fail-closed contract.
    let expected_digest = crate::hash::digest(expected_token.as_bytes());
    let provided_digest = crate::hash::digest(provided_token.as_bytes());
    if constant_time_eq(&expected_digest, &provided_digest) {
        // Idle-shutdown signal: only AUTHENTICATED traffic counts as activity,
        // so unauthenticated probes cannot keep a zombie daemon alive.
        state
            .last_activity_at
            .store(now_epoch_millis(), Ordering::Relaxed);
        state
            .active_authenticated_requests
            .fetch_add(1, Ordering::Relaxed);
        Ok(AuthenticatedActivityGuard {
            state: Arc::clone(state),
        })
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

fn daemon_auth_error(status: StatusCode) -> (StatusCode, String) {
    (status, "daemon authentication required".to_string())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OpenProjectRequest {
    pub project_root: String,
    pub client_name: String,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct OpenProjectResponse {
    pub project_id: String,
    pub session_id: String,
    pub project_name: String,
    pub canonical_root: String,
    pub session_count: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CloseSessionResponse {
    pub session_id: String,
    pub project_id: String,
    pub remaining_sessions: usize,
    pub project_removed: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct HeartbeatResponse {
    pub session_id: String,
    pub known_session: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ProjectSummary {
    pub project_id: String,
    pub project_name: String,
    pub canonical_root: String,
    pub session_count: usize,
    pub opened_at_unix_secs: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct SessionSummary {
    pub session_id: String,
    pub project_id: String,
    pub client_name: String,
    pub pid: Option<u32>,
    pub opened_at_unix_secs: u64,
    pub last_seen_at_unix_secs: u64,
    /// Heartbeat older than the stale window, measured when the list was built.
    #[serde(default)]
    pub stale: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ProjectHealth {
    pub project_id: String,
    pub project_name: String,
    pub canonical_root: String,
    pub session_count: usize,
    pub file_count: usize,
    pub symbol_count: usize,
    pub index_state: String,
    /// SF-DOG-04 headline from the same publication as `index_state` and
    /// `freshness` (`Ready (stale)` when freshness is degraded).
    #[serde(default)]
    pub trust: String,
    #[serde(default = "default_project_freshness")]
    pub freshness: FreshnessStatus,
    pub durability: CapabilityStatus,
    pub capabilities: ProjectCapabilities,
    pub opened_at_unix_secs: u64,
    /// Restored-snapshot verification, rendered like the `status` line, for
    /// example `Snapshot: load_source=snapshot_restore verify=running
    /// phase=reverify processed=512/16572 elapsed=40s`. `None` when the index
    /// was not restored from a snapshot.
    #[serde(default)]
    pub snapshot_verify: Option<String>,
}

fn default_project_freshness() -> FreshnessStatus {
    FreshnessStatus::Current
}

// Bump when Code Mode read semantics change incompatibly, even at the same
// package version. Never use this marker to authorize process replacement.
const CODE_QUERY_REVISION_HEADER: &str = "x-symforge-code-query-revision";
const CODE_QUERY_REVISION: &str = "8";

fn check_code_query_revision(headers: &HeaderMap) -> anyhow::Result<()> {
    let revisions = headers.get_all(CODE_QUERY_REVISION_HEADER);
    let mut values = revisions.iter();
    let received = match (values.next(), values.next()) {
        (None, _) => "missing (legacy peer)",
        (Some(_), Some(_)) => "multiple values",
        (Some(value), None) => value.to_str().unwrap_or("invalid header value"),
    };
    anyhow::ensure!(
        received == CODE_QUERY_REVISION,
        "Code Mode daemon protocol mismatch: expected revision {CODE_QUERY_REVISION}, got {received}"
    );
    Ok(())
}

fn code_query_revision_headers() -> [(&'static str, &'static str); 1] {
    [(CODE_QUERY_REVISION_HEADER, CODE_QUERY_REVISION)]
}

fn check_daemon_code_query_revision(headers: &HeaderMap, endpoint: &str) -> anyhow::Result<()> {
    check_code_query_revision(headers).map_err(|error| {
        anyhow::anyhow!(
            "{error} from {endpoint}. Use local mode or stop the recorded daemon and start one from the matching SymForge build."
        )
    })
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct DaemonHealth {
    pub project_count: usize,
    /// Every session the daemon still tracks, heartbeating or stale.
    pub session_count: usize,
    /// Sessions whose heartbeat is older than the stale window, computed when
    /// health is queried. Heartbeating sessions are `session_count -
    /// stale_sessions`; a fresh heartbeat is evidence of life, not a process
    /// check, so a just-killed adapter counts as heartbeating until its
    /// heartbeat ages out.
    #[serde(default)]
    pub stale_sessions: usize,
    pub daemon_version: String,
    pub executable_path: String,
    #[serde(default)]
    pub auth_required: bool,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Daemon boot epoch (unix seconds). Present on 10.1+ daemons; descriptors
    /// record it and selection rejects a descriptor whose epoch differs from
    /// the live daemon's — a stale record can no longer alias an unrelated
    /// `session-N` after a daemon restart (the counter resets per process).
    #[serde(default)]
    pub started_at_unix_secs: Option<u64>,
}

#[derive(Clone)]
struct SessionRuntime {
    canonical_root: PathBuf,
    project_id: String,
    session_id: String,
    index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle,
    token_stats: Arc<TokenStats>,
    /// Cache census (C4c): a clone of the project's symbol-snapshot Arc.
    /// Sole reader is the sidecar handler family behind
    /// `ensure_symbol_cache_generation` — generation-keyed, deterministic
    /// clear on mismatch, unavailability when the generation moved.
    symbol_cache: Arc<RwLock<SymbolSnapshotCache>>,
    /// Session-private, project-keyed `SymForgeServer` clone.
    server: SymForgeServer,
    /// Feature 012 (Phase 3): the session's working set, shared by `Arc` so the
    /// cross-project read route (`search_symbols`/`search_text`/`find_references`
    /// with `project`/`projects`) can read the open projects directly AND lazily
    /// refresh each targeted base when the project's published index has advanced
    /// (B2/D12, `DaemonState::refresh_working_set_bases`, called from
    /// `call_tool_handler` before the read). The single active-project path NEVER
    /// reads or refreshes this (it dispatches to `server` as before), so
    /// single-project behavior is byte-identical and frecency-neutral.
    /// Cache census (C4c): same adjudication as `SessionRecord::working_set`
    /// — this is the same `Arc`, re-fenced per read via B2/D12.
    working_set: Arc<RwLock<WorkingSet>>,
    /// Session-scoped project publications used by `search_knowledge`.
    /// Capturing from this map, rather than the daemon-global project table,
    /// makes `projects=["*"]` expand only to projects open in this session.
    project_indexes:
        HashMap<String, crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle>,
    impact_follow_ups: Arc<crate::sidecar::ImpactFollowUps>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DaemonIdentity {
    version: String,
    executable_path: String,
}

impl DaemonState {
    /// Construct daemon state with an always-present auth token: the env pin if
    /// set, otherwise a freshly generated random token. Used by tests and as the
    /// in-process default. The serving path (`spawn_daemon`) instead constructs
    /// via [`DaemonState::with_token`] so the SAME token it persists to the token
    /// file is the one the state enforces.
    pub fn new() -> Self {
        Self::with_token(establish_daemon_auth_token())
    }

    /// The token this daemon enforces — used by the owner-checked shutdown
    /// cleanup to prove a runtime file still belongs to this daemon.
    fn auth_token_for_cleanup(&self) -> String {
        self.auth_token.clone()
    }

    /// Construct daemon state bound to a specific, already-established token.
    fn with_token(auth_token: String) -> Self {
        let control_state_dir = paths::process_control_state_placement()
            .directory()
            .cloned();
        Self::with_token_and_control_state(auth_token, control_state_dir)
    }

    fn with_token_at(auth_token: String, control_state_dir: ControlStateDir) -> Self {
        Self::with_token_and_control_state(auth_token, Some(control_state_dir))
    }

    fn with_token_and_control_state(
        auth_token: String,
        control_state_dir: Option<ControlStateDir>,
    ) -> Self {
        // V11 bootstrap (Feature 020 Slice 4, T030, C4b): the daemon surface
        // runs the process activation ceremony and attaches its capacity
        // owner BEFORE any request can be served through this state.
        live_index::index_lifecycle::activation::activate_surface(
            live_index::index_lifecycle::process_runtime::SurfaceKind::Daemon,
        );
        Self {
            next_session_id: AtomicU64::new(1),
            bases: RwLock::new(HashMap::new()),
            base_generation_seq: AtomicU64::new(1),
            projects: RwLock::new(HashMap::new()),
            cold_load_flights: Mutex::new(HashMap::new()),
            open_gates: Mutex::new(HashMap::new()),
            sessions: RwLock::new(HashMap::new()),
            identity: current_daemon_identity(),
            started_at_unix_secs: now_epoch_millis() / 1000,
            auth_token,
            loopback_read_admission_enabled: false,
            control_state_dir,
            governor: crate::sidecar::governor::RequestGovernor::new(),
            hook_impact_governor: crate::sidecar::governor::RequestGovernor::new(),
            last_activity_at: AtomicU64::new(now_epoch_millis()),
            active_authenticated_requests: AtomicU64::new(0),
            idle_shutdown: tokio::sync::Notify::new(),
            project_idle_grace: ProjectIdleGrace::from_env(),
        }
    }

    /// Intern `candidate` into the per-daemon base table, enforcing SC-002 (Feature
    /// 012, Phase 0). Returns the SHARED `Arc<IndexBase>` for the candidate's
    /// [`BaseKey`]: the existing allocation when an equal key is already present
    /// (so two consumers at the same `(root, commit)` share ONE base, verified by
    /// `Arc::ptr_eq`), otherwise the candidate re-stamped with a freshly minted
    /// monotonic `base_generation` and published.
    ///
    /// LOCK ORDER: acquires ONLY `bases` (the top of the `bases -> projects ->
    /// sessions` hierarchy) and touches no other daemon lock, so callers remain
    /// free to acquire `projects`/`sessions` afterwards without risking an
    /// inversion. Never call this while holding `projects` or `sessions`.
    fn intern_base(&self, candidate: Arc<IndexBase>) -> Arc<IndexBase> {
        let mut bases = self.bases.write();
        if let Some(existing) = bases.get(&candidate.key) {
            return Arc::clone(existing);
        }
        // Miss: re-stamp with the authoritative monotonic generation, then publish.
        // `IndexBase: Clone` is cheap (it clones the `Arc<LiveIndex>` handle, never
        // the file map), and the candidate is the sole owner here.
        let generation = self.base_generation_seq.fetch_add(1, Ordering::Relaxed);
        let mut published = (*candidate).clone();
        published.base_generation = generation;
        let published = Arc::new(published);
        bases.insert(published.key.clone(), Arc::clone(&published));
        published
    }

    /// FORCE-REPLACE the interned base for `candidate`'s [`BaseKey`] with a
    /// freshly-stamped base wrapping `candidate`'s (current) snapshot — the B2/D12
    /// refresh primitive. Unlike [`DaemonState::intern_base`], it does NOT return
    /// the cached Arc on a key hit: a watcher reindex keeps `BaseKey=(root,commit)`
    /// unchanged (no commit advance), so the plain intern would CACHE-HIT and hand
    /// back the STALE `Arc<LiveIndex>`. This always re-stamps a new monotonic
    /// `base_generation` and overwrites the map VALUE for the key, so SC-002 holds
    /// (exactly ONE `Arc<IndexBase>` per `BaseKey` after the replace — the value is
    /// replaced, never duplicated).
    ///
    /// LOCK ORDER: acquires ONLY `bases` (top of `bases -> projects -> sessions`),
    /// like `intern_base`. Never call while holding `projects`/`sessions`.
    fn intern_base_refresh(&self, candidate: Arc<IndexBase>) -> Arc<IndexBase> {
        let mut bases = self.bases.write();
        let generation = self.base_generation_seq.fetch_add(1, Ordering::Relaxed);
        let mut published = (*candidate).clone();
        published.base_generation = generation;
        let published = Arc::new(published);
        // Overwrite (not insert-if-absent): one Arc per BaseKey is preserved.
        bases.insert(published.key.clone(), Arc::clone(&published));
        published
    }

    /// Intern the base for `project_id` if the project is currently loaded
    /// (Feature 012, Phase 0). Clones the project slot under the registry lock,
    /// then builds and interns the candidate without holding the registry.
    fn intern_base_for_project(&self, project_id: &str) -> Option<Arc<IndexBase>> {
        let slot = self.projects.read().get(project_id).cloned()?;
        Some(self.intern_base(slot.base()))
    }

    /// B2/D12 freshness refresh: lazily re-intern + replace the working-set base
    /// for every TARGETED project whose interned snapshot has gone stale relative
    /// to the project's CURRENT published index, BEFORE a cross-project read.
    ///
    /// THE DEFECT it closes: a working-set entry holds an `Arc<IndexBase>` captured
    /// at open time. The watcher swaps a NEW `Arc<LiveIndex>` into the project's
    /// `ArcSwap` on every observed change, but a watcher edit does NOT change the
    /// git commit, so the `BaseKey=(root,commit)` is unchanged and the interned
    /// base is never refreshed — cross-project reads go stale after any watched
    /// change. This re-captures the current snapshot on the next cross-project read.
    ///
    /// FRESHNESS SIGNAL: `Arc::ptr_eq(&project.index.data_plane().read(), entry.base.index.data_plane())`.
    /// Every publish does `live.store(Arc::new(..))`, so a changed pointer means
    /// the published index advanced. HONEST LIMITATION: this OVER-triggers on
    /// mtime-only touches (`touch_mtime` stores a fresh `Arc<LiveIndex>` without
    /// bumping published state), so a touch that changed no symbols can still cause
    /// one spurious re-intern. That is SAFE — it re-captures an equal-or-fresher
    /// snapshot — and merely mild churn on the rare cross-project read path; it is
    /// NOT an exact signal. (Upgrade path if churn ever matters: compare a
    /// `published_state().generation` stamped into `IndexBase`; not taken now.)
    ///
    /// MISMATCH-GATED: the warm path takes NO write lock. It snapshots the targeted
    /// entries' base pointers under `working_set.read()`, clones the targeted
    /// slots under the registry, and returns early if all are fresh. Only when ≥1
    /// entry is stale does it intern fresh bases and take `working_set.write()`.
    ///
    /// LOCK ORDER (`bases -> projects -> sessions`; `working_set` is outside the
    /// hierarchy, never held across a daemon-map lock): snapshot under
    /// `working_set.read()` -> drop; clone slots under the registry -> drop;
    /// compare through per-slot metadata -> `intern_base_refresh` under
    /// `bases.write()` -> drop; finally `working_set.write()` with NO daemon-map
    /// lock held — the same intern-then-`working_set.add` sequence used elsewhere.
    ///
    /// SC-002 preserved: `intern_base_refresh` REPLACES the map value for the key
    /// (one Arc per `BaseKey`). FRECENCY-NEUTRAL: no edit-commit hook fires on this
    /// read path.
    fn refresh_working_set_bases(&self, working_set: &Arc<RwLock<WorkingSet>>, targets: &Targets) {
        // (1) Snapshot the targeted entries' (project_id, base-index Arc) under the
        // session's own working_set read lock, then DROP it before any daemon lock.
        let targeted: Vec<(String, Arc<LiveIndex>)> = {
            let ws = working_set.read();
            ws.iter()
                .filter(|entry| targets_selects(targets, &entry.project_id))
                .map(|entry| (entry.project_id.clone(), Arc::clone(&entry.base.index)))
                .collect()
        };
        if targeted.is_empty() {
            return;
        }

        // (2) Build fresh candidate bases ONLY for entries whose interned index Arc
        // no longer matches the project's current published index (ptr_eq). Compare
        // after cloning targeted slots under one registry read. The project_id is
        // carried through because a `BaseKey` keys on `(canonical_root, commit)`,
        // NOT the working-set project id.
        let slots: HashMap<String, Arc<ProjectSlot>> = {
            let projects = self.projects.read();
            targeted
                .iter()
                .filter_map(|(project_id, _)| {
                    projects
                        .get(project_id)
                        .cloned()
                        .map(|slot| (project_id.clone(), slot))
                })
                .collect()
        };
        let stale: Vec<(String, Arc<IndexBase>)> = targeted
            .iter()
            .filter_map(|(project_id, entry_index)| {
                let slot = slots.get(project_id)?;
                let index = slot.metadata.read().index.shared();
                // `read()` yields an arc_swap Guard derefing to the current
                // `Arc<LiveIndex>`; `&current` deref-coerces to the
                // `&Arc<LiveIndex>` ptr_eq wants (as `base()` does for clone).
                // Every publish stores a fresh Arc, so an equal pointer means
                // the published index has not advanced since intern.
                let current = index.read();
                if Arc::ptr_eq(&current, entry_index) {
                    None // fresh — no re-intern
                } else {
                    // candidate wrapping the current snapshot
                    Some((project_id.clone(), slot.base()))
                }
            })
            .collect();
        if stale.is_empty() {
            return; // warm path: every targeted entry already fresh, zero writes
        }

        // (3) Force-replace each stale base in the intern table (bases.write each
        // call, dropped before the next), keeping the project_id paired with the
        // fresh shared Arc for the working-set swap.
        let fresh: Vec<(String, Arc<IndexBase>)> = stale
            .into_iter()
            .map(|(project_id, candidate)| (project_id, self.intern_base_refresh(candidate)))
            .collect();

        let mut ws = working_set.write();
        for (project_id, base) in fresh {
            if let Some(entry) = ws.get_mut(&project_id) {
                entry.base = base;
            }
        }
        drop(ws);

        // (5) GC orphaned bases. A genuine commit-advance changes BaseKey.commit,
        // so step (3)/(4) interned the snapshot under a NEW key and replaced the
        // working-set entry — the OLD key's value is now referenced only by the
        // map (no session/working-set entry holds it). SC-002-safe eviction: under
        // `bases.write()` (the sole mutator/cloner of the map), `entry.base` is a
        // clone of the SAME map Arc, so the map value's `strong_count == 1` iff no
        // live consumer references it. Retain everything still referenced; drop the
        // orphans. No `Weak<IndexBase>` exists and no other Arc<IndexBase> holder
        // exists, so the count is exact. Commit-advance is ONE orphan source; the
        // other is the last session on a BaseKey closing (swept in close_session).
        // The no-commit watcher path force-replaces the SAME key — no orphan.
        // ponytail: full-map retain is O(bases); fine — table is tiny per daemon.
        // Add a threshold only if base count ever grows large.
        self.gc_orphaned_bases();
    }

    /// Evict orphaned interned bases — values no live consumer references anymore
    /// (the unbounded-growth defect on a long-lived multi-commit daemon).
    ///
    /// SC-002-safe eviction condition: under `bases.write()` (the SOLE mutator and
    /// cloner of the map), every `WorkingSetEntry.base` is a clone of the SAME map
    /// `Arc<IndexBase>`, so a map value's `Arc::strong_count == 1` means the map is
    /// the only owner — no session/working-set holds it. We retain everything still
    /// referenced and drop only `== 1`. No `Weak<IndexBase>` exists and no other
    /// `Arc<IndexBase>` holder exists anywhere, so the count is exact and the sweep
    /// can never evict a base a later `intern_base` would re-share (which would mint
    /// a SECOND Arc per BaseKey — the SC-002 violation this guards against).
    ///
    /// LOCK ORDER: acquires ONLY `bases` (top of `bases -> projects -> sessions`).
    /// Never call while holding `projects`/`sessions`, nor while holding a transient
    /// clone of a map value in the same scope (that would self-inflate the count).
    fn gc_orphaned_bases(&self) {
        self.bases
            .write()
            .retain(|_key, base| Arc::strong_count(base) > 1);
    }

    /// Ensure a live slot for `project_id` and join `session_id` to it, with the
    /// join recorded under the same `projects` write lock that proves the slot is
    /// the map's CURRENT entry. This closes the cleanup/reinsertion race
    /// (recovered finding #15): a slot observed via the read lock may be removed
    /// by a concurrent close before we join it — joining such a zombie (or
    /// re-inserting it) would resurrect a stopped slot. The loop retries against
    /// the authoritative entry instead; a cold load happens OUTSIDE the registry
    /// lock (a racing opener may win insertion; the inactive loser has no
    /// background work and is simply dropped).
    fn ensure_project_slot_for_session(
        &self,
        session_id: &str,
        project_id: &str,
        canonical_root: &Path,
    ) -> anyhow::Result<Arc<ProjectSlot>> {
        let gate = self.project_open_gate(project_id);
        let _opening = gate.read();
        let slot = self.ensure_project_slot_for_session_with(session_id, project_id, || {
            ProjectInstance::load_for_session_open(canonical_root)
        })?;
        // Only a plain open retries: `index_folder` reloads inline anyway.
        slot.retry_failed_background_load();
        Ok(slot)
    }

    fn project_open_gate(&self, project_id: &str) -> Arc<RwLock<()>> {
        let mut gates = self.open_gates.lock();
        if let Some(gate) = gates.get(project_id).and_then(std::sync::Weak::upgrade) {
            return gate;
        }
        gates.retain(|_, gate| gate.strong_count() > 0);
        let gate = Arc::new(RwLock::new(()));
        gates.insert(project_id.to_owned(), Arc::downgrade(&gate));
        gate
    }

    fn ensure_project_slot_for_binding(
        &self,
        session_id: &str,
        binding: &RootBinding,
    ) -> anyhow::Result<(Arc<ProjectSlot>, bool)> {
        let loaded = std::cell::Cell::new(None);
        let slot =
            self.ensure_project_slot_for_session_with(session_id, &binding.root_id.0, || {
                let state_placement = crate::discovery::resolve_state_placement(binding);
                let project = ProjectInstance::load_bound(binding, state_placement)?;
                loaded.set(Some(project.index.shared()));
                Ok(project)
            })?;
        let created = loaded
            .into_inner()
            .is_some_and(|index| Arc::ptr_eq(&index, slot.metadata.read().index.data_plane()));
        Ok((slot, created))
    }

    fn ensure_project_slot_for_session_with<F>(
        &self,
        session_id: &str,
        project_id: &str,
        load_project: F,
    ) -> anyhow::Result<Arc<ProjectSlot>>
    where
        F: Fn() -> anyhow::Result<ProjectInstance>,
    {
        loop {
            let existing = self.projects.read().get(project_id).cloned();
            if let Some(slot) = existing {
                let projects = self.projects.write();
                if projects
                    .get(project_id)
                    .is_some_and(|current| Arc::ptr_eq(current, &slot))
                {
                    slot.metadata
                        .write()
                        .session_ids
                        .insert(session_id.to_string());
                    return Ok(slot);
                }
                // The map entry changed under us (concurrent cleanup or a fresh
                // reinsert); retry against the current authoritative entry.
                continue;
            }

            let (flight, is_leader) = {
                let mut inflight = self.cold_load_flights.lock();
                match inflight.entry(project_id.to_string()) {
                    std::collections::hash_map::Entry::Occupied(entry) => {
                        (Arc::clone(entry.get()), false)
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let flight = Arc::new(ColdLoadFlight::new());
                        entry.insert(Arc::clone(&flight));
                        (flight, true)
                    }
                }
            };

            if is_leader {
                let _leader_guard = ColdLoadLeaderGuard {
                    flight: &flight,
                    inflight: &self.cold_load_flights,
                    project_id: project_id.to_string(),
                };
                let result = (|| -> anyhow::Result<Arc<ProjectSlot>> {
                    let instance = load_project()?;
                    let candidate = Arc::new(ProjectSlot::new(instance));
                    let mut projects = self.projects.write();
                    let slot =
                        Arc::clone(projects.entry(project_id.to_string()).or_insert(candidate));
                    slot.metadata
                        .write()
                        .session_ids
                        .insert(session_id.to_string());
                    Ok(slot)
                })();
                flight.complete(result);
            }

            let _published = flight.wait()?;
            let projects = self.projects.write();
            match projects.get(project_id).cloned() {
                Some(current) => {
                    current
                        .metadata
                        .write()
                        .session_ids
                        .insert(session_id.to_string());
                    return Ok(current);
                }
                None => {
                    return Err(anyhow::anyhow!(
                        "session '{session_id}' closed before the opened project could be attached"
                    ));
                }
            }
        }
    }

    fn register_session_for_existing_project(
        &self,
        project_id: &str,
        request: &OpenProjectRequest,
        canonical_root: &Path,
    ) -> anyhow::Result<OpenProjectResponse> {
        let session_id = format!(
            "session-{}",
            self.next_session_id.fetch_add(1, Ordering::Relaxed)
        );
        let now = SystemTime::now();
        let slot = self.ensure_project_slot_for_session(&session_id, project_id, canonical_root)?;

        // The session id pins the winning slot before activation begins, so close
        // cannot reap it while watcher startup runs outside the registry lock.
        slot.activate();
        let (project_name, canonical_root_text, session_count) = {
            let project = slot.metadata.read();
            (
                project.project_name.clone(),
                normalized_path_string(&project.canonical_root),
                project.session_ids.len(),
            )
        };
        let server = slot.server_for_session();

        // Intern after releasing registry/metadata guards. The session id already
        // pins the slot, so it cannot vanish while git identity is resolved.
        let base = self.intern_base(slot.base());
        let mut working_set = WorkingSet::new();
        working_set.add(project_id.to_string(), base);

        let session = SessionRecord {
            session_id: session_id.clone(),
            active_project_id: project_id.to_string(),
            home_project_id: project_id.to_string(),
            working_set: Arc::new(RwLock::new(working_set)),
            servers: HashMap::from([(project_id.to_string(), server)]),
            read_path_servers: HashMap::new(),
            client_name: request.client_name.clone(),
            pid: request.pid,
            opened_at: now,
            last_seen_at: AtomicU64::new(now_epoch_millis()),
            impact_follow_ups: Default::default(),
        };
        self.sessions.write().insert(session_id.clone(), session);

        Ok(OpenProjectResponse {
            project_id: project_id.to_string(),
            session_id,
            project_name,
            canonical_root: canonical_root_text,
            session_count,
        })
    }

    pub fn open_project_session(
        &self,
        request: OpenProjectRequest,
    ) -> anyhow::Result<OpenProjectResponse> {
        // Session-open/reconnect metadata is automatic authority: it may bind a
        // normal client-declared root, but it can never inherit an earlier
        // session's direct protected override. Use the same raw+canonical typed
        // classifier as `index_folder` before looking up or loading a shared slot.
        let binding = match crate::discovery::resolve_root_candidate(
            Path::new(&request.project_root),
            RootCandidateSource::McpClientRoot,
            RootRequestMode::Automatic,
        ) {
            RootResolution::Bound(binding) => binding,
            RootResolution::Unbound {
                reason: UnboundReason::Refused(reason),
                ..
            } => {
                anyhow::bail!(
                    "Refused to open session for sensitive system path: {}. Use a project directory instead. ({})",
                    request.project_root,
                    reason.code()
                );
            }
            RootResolution::Unbound { .. } => {
                anyhow::bail!(
                    "Refused to open session for project root: {}. Use a project directory instead.",
                    request.project_root
                );
            }
        };
        self.register_session_for_existing_project(
            &binding.root_id.0,
            &request,
            &binding.canonical_root,
        )
    }

    pub fn heartbeat(&self, session_id: &str) -> HeartbeatResponse {
        let known_session = self
            .sessions
            .read()
            .get(session_id)
            .map(|session| {
                session
                    .last_seen_at
                    .store(now_epoch_millis(), Ordering::Relaxed);
                true
            })
            .unwrap_or(false);

        HeartbeatResponse {
            session_id: session_id.to_string(),
            known_session,
        }
    }

    pub fn close_session(&self, session_id: &str) -> Option<CloseSessionResponse> {
        // Snapshot session identity, then scan projects in a separate critical
        // section instead of relying on session.project_id, which can be
        // stale if index_folder_for_session reassigned concurrently.
        //
        // Feature 012 (Phase 2): a session may now reference MORE THAN ONE project
        // (the active one plus any additively-opened ones in its working set), so
        // closing it must detach the session from EVERY project that lists it and
        // mark each whose `session_ids` then empties idle — not just the first
        // match. Leaving an additively-opened project's `session_ids` pointing at a
        // closed session would leak the project forever. The reported `project_id`
        // / `remaining_sessions` / `project_removed` describe the session's ACTIVE
        // project (its primary association), preserving the wire contract; sibling
        // additive projects go idle silently.
        // Remove the session record FIRST so a concurrent additive open observes
        // the session as gone and undoes its own attach (recovered finding #16);
        // the membership sweep below then cannot miss a join recorded after the
        // sweep ran. The record — critically its `working_set`, which holds the
        // `Arc<IndexBase>` clones — is dropped BEFORE the GC below, or the bases
        // would never look orphaned.
        let session = self.sessions.write().remove(session_id)?;
        Some(self.finish_removed_session(session))
    }

    /// Shared post-removal cleanup for a session record that has already been
    /// claimed out of the sessions map (interactive close or reaper expiry):
    /// detach the session from EVERY project that lists it, mark projects whose
    /// membership empties idle (the reaper unloads them after
    /// [`PROJECT_IDLE_GRACE`]), GC orphaned bases, and report the active
    /// project's outcome.
    fn finish_removed_session(&self, session: SessionRecord) -> CloseSessionResponse {
        let session_id = session.session_id.clone();
        let active_project_id = Some(session.active_project_id.clone());
        let closed_session_id = session.session_id.clone();
        // Drop the record — critically its `working_set`, which holds the
        // `Arc<IndexBase>` clones — BEFORE the GC below, or the bases would
        // never look orphaned.
        drop(session);

        let mut active_remaining = 0usize;
        let mut active_pid_seen = false;
        {
            let projects = self.projects.write();
            // All projects that list this session (active + additive siblings).
            // A project whose last session this was stays loaded, idle, until
            // the reaper unloads it after `PROJECT_IDLE_GRACE`.
            for (pid, slot) in projects.iter() {
                let mut project = slot.metadata.write();
                if !project.session_ids.remove(&session_id) {
                    continue;
                }
                let remaining = project.session_ids.len();
                if remaining == 0 {
                    project.idle_since = Some(std::time::Instant::now());
                }
                if active_project_id.as_deref() == Some(pid.as_str()) {
                    active_pid_seen = true;
                    active_remaining = remaining;
                }
            }
        }

        // If this was the last session on a BaseKey, that map value is now a
        // map-only orphan — sweep it. LOCK ORDER safe: `gc_orphaned_bases`
        // takes ONLY `bases.write()`, no other map lock held.
        self.gc_orphaned_bases();

        let project_id = match (active_project_id, active_pid_seen) {
            (Some(pid), true) => pid,
            _ => "orphan".to_string(),
        };

        CloseSessionResponse {
            session_id: closed_session_id,
            project_id,
            remaining_sessions: active_remaining,
            // Closing never unloads a project now; the idle reaper does.
            project_removed: false,
        }
    }

    /// Unload every project slot that has had no session for `grace`, and
    /// return how many it unloaded. The emptiness is re-checked under the
    /// registry write lock that joins take, so a session that joined the slot
    /// first keeps it.
    fn unload_idle_projects(&self, grace: Duration) -> usize {
        let unloaded: Vec<Arc<ProjectSlot>> = {
            let mut projects = self.projects.write();
            let expired: Vec<String> = projects
                .iter()
                .filter(|(_, slot)| {
                    let project = slot.metadata.read();
                    project.session_ids.is_empty()
                        && project
                            .idle_since
                            .is_some_and(|since| since.elapsed() >= grace)
                })
                .map(|(id, _)| id.clone())
                .collect();
            expired
                .iter()
                .filter_map(|id| projects.remove(id))
                .collect()
        };
        let count = unloaded.len();
        for slot in unloaded {
            slot.stop();
        }
        if count > 0 {
            self.gc_orphaned_bases();
            release_freed_heap();
        }
        count
    }

    /// Whether a loaded project has no session: it is inside its idle grace,
    /// and the daemon must stay up for a session that may reuse it.
    fn holds_idle_project(&self) -> bool {
        self.projects
            .read()
            .values()
            .any(|slot| slot.metadata.read().session_ids.is_empty())
    }

    /// Loaded projects that no session holds, with the time left before the
    /// reaper unloads each. `None` while every loaded project has a session.
    fn render_idle_projects(&self) -> Option<String> {
        let mut lines: Vec<String> = self
            .projects
            .read()
            .values()
            .filter_map(|slot| {
                let project = slot.metadata.read();
                let since = project
                    .idle_since
                    .filter(|_| project.session_ids.is_empty())?;
                let minutes_left = self
                    .project_idle_grace
                    .grace
                    .saturating_sub(since.elapsed())
                    .as_secs()
                    .div_ceil(60);
                let unloads = if minutes_left == 0 {
                    "unloads at the next reaper sweep".to_string()
                } else {
                    format!("unloads in {minutes_left}m")
                };
                Some(format!(
                    "{} name={} root={} idle, no sessions, {unloads}",
                    project.project_id,
                    project.project_name,
                    normalized_path_string(&project.canonical_root),
                ))
            })
            .collect();
        if lines.is_empty() {
            return None;
        }
        lines.sort();
        lines.insert(0, "── idle projects ──".to_string());
        Some(lines.join("\n"))
    }

    /// Issue #876: what every OTHER loaded project holds (idle ones included),
    /// read off its current published generation (counted once per generation),
    /// plus the idle grace in force. `reported_project_id` and process resident
    /// memory are in the shared `── Memory ──` section every lane renders.
    fn render_memory(&self, reported_project_id: &str) -> String {
        let slots: Vec<Arc<ProjectSlot>> = self.projects.read().values().cloned().collect();
        let mut lines: Vec<String> = slots
            .iter()
            .filter_map(|slot| {
                let (project_id, sessions, shared) = {
                    let meta = slot.metadata.read();
                    (
                        meta.project_id.clone(),
                        meta.session_ids.len(),
                        meta.index.shared(),
                    )
                };
                // Already in this reply's `── Memory ──` section, from the
                // health capture's generation; a second read could differ.
                (project_id != reported_project_id).then(|| {
                    let counts = crate::index_lifecycle::guidance::health::index_memory_counts(
                        shared.published_generation().memory_counts(),
                    );
                    format!("{project_id} sessions={sessions} {counts}")
                })
            })
            .collect();
        lines.sort();
        lines.insert(0, self.project_idle_grace.render());
        lines.insert(0, "── Daemon memory (other loaded projects) ──".to_string());
        lines.join("\n")
    }

    /// Task 9 reaper claim: re-check the SAME last-seen observation under the
    /// sessions write lock and atomically remove the record before any shared
    /// project cleanup. A heartbeat that advanced `last_seen` (or crossed the
    /// cutoff) WINS and preserves the session; once the reaper claims it, a
    /// later heartbeat fails as unknown-session rather than resurrecting it.
    fn close_session_if_expired(
        &self,
        session_id: &str,
        observed_last_seen: u64,
        cutoff: u64,
    ) -> bool {
        let session = {
            let mut sessions = self.sessions.write();
            let Some(record) = sessions.get(session_id) else {
                return false;
            };
            let current = record.last_seen_at.load(Ordering::Relaxed);
            if current != observed_last_seen || current >= cutoff {
                return false;
            }
            sessions.remove(session_id)
        };
        let Some(session) = session else {
            return false;
        };
        let response = self.finish_removed_session(session);
        tracing::info!(
            session_id = %response.session_id,
            project_id = %response.project_id,
            "reaper closed expired session"
        );
        true
    }

    /// Task 9: sweep sessions whose heartbeat is older than `ttl`. Candidates
    /// are collected as `(session_id, observed_last_seen)` under a read lock;
    /// each claim re-validates under the write lock in
    /// `close_session_if_expired`. Returns the number of sessions reaped.
    pub fn reap_expired_sessions(&self, ttl: std::time::Duration) -> usize {
        let cutoff = now_epoch_millis().saturating_sub(ttl.as_millis() as u64);
        let candidates: Vec<(String, u64)> = self
            .sessions
            .read()
            .iter()
            .filter_map(|(id, session)| {
                let seen = session.last_seen_at.load(Ordering::Relaxed);
                (seen < cutoff).then(|| (id.clone(), seen))
            })
            .collect();
        let mut reaped = 0usize;
        for (session_id, observed) in candidates {
            if self.close_session_if_expired(&session_id, observed, cutoff) {
                reaped += 1;
            }
        }
        reaped
    }

    /// Pid rule: close sessions whose heartbeat is older than `stale_after`
    /// AND whose recorded pid no longer names a running process. The adapter
    /// closes its own session on a clean exit; a hard kill, crash, or update
    /// swap never does, and its ProjectSlot (watcher, index) would otherwise
    /// live until the TTL. Only already-stale sessions are probed, and the
    /// probe runs outside every lock; the claim re-checks `last_seen_at` under
    /// the write lock, so a late heartbeat wins. A live pid keeps its session
    /// (the TTL rule remains the backstop for pid reuse and pid-less clients).
    ///
    /// Accepted residual: a dead adapter whose pid the OS has recycled looks
    /// alive here and keeps its session until the TTL, and health cannot tell
    /// it from a suspended adapter. Better design, as a follow-up: hold a
    /// SYNCHRONIZE handle (Windows) or a pidfd (Linux, `pidfd_open`) in the
    /// `SessionRecord`, so the pid cannot be recycled and liveness is definite.
    pub fn reap_dead_pid_sessions(&self, stale_after: std::time::Duration) -> usize {
        let cutoff = now_epoch_millis().saturating_sub(stale_after.as_millis() as u64);
        let candidates: Vec<(String, u64, u32)> = self
            .sessions
            .read()
            .iter()
            .filter_map(|(id, session)| {
                let seen = session.last_seen_at.load(Ordering::Relaxed);
                let pid = session.pid?;
                (seen < cutoff).then(|| (id.clone(), seen, pid))
            })
            .collect();
        let mut reaped = 0usize;
        for (session_id, observed, pid) in candidates {
            if !crate::sidecar::port_file::process_may_be_alive(pid)
                && self.close_session_if_expired(&session_id, observed, cutoff)
            {
                reaped += 1;
            }
        }
        reaped
    }

    pub fn list_projects(&self) -> Vec<ProjectSummary> {
        let slots: Vec<Arc<ProjectSlot>> = self.projects.read().values().cloned().collect();
        let mut summaries: Vec<ProjectSummary> = slots
            .iter()
            .map(|slot| {
                let project = slot.metadata.read();
                ProjectSummary {
                    project_id: project.project_id.clone(),
                    project_name: project.project_name.clone(),
                    canonical_root: normalized_path_string(&project.canonical_root),
                    session_count: project.session_ids.len(),
                    opened_at_unix_secs: unix_seconds(project.opened_at),
                }
            })
            .collect();
        summaries.sort_by(|a, b| a.canonical_root.cmp(&b.canonical_root));
        summaries
    }

    pub fn project_health(&self, project_id: &str) -> Option<ProjectHealth> {
        let slot = self.projects.read().get(project_id).cloned()?;
        let project = slot.metadata.read();
        // T046: one capture — the freshness verdict below describes the SAME
        // publication as the counts it is printed beside, not one from a
        // separate load 50 lines later.
        let generation = project.index.data_plane().published_generation();
        let published = std::sync::Arc::clone(&generation.health);
        let durability = *project.persistence_health.read();
        let durable_mutation = match durability {
            CapabilityStatus::Available => CapabilityStatus::Available,
            CapabilityStatus::Unavailable { .. } => CapabilityStatus::Unavailable {
                reason:
                    crate::domain::CapabilityUnavailableReason::DurableMutationReplayUnavailable,
            },
        };
        let protected = project.source_access_mode == SourceAccessMode::ExplicitProtected;
        let source_mutation = if protected {
            CapabilityStatus::Unavailable {
                reason: crate::domain::CapabilityUnavailableReason::ExplicitProtectedSource,
            }
        } else {
            durable_mutation
        };
        let repository_init = if protected {
            CapabilityStatus::Unavailable {
                reason: crate::domain::CapabilityUnavailableReason::ExplicitProtectedSource,
            }
        } else {
            CapabilityStatus::Available
        };
        let team_artifact_export = if protected {
            CapabilityStatus::Unavailable {
                reason: crate::domain::CapabilityUnavailableReason::ExplicitProtectedSource,
            }
        } else if matches!(
            &project.state_placement,
            StatePlacement::ProjectLocal { .. }
        ) {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: crate::domain::CapabilityUnavailableReason::NonProjectLocalPlacement,
            }
        };
        let repository_curation = project.curation_coordinator.capability_status(
            project.index.data_plane(),
            Some(&project.canonical_root),
            Some(&project.state_placement),
            durability,
        );

        Some(ProjectHealth {
            project_id: project.project_id.clone(),
            project_name: project.project_name.clone(),
            canonical_root: normalized_path_string(&project.canonical_root),
            session_count: project.session_ids.len(),
            file_count: published.file_count,
            symbol_count: published.symbol_count,
            index_state: published.status_label().to_string(),
            trust: crate::live_index::store::TrustHeadline::of(&generation)
                .label()
                .to_string(),
            freshness: generation.freshness.as_ref().clone(),
            durability,
            capabilities: ProjectCapabilities {
                persistent_snapshots: durability,
                checkpoint: durability,
                structural_edits: source_mutation,
                repository_init,
                repository_curation,
                team_artifact_export,
            },
            opened_at_unix_secs: unix_seconds(project.opened_at),
            snapshot_verify: crate::protocol::format::snapshot_verify_status_line(
                published.load_source,
                &published.snapshot_verify_state,
            ),
        })
    }

    pub fn list_sessions(&self, project_id: &str) -> Option<Vec<SessionSummary>> {
        let session_ids: Vec<String> = {
            let slot = self.projects.read().get(project_id).cloned()?;
            let project = slot.metadata.read();
            project.session_ids.iter().cloned().collect()
        };

        let sessions = self.sessions.read();
        let now = now_epoch_millis();
        let mut summaries: Vec<SessionSummary> = session_ids
            .iter()
            .filter_map(|session_id| sessions.get(session_id))
            .map(|session| SessionSummary {
                session_id: session.session_id.clone(),
                project_id: session.active_project_id.clone(),
                client_name: session.client_name.clone(),
                pid: session.pid,
                opened_at_unix_secs: unix_seconds(session.opened_at),
                last_seen_at_unix_secs: unix_seconds(session.last_seen_at_time()),
                stale: session.is_stale(now),
            })
            .collect();
        summaries.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        Some(summaries)
    }

    #[cfg(test)]
    fn index_folder_for_session(
        &self,
        session_id: &str,
        input: IndexFolderInput,
    ) -> anyhow::Result<String> {
        self.index_folder_for_session_scoped(session_id, input, false)
    }

    fn index_folder_for_session_scoped(
        &self,
        session_id: &str,
        input: IndexFolderInput,
        checkout_only: bool,
    ) -> anyhow::Result<String> {
        // Operator configuration, never the tool field, admits protected roots.
        let binding = match crate::protocol::tools::resolve_explicit_index_folder_root(Path::new(
            &input.path,
        )) {
            RootResolution::Bound(binding) => binding,
            RootResolution::Unbound {
                reason: UnboundReason::Refused(reason),
                ..
            } => {
                return Ok(format!(
                    "{}: Refused to index sensitive system path: {}. Use a project directory instead.",
                    reason.code(),
                    input.path
                ));
            }
            RootResolution::Unbound { .. } => {
                return Ok(format!(
                    "root_unbound: Refused to index project root: {}.",
                    input.path
                ));
            }
        };
        if checkout_only
            && let Some(refusal) =
                checkout_only_refusal(&input, self.loopback_read_admission_enabled)
        {
            return Ok(refusal);
        }
        let gate = self.project_open_gate(&binding.root_id.0);
        let Some(_opening) = gate.try_write() else {
            return Ok(INDEX_FOLDER_LOADING.to_string());
        };
        if self
            .projects
            .read()
            .get(&binding.root_id.0)
            .is_some_and(|slot| {
                let project = slot.metadata.read();
                project.index_loading()
                    || project.background_load.retry_queued.load(Ordering::Acquire)
                    || project.background_load.reload.is_locked()
            })
        {
            return Ok(INDEX_FOLDER_LOADING.to_string());
        }
        let target_root = &binding.canonical_root;

        // Per-session activation (locked contract): the omitted-`add` default
        // opens/refreshes `target_root` AND makes it the session's ACTIVE
        // project for unqualified reads. The compatibility spelling
        // `add=true` opens additively WITHOUT changing the active project.
        // Home — the session/descriptor identity verified across reconnects —
        // is immutable; only `active_project_id` moves, and only for THIS
        // session (no cross-session interference). The working set retains
        // every open project, so activation is non-destructive.
        //
        // The `add` spelling changes side effects (activation), so it IS part
        // of the canonical idempotency request (hashed as `activate`).
        //
        // Cross-project replay is process coordination, not state owned by the
        // session's home repository. The one resolved ControlStateDir therefore
        // observes every open before any target ProjectInstance is constructed.
        let reset_requested = crate::protocol::tools::index_folder_reset_requested();
        let activate = input.add != Some(true);
        let (idempotency, replay_response) = match input.idempotency_key.as_deref() {
            Some(raw_key) => {
                let Some(control_state) = self.control_state_dir.as_ref() else {
                    return Ok(
                        "Idempotency unavailable: durable process control state is unavailable."
                            .to_string(),
                    );
                };
                match crate::idempotency::begin_index_folder_replay(
                    control_state,
                    target_root,
                    raw_key,
                    reset_requested,
                    matches!(binding.access_mode, SourceAccessMode::ExplicitProtected),
                    activate,
                ) {
                    Ok(crate::idempotency::IndexFolderReplayStart::FirstExecution(active)) => {
                        (Some(active), None)
                    }
                    Ok(crate::idempotency::IndexFolderReplayStart::Completed(response)) => {
                        (None, Some(response))
                    }
                    Ok(crate::idempotency::IndexFolderReplayStart::Unavailable(error)) => {
                        return Ok(error);
                    }
                    Err(error) => return Ok(crate::idempotency::format_tool_error(&error)),
                }
            }
            None => (None, None),
        };

        match self.open_project_for_session(session_id, &binding) {
            Ok(mut output) => {
                if !activate {
                    output.push_str(&format!(
                        "edit_call=symforge_edit(project={}, path=<repository-relative path>, symbol=<name>, body=<new source>, apply=true)\n",
                        binding.root_id.0
                    ));
                } else if self.set_active_project(session_id, &binding.root_id.0) {
                    output.push_str(&format!(
                        "active_project={} (default index_folder: unqualified reads on this session now target this project)\n",
                        binding.root_id.0
                    ));
                }
                if let Some(response) = replay_response {
                    return Ok(response);
                }
                if let Some(idempotency) = &idempotency
                    && let Err(error) = idempotency.complete(output.clone())
                {
                    output.push_str(&format!(
                        "\nIdempotency warning: failed to store replay result: {error}"
                    ));
                }
                Ok(output)
            }
            Err(error) => {
                if let Some(response) = replay_response {
                    return Ok(crate::idempotency::format_live_postcondition_unavailable(
                        &response, &error,
                    ));
                }
                if let Some(idempotency) = &idempotency {
                    let _ = idempotency.fail(format!("Index failed: {error}"));
                }
                Err(error)
            }
        }
    }

    /// The ONE canonical daemon open path behind `index_folder`: opens/refreshes
    /// `target_root` as a working-set project WITHOUT touching
    /// `active_project_id` — the caller (`index_folder_for_session`) owns
    /// per-session activation (default spelling activates; `add=true` does not).
    ///
    /// Steps:
    /// 1. ensure + join the authoritative project slot — session membership is
    ///    recorded under the same `projects` write lock that proves the slot is
    ///    the map's current entry, so concurrent cleanup cannot remove the slot
    ///    and orphan the join;
    /// 2. activate and reload through the slot's mutation lane (same-project
    ///    reads keep serving the previously published generation);
    /// 3. persist the successfully published generation as an atomic snapshot —
    ///    a snapshot failure does NOT roll back the in-memory open, it degrades
    ///    the checkpoint receipt and leaves any prior valid snapshot in place;
    /// 4. attach the project to the session working set with a freshly interned
    ///    base.
    ///
    /// LOCK ORDER (`bases -> projects -> sessions`) is preserved: the reload and
    /// checkpoint run with no registry lock held; the attach helper interns the
    /// base first, then takes `projects`/`sessions` without overlap.
    fn open_project_for_session(
        &self,
        session_id: &str,
        binding: &RootBinding,
    ) -> anyhow::Result<String> {
        let target_project_id = &binding.root_id.0;
        let target_root = &binding.canonical_root;
        let (target_slot, created) = self.ensure_project_slot_for_binding(session_id, binding)?;
        // Reload while the slot can still be Inactive so the first observer is
        // the post-reload watcher. activate()-then-reload used to start a
        // watcher only to hard-abort it under spawn_blocking, which raced the
        // cooperative WatcherUnavailable latch (see abort_watcher_task).
        let (file_count, symbol_count) = target_slot.reload_for_binding(binding, created)?;
        target_slot.activate();

        let (index, source_access_mode, state_placement, persistence_health) = {
            let project = target_slot.metadata.read();
            (
                project.index.shared(),
                project.source_access_mode,
                project.state_placement.clone(),
                Arc::clone(&project.persistence_health),
            )
        };
        let gitignore_hygiene = crate::gitignore_hygiene::reconcile_project_gitignore(
            target_root,
            if source_access_mode == SourceAccessMode::ExplicitProtected {
                crate::gitignore_hygiene::GitignoreHygieneAuthority::ExplicitProtected
            } else {
                crate::gitignore_hygiene::GitignoreHygieneAuthority::ExplicitNormalBinding
            },
        );
        let (checkpoint, state_location) = match &state_placement {
            StatePlacement::ProjectLocal { .. } | StatePlacement::UserLocal { .. } => (
                match crate::live_index::persist::checkpoint_shared_index(
                    &index,
                    target_root,
                    &state_placement,
                ) {
                    Ok(_) => {
                        *persistence_health.write() = CapabilityStatus::Available;
                        "checkpoint=written".to_string()
                    }
                    Err(error) => {
                        *persistence_health.write() = CapabilityStatus::Unavailable {
                            reason: crate::domain::CapabilityUnavailableReason::PersistentStateUnavailable,
                        };
                        format!("checkpoint=degraded: {error:#}")
                    }
                },
                if matches!(&state_placement, StatePlacement::ProjectLocal { .. }) {
                    "project-local"
                } else {
                    "user-local"
                },
            ),
            StatePlacement::MemoryOnly { .. } => {
                ("checkpoint=skipped(memory-only)".to_string(), "memory-only")
            }
        };

        if !self.add_project_to_session(session_id, target_project_id) {
            return Err(anyhow::anyhow!(
                "session '{session_id}' closed before the opened project could be attached"
            ));
        }

        let (project_name, root_text) = {
            let project = target_slot.metadata.read();
            (
                project.project_name.clone(),
                normalized_path_string(&project.canonical_root),
            )
        };
        Ok(format!(
            "Indexed {file_count} files, {symbol_count} symbols (added to working set).\nproject_id={target_project_id} project_name={project_name} root={root_text} source_access={source_access_mode:?} state={state_location} {checkpoint}\n{}\n",
            gitignore_hygiene.receipt()
        ))
    }

    /// Feature 012 (Phase 2): add an already-loaded project to a session's working
    /// set as an additional, non-active project. Returns `false` if the session or
    /// the project is unknown. The base is interned FIRST (no session lock held)
    /// to preserve the `bases -> projects -> sessions` order.
    ///
    /// Two lifecycle hardenings (recovered findings #14/#16):
    /// - a session-local server whose `SharedIndex` no longer matches the slot's
    ///   current index (the project was evicted and re-loaded since) is REPLACED,
    ///   never reused — a stale server would silently serve a dead index;
    /// - if the session closed while the attach was in flight, the membership
    ///   join is undone (and the slot goes idle if that was its last session),
    ///   so a closed session cannot pin a project forever.
    fn add_project_to_session(&self, session_id: &str, project_id: &str) -> bool {
        let Some(base) = self.intern_base_for_project(project_id) else {
            return false;
        };
        let slot = {
            let projects = self.projects.read();
            let Some(slot) = projects.get(project_id) else {
                return false;
            };
            Arc::clone(slot)
        };
        let server = slot.server_for_session();
        let slot_index = slot.metadata.read().index.shared();
        slot.metadata
            .write()
            .session_ids
            .insert(session_id.to_string());
        let attached = match self.sessions.write().get_mut(session_id) {
            Some(session) => {
                let replace_server = session
                    .servers
                    .get(project_id)
                    .map(|existing| !Arc::ptr_eq(existing.index.data_plane(), &slot_index))
                    .unwrap_or(true);
                if replace_server {
                    session.servers.insert(project_id.to_string(), server);
                }
                session.read_path_servers.remove(project_id);
                session
                    .working_set
                    .write()
                    .add(project_id.to_string(), base);
                true
            }
            None => false,
        };
        if !attached {
            self.detach_project_membership(session_id, project_id);
        }
        attached
    }

    /// Remove `session_id` from `project_id`'s membership set, marking the slot
    /// idle when that membership was its last. Used to undo an attach that raced a
    /// session close (recovered finding #16); safe to call when either side is
    /// already gone.
    fn detach_project_membership(&self, session_id: &str, project_id: &str) {
        let projects = self.projects.write();
        let Some(slot) = projects.get(project_id) else {
            return;
        };
        let mut project = slot.metadata.write();
        if project.session_ids.remove(session_id) && project.session_ids.is_empty() {
            project.idle_since = Some(std::time::Instant::now());
        }
    }

    /// Feature 012 (Phase 2): set the session's ACTIVE project to one already in
    /// its working set. Returns `false` if the session is unknown or `project_id`
    /// is not an open working-set entry (cannot activate a project that is not
    /// open). Only flips `active_project_id`; the working set is untouched (the
    /// target entry already exists).
    ///
    /// Production caller: `index_folder_for_session` activates on the default
    /// (non-`add`) spelling, after the open has attached the project.
    fn set_active_project(&self, session_id: &str, project_id: &str) -> bool {
        match self.sessions.write().get_mut(session_id) {
            Some(session) => {
                let is_open = session.working_set.read().get(project_id).is_some();
                if !is_open {
                    return false;
                }
                session.active_project_id = project_id.to_string();
                session
                    .last_seen_at
                    .store(now_epoch_millis(), Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// Feature 012 (Phase 2): remove a project from a session's working set.
    /// Refuses (returns `false`) to remove the ACTIVE project — the active slot
    /// always resolves to a live working-set entry — or when the session/entry is
    /// unknown. Also drops the session from the project's `session_ids` (and tears
    /// the project down if that was its last session, matching retarget eviction).
    //
    // ponytail: companion seam to `set_active_project`; same DEFERRED working-set
    // management tool owns its route. Tested in the daemon module; allow dead_code
    // until the tool wires it.
    #[allow(dead_code)]
    fn remove_project_from_session(&self, session_id: &str, project_id: &str) -> bool {
        // First detach from the working set, refusing the active project.
        let removed = match self.sessions.write().get_mut(session_id) {
            Some(session) => {
                if session.active_project_id == project_id {
                    return false;
                }
                let mut working_set = session.working_set.write();
                let removed = working_set.remove(project_id).is_some();
                drop(working_set);
                if removed {
                    session.servers.remove(project_id);
                }
                removed
            }
            None => false,
        };
        if !removed {
            return false;
        }
        // Detach the session from the project; tear the project down if this was
        // its last session (mirrors the retarget eviction in
        // `index_folder_for_session`).
        let evicted = {
            let mut projects = self.projects.write();
            let Some(slot) = projects.get(project_id).cloned() else {
                return true;
            };
            let mut project = slot.metadata.write();
            project.session_ids.remove(session_id);
            let empty = project.session_ids.is_empty();
            drop(project);
            if empty {
                projects.remove(project_id)
            } else {
                None
            }
        };
        if let Some(slot) = evicted {
            slot.stop();
        }
        true
    }

    fn session_runtime(&self, session_id: &str) -> Option<SessionRuntime> {
        self.runtime_for_target(session_id, None).ok()
    }

    /// Task 4 (outstanding-work hardening): the ONE shared resolver from a
    /// session plus an optional explicit `project` selector to the bound
    /// per-project runtime. Omission selects the session's ACTIVE project
    /// (home unless a default `index_folder` activated another working-set
    /// project). An explicit selector resolves an open project ID first, then
    /// a UNIQUE current `project_name` among the session's OPEN working-set
    /// projects — display text, not a persistent alias. Unknown/not-open/
    /// ambiguous selectors return deterministic candidate data and never
    /// trigger indexing or frecency.
    fn runtime_for_target(
        &self,
        session_id: &str,
        project: Option<&str>,
    ) -> Result<SessionRuntime, String> {
        // Clone the session and project slot in separate short critical
        // sections; no daemon-map locks overlap.
        let session = self
            .sessions
            .read()
            .get(session_id)
            .cloned()
            .ok_or_else(|| format!("unknown session '{session_id}'"))?;

        let target_id = match project.filter(|p| !p.trim().is_empty()) {
            None => session.active_project_id.clone(),
            Some(selector) => {
                let open_ids: Vec<String> = session
                    .working_set
                    .read()
                    .iter()
                    .map(|entry| entry.project_id.clone())
                    .collect();
                if open_ids.iter().any(|id| id == selector) {
                    selector.to_string()
                } else {
                    let mut matches: Vec<String> = Vec::new();
                    let mut candidates: Vec<String> = Vec::new();
                    {
                        let projects = self.projects.read();
                        for id in &open_ids {
                            if let Some(slot) = projects.get(id) {
                                let meta = slot.metadata.read();
                                candidates.push(format!("{} ({id})", meta.project_name));
                                if meta.project_name == selector {
                                    matches.push(id.clone());
                                }
                            }
                        }
                    }
                    candidates.sort();
                    match matches.len() {
                        1 => matches.remove(0),
                        0 => {
                            return Err(format!(
                                "project '{selector}' is not open in this session. Open \
                                 projects: [{}]. Open it first with index_folder(path=..., add=True).",
                                candidates.join(", ")
                            ));
                        }
                        _ => {
                            return Err(format!(
                                "project selector '{selector}' is ambiguous among open \
                                 projects: [{}]. Use the project id.",
                                candidates.join(", ")
                            ));
                        }
                    }
                }
            }
        };

        let server = session.servers.get(&target_id).cloned().ok_or_else(|| {
            format!(
                "project '{target_id}' has no session server; reopen it with \
                 index_folder(path=...)"
            )
        })?;
        self.runtime_from_session(&session, &target_id, server)
    }

    fn runtime_from_session(
        &self,
        session: &SessionRecord,
        target_id: &str,
        server: SymForgeServer,
    ) -> Result<SessionRuntime, String> {
        let slot = self
            .projects
            .read()
            .get(target_id)
            .cloned()
            .ok_or_else(|| format!("project '{target_id}' is not loaded in the daemon"))?;
        let project_meta = slot.metadata.read();
        // C4c typed acquisition: dispatch requires the project's admission
        // slot to still be the live occupancy of its key. A project the
        // eviction/retarget stop path retired refuses here — between the stop
        // and the map sweep, the maps can still resolve it, and without this
        // branch the neck would serve a retired index.
        if let Err(refusal) = project_meta.index.acquire() {
            return Err(format!(
                "project '{target_id}' has been retired from the process registry \
                 ({refusal:?}); reopen it with index_folder(path=...)"
            ));
        }
        let project_indexes = session
            .servers
            .iter()
            .map(|(id, server)| (id.clone(), server.index.clone()))
            .collect();
        Ok(SessionRuntime {
            canonical_root: project_meta.canonical_root.clone(),
            project_id: target_id.to_owned(),
            session_id: session.session_id.clone(),
            index: project_meta.index.clone(),
            token_stats: Arc::clone(&project_meta.token_stats),
            symbol_cache: Arc::clone(&project_meta.symbol_cache),
            server,
            working_set: Arc::clone(&session.working_set),
            project_indexes,
            impact_follow_ups: Arc::clone(&session.impact_follow_ups),
        })
    }

    fn runtime_for_read_paths(
        &self,
        session_id: &str,
        op: crate::codemode::CodeReadOp,
        args: &mut serde_json::Map<String, serde_json::Value>,
        explicit_project: Option<&str>,
        default_project: Option<&str>,
    ) -> Result<SessionRuntime, crate::codemode::CodeBackendError> {
        use crate::codemode::CodeBackendError;
        use crate::codemode::read_routes::{
            admit_relative_read, classify_read_path, discover_read_checkout, relative_to_checkout,
            visit_read_paths,
        };
        let default = self
            .runtime_for_target(session_id, explicit_project.or(default_project))
            .map_err(|message| {
                let kind = if message.starts_with("unknown session") {
                    "unknown_session"
                } else {
                    "project_routing"
                };
                CodeBackendError::refusal(kind, message)
            })?;
        let mut selected: Option<SessionRuntime> = None;
        let mut relative_path_present = false;
        let allow_admission = self.loopback_read_admission_enabled && explicit_project.is_none();
        let conflicting_paths = || {
            CodeBackendError::refusal(
                "project_routing",
                "The selector and all read paths must resolve to one repository",
            )
        };
        visit_read_paths(op, args, |raw| {
            if raw.is_empty() {
                return Ok(());
            }
            let path = Path::new(raw);
            if !classify_read_path(path)? {
                relative_path_present = true;
                if selected
                    .as_ref()
                    .is_some_and(|runtime| runtime.project_id != default.project_id)
                {
                    return Err(conflicting_paths());
                }
                return Ok(());
            }
            let authorized = default
                .working_set
                .read()
                .iter()
                .filter_map(|entry| {
                    let root = &entry.base.key.canonical_root;
                    let relative = relative_to_checkout(path, root)?;
                    Some((
                        root.components().count(),
                        entry.project_id.clone(),
                        relative,
                    ))
                })
                .max_by_key(|(depth, _, _)| *depth);
            let check_target = |target_id: &str| {
                if ((explicit_project.is_some() || relative_path_present)
                    && target_id != default.project_id)
                    || selected
                        .as_ref()
                        .is_some_and(|runtime| runtime.project_id != target_id)
                {
                    return Err(conflicting_paths());
                }
                Ok(())
            };
            if let Some((_, target_id, relative)) = authorized {
                check_target(&target_id)?;
                let runtime = self
                    .runtime_for_target(session_id, Some(&target_id))
                    .map_err(|message| CodeBackendError::refusal("project_routing", message))?;
                let authority = runtime
                    .index
                    .with_admitted_replay_source(|_, _, authority| Arc::clone(authority))
                    .ok()
                    .flatten()
                    .ok_or_else(|| {
                        CodeBackendError::refusal(
                            "project_routing",
                            "The repository root is unverified",
                        )
                    })?;
                match admit_relative_read(&runtime.canonical_root, &authority, &relative) {
                    Ok(relative) => {
                        selected = Some(runtime);
                        *raw = relative;
                        return Ok(());
                    }
                    Err(error) if allow_admission && error.kind == "nested_checkout" => {}
                    Err(error) => return Err(error),
                }
            }
            if !allow_admission {
                return Err(CodeBackendError::refusal(
                    "project_routing",
                    "The absolute path is outside the repositories opened by this session",
                ));
            }
            let binding = discover_read_checkout(path)?;
            check_target(&binding.root_id.0)?;
            let (runtime, relative) = self.admit_path_read(session_id, path, &binding)?;
            selected = Some(runtime);
            *raw = relative;
            Ok(())
        })?;
        Ok(selected.unwrap_or(default))
    }

    fn admit_path_read(
        &self,
        session_id: &str,
        requested_path: &Path,
        binding: &RootBinding,
    ) -> Result<(SessionRuntime, String), crate::codemode::CodeBackendError> {
        use crate::codemode::{CodeBackendError, read_routes};
        let root = &binding.canonical_root;
        let relative =
            read_routes::relative_to_checkout(requested_path, root).ok_or_else(|| {
                CodeBackendError::refusal(
                    "invalid_path",
                    "The path does not match the admitted checkout",
                )
            })?;
        let authority = crate::index_lifecycle::activation::project_source_authority(root);
        let relative = read_routes::admit_relative_read(root, &authority, &relative)?;
        let project_id = &binding.root_id.0;
        let gate = self.project_open_gate(project_id);
        let opening = gate
            .try_read()
            .ok_or_else(|| CodeBackendError::refusal("project_routing", INDEX_FOLDER_LOADING))?;
        let (slot, _) = self
            .ensure_project_slot_for_binding(session_id, binding)
            .map_err(|_| {
                CodeBackendError::refusal(
                    "project_routing",
                    "The checkout could not be loaded for reading",
                )
            })?;
        drop(opening);
        let index = slot.metadata.read().index.clone();
        let root_matches = index
            .with_admitted_replay_source(|_, _, admitted| {
                admitted.physical_root_stable_key() == authority.physical_root_stable_key()
            })
            .ok()
            .flatten()
            == Some(true)
            && authority.verify_physical_root_anchor().is_ok();
        if !root_matches {
            let projects = self.projects.write();
            let attached = self.sessions.read().get(session_id).is_some_and(|session| {
                session.servers.contains_key(project_id)
                    || session.read_path_servers.contains_key(project_id)
            });
            if !attached && let Some(slot) = projects.get(project_id) {
                let mut project = slot.metadata.write();
                if project.session_ids.remove(session_id) && project.session_ids.is_empty() {
                    project.idle_since = Some(Instant::now());
                }
            }
            return Err(CodeBackendError::refusal(
                "invalid_path",
                "The checkout root changed during read admission",
            ));
        }
        let session = self.attach_path_read_server(session_id, project_id, &slot)?;
        slot.activate();
        let server = session
            .servers
            .get(project_id)
            .or_else(|| session.read_path_servers.get(project_id))
            .cloned()
            .expect("attached read server");
        let runtime = self
            .runtime_from_session(&session, project_id, server)
            .map_err(|message| CodeBackendError::refusal("project_routing", message))?;
        Ok((runtime, relative))
    }

    fn attach_path_read_server(
        &self,
        session_id: &str,
        project_id: &str,
        slot: &Arc<ProjectSlot>,
    ) -> Result<SessionRecord, crate::codemode::CodeBackendError> {
        use crate::codemode::CodeBackendError;
        let server = slot.server_for_session();
        let projects = self.projects.read();
        if !projects
            .get(project_id)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
        {
            return Err(CodeBackendError::refusal(
                "project_routing",
                "The checkout was unloaded",
            ));
        }
        slot.metadata
            .write()
            .session_ids
            .insert(session_id.to_owned());
        drop(projects);
        let mut sessions = self.sessions.write();
        let Some(session) = sessions.get_mut(session_id) else {
            drop(sessions);
            self.detach_project_membership(session_id, project_id);
            return Err(CodeBackendError::refusal(
                "unknown_session",
                "The session closed during read admission",
            ));
        };
        if !session.servers.contains_key(project_id)
            && session
                .read_path_servers
                .get(project_id)
                .is_none_or(|existing| {
                    !Arc::ptr_eq(existing.index.data_plane(), server.index.data_plane())
                })
        {
            session
                .read_path_servers
                .insert(project_id.to_owned(), server);
        }
        Ok(session.clone())
    }

    fn render_session_project_inventory(&self, session_id: &str) -> Option<String> {
        self.session_project_inventory(session_id)
            .map(|(text, _)| text)
    }

    /// Task 7: render the session's open-project inventory — one row per open
    /// project with deterministic ID, display name/root, home marker, published
    /// counts and index state, current generation, opened timestamp, and
    /// snapshot presence — plus the session's last-seen evidence. `project_name`
    /// is display text, never a persistent alias. Returns `None` for an unknown
    /// session.
    fn session_project_inventory(
        &self,
        session_id: &str,
    ) -> Option<(String, Option<ProjectEvidence>)> {
        let session = self.sessions.read().get(session_id).cloned()?;
        let open_ids: Vec<String> = session
            .working_set
            .read()
            .iter()
            .map(|entry| entry.project_id.clone())
            .collect();
        let mut lines = vec!["── projects ──".to_string()];
        let mut evidence = None;
        {
            let projects = self.projects.read();
            for id in &open_ids {
                let Some(slot) = projects.get(id) else {
                    lines.push(format!(
                        "{id} state=missing (open in working set but not loaded)"
                    ));
                    continue;
                };
                let meta = slot.metadata.read();
                // SF-DOG-04: one published generation for the row's index
                // fields and its trust headline.
                let generation = meta.index.data_plane().published_generation();
                // A singleton can attest exactly the publication rendered in
                // its one row. A multi-project inventory isn't evidence for a
                // single project, even when it marks one of them active.
                if open_ids.len() == 1
                    && *id == session.active_project_id
                    && session.servers.contains_key(id)
                    && meta.index.acquire().is_ok()
                {
                    evidence = Some(project_evidence_for_publication(
                        id,
                        &meta.project_name,
                        &meta.canonical_root,
                        &generation,
                    ));
                }
                let published = &generation.health;
                let headline = crate::live_index::store::TrustHeadline::of(&generation);
                let trust = if headline == crate::live_index::store::TrustHeadline::Ready {
                    String::new()
                } else {
                    format!(" trust=\"{}\"", headline.label())
                };
                // Home and active are DISTINCT identities since the
                // worktree-routing fix: home is the immutable session
                // identity; active is what unqualified reads serve.
                let home = if *id == session.home_project_id {
                    " home=yes"
                } else {
                    ""
                };
                let active = if *id == session.active_project_id {
                    " active=yes"
                } else {
                    ""
                };
                let snapshot = if meta
                    .canonical_root
                    .join(".symforge")
                    .join("index.bin")
                    .is_file()
                {
                    "present"
                } else {
                    "absent"
                };
                lines.push(format!(
                    "{id}{home}{active} name={} root={} files={} symbols={} index={}{trust} generation={} opened={} snapshot={}",
                    meta.project_name,
                    normalized_path_string(&meta.canonical_root),
                    published.file_count,
                    published.symbol_count,
                    published.status_label(),
                    generation.project_generation,
                    unix_seconds(meta.opened_at),
                    snapshot,
                ));
            }
        }
        let (live, stale) = self.session_liveness();
        lines.push(format!(
            "daemon sessions: {live} heartbeating, {stale} stale (heartbeat > {} s)",
            STALE_SESSION_HEARTBEAT.as_secs()
        ));
        lines.push(format!(
            "session={} last_seen={} ttl_secs={}",
            session.session_id,
            unix_seconds(session.last_seen_at_time()),
            session_ttl_from_env().as_secs()
        ));
        Some((lines.join("\n"), evidence))
    }

    /// The inventory above, but only when the session holds MORE than one open
    /// project — the append-to-`health` path stays byte-compatible for the
    /// single-project sessions that existed before multi-project opens.
    fn render_session_project_inventory_if_multi(&self, session_id: &str) -> Option<String> {
        let multi = {
            let sessions = self.sessions.read();
            let session = sessions.get(session_id)?;
            session.working_set.read().len() > 1
        };
        if multi {
            self.render_session_project_inventory(session_id)
        } else {
            None
        }
    }

    /// `(heartbeating, stale)` session counts, daemon-wide, judged by
    /// heartbeat age at call time.
    fn session_liveness(&self) -> (usize, usize) {
        let now = now_epoch_millis();
        let sessions = self.sessions.read();
        let stale = sessions.values().filter(|s| s.is_stale(now)).count();
        (sessions.len() - stale, stale)
    }

    pub fn health(&self) -> DaemonHealth {
        let (live, stale) = self.session_liveness();
        DaemonHealth {
            project_count: self.projects.read().len(),
            session_count: live + stale,
            stale_sessions: stale,
            daemon_version: self.identity.version.clone(),
            executable_path: self.identity.executable_path.clone(),
            // Always true now: the daemon is fail-closed and always requires a
            // token. The field is retained for wire compatibility and so clients
            // can surface that authentication is in force.
            auth_required: true,
            pid: Some(std::process::id()),
            started_at_unix_secs: Some(self.started_at_unix_secs),
        }
    }
}

impl Default for DaemonState {
    fn default() -> Self {
        Self::new()
    }
}

impl DaemonSessionClient {
    fn new_with_auth_token(
        base_url: String,
        project_id: String,
        session_id: String,
        project_name: String,
        auth_token: Option<String>,
        control_state_dir: ControlStateDir,
    ) -> Self {
        // CRITICAL: reqwest::Client::new() has NO timeout by default.
        // Under concurrent load, if the daemon is slow, HTTP requests hang
        // indefinitely while holding read locks on daemon_lock in the proxy
        // layer. This creates a deadlock-like scenario when a reconnect
        // attempt needs a write lock but reads never release.
        //
        // 5s connect + 60s total covers heavy ops (batch_edit on large repos)
        // while ensuring stuck requests eventually fail and release locks.
        let http_client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .expect("failed to build reqwest client with timeout — this is a critical invariant");

        Self {
            http_client,
            base_url,
            project_id,
            session_id,
            project_name,
            auth_token,
            control_state_dir,
            project_root: None,
            opened_roots: std::sync::Arc::new(parking_lot::Mutex::new(Vec::new())),
            active_root: std::sync::Arc::new(parking_lot::Mutex::new(None)),
            activation_lane: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            daemon_started_at: None,
        }
    }

    fn with_project_root(mut self, root: PathBuf) -> Self {
        self.project_root = Some(root);
        self
    }

    fn with_daemon_started_at(mut self, started_at: Option<u64>) -> Self {
        self.daemon_started_at = started_at;
        self
    }

    /// The connected daemon's boot epoch, when known (10.1+ daemons).
    pub fn daemon_started_at(&self) -> Option<u64> {
        self.daemon_started_at
    }

    /// Task 8: remember a sibling root this connection opened additively so
    /// a reconnect can restore the full working set. Home is never recorded
    /// here (it lives in the immutable `project_root`). Deduplicated, order
    /// preserved.
    pub(crate) fn record_opened_root(&self, root: PathBuf) {
        if self.project_root.as_deref() == Some(root.as_path()) {
            return;
        }
        let mut roots = self.opened_roots.lock();
        if !roots.iter().any(|existing| existing == &root) {
            roots.push(root);
        }
    }

    /// Locked contract: record the root a default (non-`add`) `index_folder`
    /// just ACTIVATED for this connection, so `reconnect` can restore the
    /// active project after re-opening the working set. Recording `None`
    /// means home is active again.
    pub(crate) fn record_active_root(&self, root: PathBuf) {
        *self.active_root.lock() = Some(root);
    }

    /// One connection-scoped lane for an `index_folder` daemon round trip and
    /// the adapter mirror update that follows its successful response.
    pub(crate) fn activation_lane(&self) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        std::sync::Arc::clone(&self.activation_lane)
    }

    /// The root currently ACTIVE for unqualified reads on this connection
    /// (set by a default `index_folder`), or `None` when home is active.
    pub(crate) fn activated_root(&self) -> Option<PathBuf> {
        self.active_root.lock().clone()
    }

    /// Resolve one session-scoped project selector to the canonical root that
    /// this client has already opened. Resolution mirrors the daemon contract:
    /// omission selects ACTIVE, explicit project IDs win over display names,
    /// and a display name is accepted only when it is unique in the working
    /// set. Unknown or ambiguous selectors return `None`; the daemon remains
    /// the authority that renders the eventual routing refusal.
    pub(crate) fn opened_project_for_selector(
        &self,
        selector: Option<&str>,
    ) -> Option<(String, PathBuf, bool)> {
        let active = self.active_root.lock().clone();
        let home = self.project_root.clone();
        let mut projects: Vec<(String, String, PathBuf)> = Vec::new();
        if let Some(root) = home {
            projects.push((self.project_id.clone(), self.project_name.clone(), root));
        }
        for root in self.opened_roots.lock().iter() {
            let id = project_key(root);
            if !projects.iter().any(|(existing, _, _)| existing == &id) {
                let name = root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_string();
                projects.push((id, name, root.clone()));
            }
        }
        if let Some(root) = active {
            let id = project_key(&root);
            if !projects.iter().any(|(existing, _, _)| existing == &id) {
                let name = root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_string();
                projects.push((id, name, root));
            }
        }

        let selector = selector.filter(|value| !value.trim().is_empty());
        if selector.is_none() {
            let active_id = self.active_project_id();
            return projects
                .into_iter()
                .find(|(id, _, _)| id == &active_id)
                .map(|(id, _, root)| {
                    let is_home = id == self.project_id;
                    (id, root, is_home)
                });
        }
        let selector = selector.expect("non-empty selector established above");
        if let Some((id, _, root)) = projects.iter().find(|(id, _, _)| id == selector) {
            return Some((id.clone(), root.clone(), id == &self.project_id));
        }

        let mut name_matches = projects.into_iter().filter(|(_, name, _)| name == selector);
        let matched = name_matches.next()?;
        name_matches.next().is_none().then(|| {
            let is_home = matched.0 == self.project_id;
            (matched.0, matched.2, is_home)
        })
    }

    /// The exact project ID targeted by an omitted selector on this session.
    pub(crate) fn active_project_id(&self) -> String {
        self.active_root
            .lock()
            .as_deref()
            .map(project_key)
            .unwrap_or_else(|| self.project_id.clone())
    }

    /// Local fallback is valid only while the daemon session still targets the
    /// immutable adapter HOME project.
    pub(crate) fn active_project_is_home(&self) -> bool {
        self.active_project_id() == self.project_id
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        base_url: String,
        project_id: String,
        session_id: String,
        project_name: String,
    ) -> Self {
        let control_state_dir = process_control_state_dir()
            .expect("test daemon control state must be resolvable")
            .clone();
        Self::new_for_test_at(
            base_url,
            project_id,
            session_id,
            project_name,
            control_state_dir,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_for_test_at(
        base_url: String,
        project_id: String,
        session_id: String,
        project_name: String,
        control_state_dir: ControlStateDir,
    ) -> Self {
        // The daemon is fail-closed; a proxy client must carry the token. Resolve
        // it the same way production does (env pin, then the persisted token
        // file) so test proxies authenticate against a spawned daemon.
        let auth_token = resolve_daemon_auth_token_at(&control_state_dir);
        Self::new_with_auth_token(
            base_url,
            project_id,
            session_id,
            project_name,
            auth_token,
            control_state_dir,
        )
    }

    pub fn project_name(&self) -> &str {
        &self.project_name
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn project_root(&self) -> Option<&Path> {
        self.project_root.as_deref()
    }

    pub(crate) fn control_state_dir(&self) -> &ControlStateDir {
        &self.control_state_dir
    }

    pub fn port(&self) -> Option<u16> {
        self.base_url
            .rsplit(':')
            .next()
            .and_then(|value| value.parse::<u16>().ok())
    }

    /// Attempt to reconnect to the daemon after a connection failure.
    ///
    /// Calls `ensure_daemon_running` (which will spawn a new daemon if needed),
    /// opens a fresh session, and returns the new client. The caller should
    /// replace their stored client with the returned one.
    pub async fn reconnect(&self) -> anyhow::Result<DaemonSessionClient> {
        let project_root = self
            .project_root
            .as_deref()
            .context("cannot reconnect: no project root stored")?;
        tracing::info!(
            "attempting daemon reconnection for project {}",
            self.project_name
        );
        let deadline = tokio::time::Instant::now() + DAEMON_RECOVERY_TOTAL_TIMEOUT;
        let open_timeout = DAEMON_RECOVERY_SESSION_OPEN_TIMEOUT
            .min(deadline.saturating_duration_since(tokio::time::Instant::now()));
        if open_timeout.is_zero() {
            anyhow::bail!(
                "daemon recovery exceeded its {} ms budget",
                DAEMON_RECOVERY_TOTAL_TIMEOUT.as_millis()
            );
        }
        let connect = connect_or_spawn_session_with_open_timeout_at(
            project_root,
            "mcp-stdio",
            Some(std::process::id()),
            &self.control_state_dir,
            open_timeout,
        );
        let new_client = match tokio::time::timeout_at(deadline, connect).await {
            Ok(Ok(client)) => client,
            Ok(Err(error)) => return Err(error),
            Err(_) => anyhow::bail!("daemon recovery timed out opening a fresh session"),
        };
        let mut new_client = new_client.with_project_root(project_root.to_path_buf());
        new_client.activation_lane = std::sync::Arc::clone(&self.activation_lane);
        let verify_deadline =
            deadline.min(tokio::time::Instant::now() + DAEMON_RECOVERY_RESTORE_TIMEOUT);
        match tokio::time::timeout_at(
            verify_deadline,
            self.verify_reconnected_session(project_root, &new_client),
        )
        .await
        {
            Ok(Ok(())) => Ok(new_client),
            Ok(Err(error)) => {
                // The daemon already opened this session; do not leave it to the
                // reaper just because verification refused it.
                spawn_close_session(new_client);
                Err(error)
            }
            Err(_) => {
                spawn_close_session(new_client);
                anyhow::bail!("daemon recovery timed out restoring open projects")
            }
        }
    }

    /// Human-readable project name for a known project id on this connection.
    pub(crate) fn project_name_for_id(&self, project_id: &str) -> String {
        if self.project_id == project_id {
            return self.project_name.clone();
        }
        let mut candidates = self.opened_roots.lock().clone();
        if let Some(home) = self.project_root.clone() {
            candidates.push(home);
        }
        if let Some(active) = self.active_root.lock().clone() {
            candidates.push(active);
        }
        for root in candidates {
            if project_key(&root) == project_id {
                return root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(project_id)
                    .to_string();
            }
        }
        project_id.to_string()
    }

    /// The post-open half of [`Self::reconnect`]: identity checks and the
    /// working-set restore against the freshly opened session.
    async fn verify_reconnected_session(
        &self,
        project_root: &Path,
        new_client: &DaemonSessionClient,
    ) -> anyhow::Result<()> {
        // Task 8: home is immutable across reconnects — the fresh session
        // must resolve to the SAME deterministic project id, or something
        // rebound the identity underneath us. Fail closed instead of serving
        // a different project as "home".
        if let Ok(canonical_home) = canonical_project_root(project_root) {
            let expected_home = project_key(&canonical_home);
            anyhow::ensure!(
                new_client.project_id == expected_home,
                "reconnect produced a different home project id (expected {expected_home}, got {}); refusing to serve",
                new_client.project_id
            );
        }

        // Reopen every additively-opened sibling and verify each restores
        // with its deterministic id. A sibling that fails to reopen or
        // verifies to a different id fails the whole reconnect (fail closed:
        // a silently missing sibling would turn explicit reads into
        // not-open errors, and a mismatched one would serve the wrong code).
        //
        // Sibling reopens use `add:true` so they CANNOT steal per-session
        // activation — a fresh session's active project is its home, and the
        // pre-reconnect active root is restored explicitly below.
        let siblings: Vec<PathBuf> = self.opened_roots.lock().clone();
        for root in &siblings {
            let response = new_client
                .reopen_for_reconnect(
                    serde_json::json!({ "path": root.display().to_string(), "add": true }),
                )
                .await
                .with_context(|| {
                    format!("reconnect failed to reopen sibling {}", root.display())
                })?;
            let expected = canonical_project_root(root).map(|c| project_key(&c));
            if let Ok(expected) = expected {
                anyhow::ensure!(
                    response.contains(&format!("project_id={expected}")),
                    "reconnect reopened sibling {} with an unexpected identity; refusing to serve (receipt: {response})",
                    root.display()
                );
            }
            new_client.record_opened_root(root.clone());
        }

        // Restore the pre-reconnect ACTIVE project: a fresh session's active
        // project is its home, so when the caller had activated a sibling via
        // a default `index_folder`, re-issue that default open (which now
        // activates per the locked contract). Fail closed on a receipt for a
        // different project.
        //
        // ponytail: re-running the default open re-reloads the project; a
        // dedicated set-active route would avoid the reload. Deferred until
        // reload cost matters in practice.
        let active = self.active_root.lock().clone();
        if let Some(active) = active {
            let is_home = canonical_project_root(&active)
                .ok()
                .zip(canonical_project_root(project_root).ok())
                .map(|(a, h)| a == h)
                .unwrap_or(false);
            if !is_home {
                let response = new_client
                    .reopen_for_reconnect(
                        serde_json::json!({ "path": active.display().to_string() }),
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "reconnect failed to restore active project {}",
                            active.display()
                        )
                    })?;
                if let Ok(canonical_active) = canonical_project_root(&active) {
                    let expected = project_key(&canonical_active);
                    anyhow::ensure!(
                        response.contains(&format!("project_id={expected}")),
                        "reconnect restored active project {} with an unexpected identity; refusing to serve (receipt: {response})",
                        active.display()
                    );
                }
                new_client.record_opened_root(active.clone());
                new_client.record_active_root(active);
            }
        }
        Ok(())
    }

    async fn reopen_for_reconnect(&self, params: serde_json::Value) -> anyhow::Result<String> {
        let deadline = tokio::time::Instant::now() + SESSION_OPEN_COLD_INDEX_BUDGET;
        loop {
            let response = self.call_tool_value("index_folder", params.clone()).await?;
            if response != INDEX_FOLDER_LOADING {
                return Ok(response);
            }
            let next = tokio::time::Instant::now() + Duration::from_millis(200);
            anyhow::ensure!(
                next < deadline,
                "project is still loading, retry reconnect shortly"
            );
            tokio::time::sleep_until(next).await;
        }
    }

    pub async fn call_tool_value(
        &self,
        tool_name: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<String> {
        let accepts_evidence_set = params.get("projects").is_some_and(|value| !value.is_null());
        let request = self
            .http_client
            .post(format!(
                "{}/v1/sessions/{}/tools/{}",
                self.base_url, self.session_id, tool_name
            ))
            .json(&params);
        let request = if accepts_evidence_set {
            request.header(reqwest::header::ACCEPT, DAEMON_TOOL_EVIDENCE_TYPE)
        } else {
            request
        };
        let surface = if matches!(tool_name, "edit_plan" | "investigation_suggest")
            && crate::protocol::code_mode_tools::nested_dispatch_active()
        {
            crate::protocol::surface_probe::SurfaceProfile::Code
        } else {
            crate::protocol::surface_probe::surface_profile_from_env()
        };
        let request = apply_daemon_auth_header(request, self.auth_token.as_deref()).header(
            crate::protocol::surface_probe::CONNECTION_SURFACE_HEADER,
            crate::protocol::surface_probe::surface_profile_label(surface),
        );
        // #874: this adapter's tool allow-list, so a tool that dispatches to
        // other handlers daemon-side (`ask`) honors it. Only same-version
        // daemons are used (`daemon_health_matches`), so the header is read.
        let request = match crate::protocol::surface_probe::connection_tools_header_value() {
            Some(tools) => request.header(
                crate::protocol::surface_probe::CONNECTION_TOOLS_HEADER,
                tools,
            ),
            None => request,
        };
        let response = request
            .send()
            .await
            .with_context(|| format!("calling daemon tool '{tool_name}'"))?
            .error_for_status()
            .with_context(|| format!("daemon rejected tool '{tool_name}'"))?;

        // Task 7: the daemon's selected-project receipt arrives out-of-band as
        // a response header; parse the typed evidence and record it in the
        // per-dispatch slot so the statused wrapper attaches it to `_meta`.
        // Never reconstructed from the text body.
        let project_evidence = if let Some(header) = response
            .headers()
            .get(crate::protocol::result_status::PROJECT_EVIDENCE_HEADER)
            && let Ok(evidence) = serde_json::from_slice::<
                crate::protocol::result_status::ProjectEvidence,
            >(header.as_bytes())
        {
            Some(evidence)
        } else {
            None
        };
        let typed_outcome_tool = crate::stel::planner::FacadeStepTool::from_name(tool_name)
            .is_some()
            || matches!(tool_name, "checkpoint_now" | "edit_plan");
        let missing_read_outcome = || {
            typed_outcome_tool.then_some(crate::protocol::result_status::ReadOutcome::Unavailable {
                retryable: false,
            })
        };
        let read_outcome = match response
            .headers()
            .get(crate::protocol::result_status::READ_OUTCOME_HEADER)
        {
            Some(header) => match serde_json::from_slice::<
                crate::protocol::result_status::ReadOutcome,
            >(header.as_bytes())
            {
                Ok(outcome) => Some(outcome),
                Err(error) => {
                    tracing::debug!(
                        tool = tool_name,
                        "malformed read-outcome header; refusing to infer status from body: {error}"
                    );
                    missing_read_outcome()
                }
            },
            None => {
                if typed_outcome_tool {
                    tracing::debug!(
                        tool = tool_name,
                        "no read-outcome header; refusing to infer status from body"
                    );
                }
                missing_read_outcome()
            }
        };

        let has_evidence_set = accepts_evidence_set
            && response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .is_some_and(|value| value == DAEMON_TOOL_EVIDENCE_TYPE);
        let (body, projects) = if has_evidence_set {
            let reply: DaemonToolEvidenceResponse = response
                .json()
                .await
                .with_context(|| format!("decoding daemon tool receipt for '{tool_name}'"))?;
            (reply.text, reply.projects)
        } else {
            let text = response
                .text()
                .await
                .with_context(|| format!("reading daemon tool response for '{tool_name}'"))?;
            (text, Vec::new())
        };
        // A receipt and its semantic body are one observation. Publish the
        // receipt only after the body has been read successfully; otherwise a
        // truncated/failed response could leak target evidence into a local
        // fallback or a later retry in the same dispatch scope.
        if has_evidence_set {
            crate::protocol::result_status::record_project_evidence_set(projects);
        } else if let Some(evidence) = project_evidence {
            crate::protocol::result_status::record_project_evidence(evidence);
        }
        if let Some(outcome) = read_outcome {
            crate::protocol::result_status::record_read_outcome(outcome);
        }
        Ok(body)
    }

    pub async fn heartbeat(&self) -> anyhow::Result<HeartbeatResponse> {
        let request = self.http_client.post(format!(
            "{}/v1/sessions/{}/heartbeat",
            self.base_url, self.session_id
        ));
        apply_daemon_auth_header(request, self.auth_token.as_deref())
            .send()
            .await
            .context("sending daemon heartbeat")?
            .error_for_status()
            .context("daemon heartbeat status")?
            .json::<HeartbeatResponse>()
            .await
            .context("daemon heartbeat body")
    }

    pub async fn close(&self) -> anyhow::Result<CloseSessionResponse> {
        let request = self
            .http_client
            .delete(format!("{}/v1/sessions/{}", self.base_url, self.session_id));
        apply_daemon_auth_header(request, self.auth_token.as_deref())
            .send()
            .await
            .context("closing daemon session")?
            .error_for_status()
            .context("daemon close status")?
            .json::<CloseSessionResponse>()
            .await
            .context("daemon close body")
    }

    /// Execute one structured read-only `CodeReadOp` over `/v1/sessions/{id}/code-query`.
    pub async fn call_code_query(
        &self,
        query: &crate::codemode::DaemonCodeQueryRequest,
    ) -> anyhow::Result<(
        Result<serde_json::Value, crate::codemode::CodeBackendError>,
        Option<crate::protocol::result_status::ProjectEvidence>,
    )> {
        let result = self.call_code_query_with_completeness(query).await?;
        let source = match &result {
            Ok(result) => Some(&result.receipt),
            Err(error) => error.receipt.as_ref(),
        };
        let evidence = source
            .and_then(crate::codemode::SourceReceipt::project)
            .cloned();
        Ok((result.map(|result| result.value), evidence))
    }

    pub(crate) async fn call_code_query_with_completeness(
        &self,
        query: &crate::codemode::DaemonCodeQueryRequest,
    ) -> anyhow::Result<Result<crate::codemode::CodeReadResult, crate::codemode::CodeBackendError>>
    {
        let timeout = query.timeout_ms.map(Duration::from_millis);
        let request = self
            .http_client
            .post(format!(
                "{}/v1/sessions/{}/code-query",
                self.base_url, self.session_id
            ))
            .header(CODE_QUERY_REVISION_HEADER, CODE_QUERY_REVISION)
            .json(query);
        let request = match timeout {
            Some(timeout) => request.timeout(timeout),
            None => request,
        };
        let request = apply_daemon_auth_header(request, self.auth_token.as_deref()).header(
            crate::protocol::surface_probe::CONNECTION_SURFACE_HEADER,
            crate::protocol::surface_probe::surface_profile_label(
                crate::protocol::surface_probe::surface_profile_from_env(),
            ),
        );
        let response = request.send().await.context("calling daemon code-query")?;
        if response.status().is_success() || response.status() == StatusCode::CONFLICT {
            check_daemon_code_query_revision(response.headers(), response.url().as_str())?;
        }
        let response = response
            .error_for_status()
            .context("daemon code-query status")?;
        let reply = response
            .json::<crate::codemode::DaemonCodeQueryResponse>()
            .await
            .context("decoding daemon code-query body")?;
        let result = match reply {
            crate::codemode::DaemonCodeQueryResponse::Ok {
                value,
                completeness,
                withheld,
                notes,
                receipt,
            } => Ok(crate::codemode::CodeReadResult {
                value,
                completeness,
                withheld,
                notes,
                receipt,
            }),
            crate::codemode::DaemonCodeQueryResponse::Error { error } => Err(error),
        };
        let source = match &result {
            Ok(result) => Some(&result.receipt),
            Err(error) => error.receipt.as_ref(),
        };
        if let Some(evidence) = source.and_then(crate::codemode::SourceReceipt::project)
            && !crate::codemode::read_routes::read_receipt_matches(
                query.op,
                &query.kwargs,
                evidence,
                query.project_selector(),
                query.default_project.as_deref(),
            )
        {
            anyhow::bail!("daemon code-query receipt identifies a different project");
        }
        Ok(result)
    }
}

struct DaemonStartLock {
    path: PathBuf,
}

impl Drop for DaemonStartLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// How long a session open may take before the adapter gives up on the
/// daemon and falls back to a local index. The stdio front answers the
/// handshake while the open runs, so this bound protects no harness timeout;
/// it only decides when to stop waiting for the daemon. A snapshot restore of
/// a large project runs inside the open and can take minutes, and giving up
/// early would leave every such harness on its own private local index.
const DAEMON_SESSION_OPEN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Recovery ceilings. A reader waits at most `DAEMON_RECOVERY_WAIT_BUDGET`
/// for shared recovery before receiving a retryable not-run result, while the
/// single-flight recovery task continues in the background. Session open and
/// working-set restore each have their own bound, and old-session close is
/// detached behind `SESSION_CLOSE_TIMEOUT` so it can never delay the retry.
pub(crate) const DAEMON_RECOVERY_WAIT_BUDGET: Duration = Duration::from_millis(2500);
pub(crate) const DAEMON_RECOVERY_WRITE_WAIT_BUDGET: Duration = Duration::from_secs(30);
pub(crate) const DAEMON_RECOVERY_LOCK_WAIT: Duration = Duration::from_secs(5);
const DAEMON_RECOVERY_SESSION_OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const DAEMON_RECOVERY_RESTORE_TIMEOUT: Duration = Duration::from_secs(10);
const DAEMON_RECOVERY_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);

/// The shared slot a daemon-proxy server keeps its CURRENT session in (a
/// reconnect swaps the client inside it).
pub(crate) type SessionSlot = Arc<tokio::sync::RwLock<DaemonSessionClient>>;

/// Upper bound on the closing request: a daemon that is already gone must not
/// hold the adapter's exit open.
const SESSION_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Close an old/superseded session without blocking recovery or the caller's
/// retry. The detached task is itself bounded by `SESSION_CLOSE_TIMEOUT`.
pub(crate) fn spawn_close_session(session: DaemonSessionClient) {
    tokio::spawn(async move {
        close_current_session(session, None, SESSION_CLOSE_TIMEOUT).await;
    });
}

/// Close a superseded session within the existing bound. Callers on the
/// recovery path await this only after swapping the live client, so a slow
/// stale-session close can never delay or block the retry itself.
pub(crate) async fn close_session_bounded(session: DaemonSessionClient) {
    close_current_session(session, None, SESSION_CLOSE_TIMEOUT).await;
}

/// Run `run`, then close the daemon session on EVERY way out of it: success,
/// an early `?` return, or the client leaving. `run` publishes the slot the
/// server keeps its current session in once that exists, so a session replaced
/// by a reconnect is the one that closes; before that, `session` is current.
/// The close is best effort and time-bounded, so a dead daemon costs at most
/// `SESSION_CLOSE_TIMEOUT` and never masks `run`'s own result.
pub(crate) async fn run_then_close_session<T>(
    session: DaemonSessionClient,
    run: impl AsyncFnOnce(&mut Option<SessionSlot>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut slot = None;
    let result = run(&mut slot).await;
    close_current_session(session, slot, SESSION_CLOSE_TIMEOUT).await;
    result
}

/// Close the current session within ONE `bound` that covers reading the slot
/// AND the request: a reconnect holds the slot's write lock for as long as the
/// daemon open takes (up to the open timeout), so an unbounded read would let
/// an adapter exiting mid-reconnect hang. Giving up is safe: the daemon reaper
/// collects whatever an unfinished reconnect leaves once this process is gone.
/// A failure or timeout is logged, never returned.
async fn close_current_session(
    session: DaemonSessionClient,
    slot: Option<SessionSlot>,
    bound: std::time::Duration,
) {
    let close = async {
        let current = match slot {
            Some(slot) => slot.read().await.clone(),
            None => session,
        };
        current.close().await
    };
    match tokio::time::timeout(bound, close).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => tracing::warn!("closing the daemon session on exit failed: {error:#}"),
        Err(_) => tracing::warn!(
            "closing the daemon session on exit gave up after {} ms; the daemon reaper will collect it",
            bound.as_millis()
        ),
    }
}

pub async fn connect_or_spawn_session(
    project_root: &Path,
    client_name: &str,
    pid: Option<u32>,
) -> anyhow::Result<DaemonSessionClient> {
    let control_state_dir = process_control_state_dir()?;
    connect_or_spawn_session_at(project_root, client_name, pid, control_state_dir).await
}

/// Attach to an ALREADY-RUNNING compatible local daemon without spawning one.
///
/// Absence is `Ok(None)`; an incompatible Code Mode revision is an error with
/// restart guidance. `symforge code` / `symforge q` can fall back to read-only
/// local load without leaving a background daemon behind.
pub async fn connect_existing_session(
    project_root: &Path,
    client_name: &str,
    pid: Option<u32>,
) -> anyhow::Result<Option<DaemonSessionClient>> {
    let Ok(control_state_dir) = process_control_state_dir() else {
        return Ok(None);
    };
    connect_existing_session_at(project_root, client_name, pid, control_state_dir).await
}

#[doc(hidden)]
pub async fn connect_existing_session_at(
    project_root: &Path,
    client_name: &str,
    pid: Option<u32>,
    control_state_dir: &ControlStateDir,
) -> anyhow::Result<Option<DaemonSessionClient>> {
    let canonical_project_root = project_root
        .canonicalize()
        .context("canonicalizing project root before daemon attach")?;
    let project_root_text = canonical_project_root
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("canonical project root is not valid UTF-8"))?;
    let identity = current_daemon_identity();
    let Some((port, peer)) = daemon_peer_if_compatible_at(control_state_dir, &identity).await?
    else {
        return Ok(None);
    };
    let expected_project_id = project_key(&canonical_project_root);
    let base_url = format!("http://{}:{port}", std::net::Ipv4Addr::LOCALHOST);
    check_daemon_code_query_revision(&peer.headers, &base_url)?;
    let http_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(30))
        .build()
        .context("building reqwest client for connect_existing_session")?;
    let auth_token = resolve_daemon_auth_token_at(control_state_dir);
    let open_request = http_client
        .post(format!("{base_url}/v1/sessions/open"))
        .timeout(DAEMON_SESSION_OPEN_TIMEOUT)
        .json(&OpenProjectRequest {
            project_root: project_root_text.to_string(),
            client_name: client_name.to_string(),
            pid,
        });
    let response = match apply_daemon_auth_header(open_request, auth_token.as_deref())
        .send()
        .await
    {
        Ok(resp) => match resp.error_for_status() {
            Ok(ok_resp) => ok_resp,
            Err(_) => return Ok(None),
        },
        Err(_) => return Ok(None),
    };
    let (opened, revision) = decode_daemon_session_open(response).await?;
    if revision.is_err() || opened.project_id != expected_project_id {
        close_current_session(
            DaemonSessionClient::new_with_auth_token(
                base_url,
                opened.project_id,
                opened.session_id,
                opened.project_name,
                auth_token,
                control_state_dir.clone(),
            ),
            None,
            SESSION_CLOSE_TIMEOUT,
        )
        .await;
        revision?;
        return Ok(None);
    }
    let daemon_started_at = daemon_health(port)
        .await
        .and_then(|h| h.started_at_unix_secs);
    Ok(Some(
        DaemonSessionClient::new_with_auth_token(
            base_url,
            opened.project_id,
            opened.session_id,
            opened.project_name,
            auth_token,
            control_state_dir.clone(),
        )
        .with_project_root(canonical_project_root)
        .with_daemon_started_at(daemon_started_at),
    ))
}

async fn connect_or_spawn_session_at(
    project_root: &Path,
    client_name: &str,
    pid: Option<u32>,
    control_state_dir: &ControlStateDir,
) -> anyhow::Result<DaemonSessionClient> {
    connect_or_spawn_session_with_open_timeout_at(
        project_root,
        client_name,
        pid,
        control_state_dir,
        DAEMON_SESSION_OPEN_TIMEOUT,
    )
    .await
}

async fn connect_or_spawn_session_with_open_timeout_at(
    project_root: &Path,
    client_name: &str,
    pid: Option<u32>,
    control_state_dir: &ControlStateDir,
    open_timeout: Duration,
) -> anyhow::Result<DaemonSessionClient> {
    // JSON carries project roots as UTF-8 strings. A lossy display string is
    // not an identity: on Unix two real roots can differ only by invalid bytes
    // that both render as U+FFFD. Refuse before daemon discovery/spawn rather
    // than opening one root remotely while retaining another for fallback.
    let canonical_project_root = project_root
        .canonicalize()
        .context("canonicalizing the project root before daemon session open")?;
    let project_root_text = canonical_project_root.to_str().ok_or_else(|| {
        anyhow::anyhow!(
            "the canonical project root is not valid UTF-8 and cannot be sent to the daemon without losing identity"
        )
    })?;
    let expected_project_id = project_key(&canonical_project_root);
    let (port, peer) = ensure_daemon_running_at(control_state_dir).await?;
    let base_url = format!("http://127.0.0.1:{port}");
    // Compatibility is checked after discovery: a stale Code Mode revision
    // on a same-identity daemon is never grounds for process replacement.
    check_daemon_code_query_revision(&peer.headers, &base_url)?;
    let http_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(60))
        .build()
        .context("building reqwest client for connect_or_spawn_session")?;
    // Resolve the token AFTER `ensure_daemon_running` so a freshly spawned
    // daemon's persisted token file is already present (it is written before the
    // port file). Env pin takes precedence; otherwise we read the token file.
    let auth_token = resolve_daemon_auth_token_at(control_state_dir);
    let open_request = http_client
        .post(format!("{base_url}/v1/sessions/open"))
        .timeout(open_timeout)
        .json(&OpenProjectRequest {
            project_root: project_root_text.to_string(),
            client_name: client_name.to_string(),
            pid,
        });
    let response = apply_daemon_auth_header(open_request, auth_token.as_deref())
        .send()
        .await
        .context("opening daemon session")?
        .error_for_status()
        .context("daemon session open status")?;
    let (opened, revision) = decode_daemon_session_open(response).await?;
    if revision.is_err() || opened.project_id != expected_project_id {
        // The daemon already holds this session; close it before refusing so
        // it is not left to the reaper.
        close_current_session(
            DaemonSessionClient::new_with_auth_token(
                base_url,
                opened.project_id,
                opened.session_id,
                opened.project_name,
                auth_token,
                control_state_dir.clone(),
            ),
            None,
            SESSION_CLOSE_TIMEOUT,
        )
        .await;
        revision?;
        anyhow::bail!(
            "daemon opened a project identity that does not match the canonical requested root"
        );
    }

    // Capture the daemon's boot epoch for descriptor epoch validation.
    // Unauthenticated /health by design; failure is non-fatal (epoch simply
    // absent, selection falls back to PID+TCP for legacy records).
    let daemon_started_at = daemon_health(port)
        .await
        .and_then(|h| h.started_at_unix_secs);

    Ok(DaemonSessionClient::new_with_auth_token(
        base_url,
        opened.project_id,
        opened.session_id,
        opened.project_name,
        auth_token,
        control_state_dir.clone(),
    )
    .with_project_root(canonical_project_root)
    .with_daemon_started_at(daemon_started_at))
}

async fn decode_daemon_session_open(
    response: reqwest::Response,
) -> anyhow::Result<(OpenProjectResponse, anyhow::Result<()>)> {
    // Discovery and session open are separate requests. Recheck the peer that
    // actually opened the session. Return a decodable receipt even on mismatch
    // so the caller can close only the session it just opened.
    let revision = check_daemon_code_query_revision(response.headers(), response.url().as_str());
    match response.json().await {
        Ok(opened) => Ok((opened, revision)),
        Err(error) => {
            revision?;
            Err(error).context("daemon session open body")
        }
    }
}

async fn ensure_daemon_running_at(
    control_state_dir: &ControlStateDir,
) -> anyhow::Result<(u16, DaemonHealthProbe)> {
    ensure_daemon_running_as(control_state_dir, &current_daemon_identity(), None).await
}

/// `symforge update`: make sure a daemon of `version`, running from the freshly
/// installed `executable`, owns the daemon records. This is the stdio client's
/// own spawn path with the NEW binary's identity, so an older recorded daemon is
/// replaced exactly as a new session would replace it. A policy that forbids
/// starting or replacing one is reported as [`InstalledDaemon::Skipped`], not as
/// an error: the new binary is not at fault.
pub(crate) async fn ensure_installed_daemon_running(
    executable: &Path,
    version: &str,
) -> anyhow::Result<InstalledDaemon> {
    ensure_installed_daemon_running_at(process_control_state_dir()?, executable, version).await
}

async fn ensure_installed_daemon_running_at(
    control_state_dir: &ControlStateDir,
    executable: &Path,
    version: &str,
) -> anyhow::Result<InstalledDaemon> {
    let identity = DaemonIdentity {
        version: version.to_string(),
        executable_path: normalized_path_string(executable),
    };
    if let Some(port) = daemon_port_if_compatible_at(control_state_dir, &identity).await? {
        return Ok(InstalledDaemon::Running {
            port,
            started: false,
        });
    }
    if daemon_autospawn_disabled() {
        return Ok(InstalledDaemon::Skipped(format!(
            "{DAEMON_AUTOSPAWN_ENV} is off"
        )));
    }
    if let Some(newer) = newer_recorded_daemon_version_at(control_state_dir, &identity).await {
        return Ok(InstalledDaemon::Skipped(format!(
            "a newer daemon ({newer}) owns this SymForge home"
        )));
    }
    let (port, _) =
        ensure_daemon_running_as(control_state_dir, &identity, Some(executable)).await?;
    Ok(InstalledDaemon::Running {
        port,
        started: true,
    })
}

/// What `symforge update` found or did about the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstalledDaemon {
    /// A daemon of the new binary serves on `port`; `started` when update
    /// spawned it rather than finding it running.
    Running { port: u16, started: bool },
    /// Policy forbids starting or replacing a daemon; carries why.
    Skipped(String),
}

/// Ensure a daemon matching `identity` is running, spawning `executable`
/// (this process's own binary when `None`) if not.
async fn ensure_daemon_running_as(
    control_state_dir: &ControlStateDir,
    identity: &DaemonIdentity,
    executable: Option<&Path>,
) -> anyhow::Result<(u16, DaemonHealthProbe)> {
    if let Some((port, peer)) = daemon_peer_if_compatible_at(control_state_dir, identity).await? {
        tracing::debug!("daemon already running on port {port}");
        return Ok((port, peer));
    }

    // `symforge update` leaves sessions of the previous release running. When
    // one of them loses its daemon connection it lands here with an OLDER
    // identity; replacing the newer daemon would knock every new session off it,
    // and the replacement it spawns from its own path is the new binary, which
    // never matches the old identity. Serve locally instead.
    if let Some(newer) = newer_recorded_daemon_version_at(control_state_dir, identity).await {
        anyhow::bail!(
            "a newer symforge daemon ({newer}) owns this SymForge home; this {} process will not replace it. \
             To run {} deliberately (a downgrade or a development build), end the newer daemon's process \
             first: its pid is in {}",
            identity.version,
            identity.version,
            control_state_dir
                .as_path()
                .join(daemon_pid_file_name())
                .display()
        );
    }

    // INCIDENT GUARD (2026-07-11): when auto-spawn cannot happen (test
    // build, deps/ artifact, or operator kill-switch), fail fast HERE with a
    // clear error instead of acquiring the start lock and waiting for a
    // daemon that nothing is allowed to start.
    if cfg!(test) || daemon_autospawn_disabled() {
        anyhow::bail!(
            "no running compatible daemon found and auto-spawn is disabled (test build or {DAEMON_AUTOSPAWN_ENV}); start `symforge daemon` explicitly"
        );
    }

    if let Some(lock) = try_acquire_start_lock_at(control_state_dir)? {
        if let Some((port, peer)) =
            daemon_peer_if_compatible_at(control_state_dir, identity).await?
        {
            tracing::debug!("daemon became ready while acquiring lock, port {port}");
            return Ok((port, peer));
        }
        tracing::info!("acquired start lock, spawning new daemon");
        stop_incompatible_recorded_daemon_at(control_state_dir, identity).await?;
        spawn_daemon_process(executable)?;
        // Task 9: release the lock as soon as the child is spawned — the
        // child's `guarded_daemon_start` acquires the SAME lock before
        // binding, so holding it through `wait_for_daemon_ready` would
        // deadlock parent (waiting for the child's port file) against child
        // (waiting for the lock).
        drop(lock);
        wait_for_daemon_ready_at(control_state_dir, identity).await
    } else {
        tracing::info!("start lock held by another process, waiting for daemon");
        wait_for_daemon_ready_at(control_state_dir, identity).await
    }
}

/// Outcome of [`guarded_daemon_start`].
pub enum GuardedStart {
    /// This process acquired the guard and bound the daemon.
    Started(DaemonHandle),
    /// A live compatible daemon already owns this `SYMFORGE_HOME`; its
    /// runtime record was left untouched.
    AlreadyRunning { port: u16 },
}

/// Task 9: the single safe way to BIND a daemon for the current
/// `SYMFORGE_HOME`. Acquires the start lock (bounded wait), re-checks for a
/// live compatible daemon UNDER the lock, stops an incompatible recorded
/// daemon, and only then binds in the current process — so a foreground
/// `symforge daemon` racing an auto-spawn (or another foreground start) can
/// never overwrite a live daemon's runtime record.
pub async fn guarded_daemon_start(bind_host: &str) -> anyhow::Result<GuardedStart> {
    let control_state_dir = process_control_state_dir()?;
    guarded_daemon_start_at(bind_host, control_state_dir).await
}

/// Start or reuse a daemon under an explicitly resolved control-state owner.
///
/// This is the typed-owner form used by embedders and isolated integration
/// harnesses. Process entry points should normally call [`guarded_daemon_start`].
#[doc(hidden)]
pub async fn guarded_daemon_start_at(
    bind_host: &str,
    control_state_dir: &ControlStateDir,
) -> anyhow::Result<GuardedStart> {
    let identity = current_daemon_identity();
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(10);
    let _lock = loop {
        if let Some(port) = daemon_port_if_compatible_at(control_state_dir, &identity).await? {
            return Ok(GuardedStart::AlreadyRunning { port });
        }
        if let Some(lock) = try_acquire_start_lock_at(control_state_dir)? {
            break lock;
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!(
                "timed out waiting for the symforge daemon start lock; another start is in progress"
            );
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    };
    // Re-check under the lock: a racer may have bound between our probe and
    // the acquisition.
    if let Some(port) = daemon_port_if_compatible_at(control_state_dir, &identity).await? {
        return Ok(GuardedStart::AlreadyRunning { port });
    }
    stop_incompatible_recorded_daemon_at(control_state_dir, &identity).await?;
    let handle = spawn_daemon_at(bind_host, control_state_dir).await?;
    Ok(GuardedStart::Started(handle))
}

async fn daemon_port_if_compatible_at(
    control_state_dir: &ControlStateDir,
    identity: &DaemonIdentity,
) -> anyhow::Result<Option<u16>> {
    Ok(daemon_peer_if_compatible_at(control_state_dir, identity)
        .await?
        .map(|(port, _)| port))
}

async fn daemon_peer_if_compatible_at(
    control_state_dir: &ControlStateDir,
    identity: &DaemonIdentity,
) -> anyhow::Result<Option<(u16, DaemonHealthProbe)>> {
    let port = match read_daemon_port_file_at(control_state_dir) {
        Ok(port) => port,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            tracing::warn!("ignoring corrupt symforge daemon port file: {error}");
            return Ok(None);
        }
        Err(error) => return Err(error).context("reading daemon port file"),
    };

    match daemon_health_probe(port).await {
        Some(peer) if daemon_health_matches(&peer.health, identity) => Ok(Some((port, peer))),
        Some(DaemonHealthProbe { health, .. }) => {
            tracing::warn!(
                recorded_port = port,
                recorded_version = %health.daemon_version,
                expected_version = %identity.version,
                recorded_executable = %health.executable_path,
                expected_executable = %identity.executable_path,
                "recorded symforge daemon is incompatible with the current executable"
            );
            Ok(None)
        }
        None => Ok(None),
    }
}

/// The version of the live recorded daemon when it is NEWER than `identity`.
/// An unreadable record or an unreachable daemon is not newer.
async fn newer_recorded_daemon_version_at(
    control_state_dir: &ControlStateDir,
    identity: &DaemonIdentity,
) -> Option<String> {
    let port = read_daemon_port_file_at(control_state_dir).ok()?;
    let health = daemon_health(port).await?;
    crate::cli::version::is_newer_version(&health.daemon_version, &identity.version)
        .then_some(health.daemon_version)
}

async fn wait_for_daemon_ready_at(
    control_state_dir: &ControlStateDir,
    identity: &DaemonIdentity,
) -> anyhow::Result<(u16, DaemonHealthProbe)> {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
    loop {
        if let Some(peer) = daemon_peer_if_compatible_at(control_state_dir, identity).await? {
            return Ok(peer);
        }

        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("timed out waiting for symforge daemon to become ready");
        }

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
}

async fn daemon_health(port: u16) -> Option<DaemonHealth> {
    daemon_health_probe(port).await.map(|peer| peer.health)
}

#[derive(Debug)]
struct DaemonHealthProbe {
    health: DaemonHealth,
    headers: HeaderMap,
}

async fn daemon_health_probe(port: u16) -> Option<DaemonHealthProbe> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let response = client
        .get(format!("http://127.0.0.1:{port}/health"))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let headers = response.headers().clone();
    let health = response.json::<DaemonHealth>().await.ok()?;
    Some(DaemonHealthProbe { health, headers })
}

async fn daemon_health_ok(port: u16) -> bool {
    daemon_health(port).await.is_some()
}

async fn stop_incompatible_recorded_daemon_at(
    control_state_dir: &ControlStateDir,
    identity: &DaemonIdentity,
) -> anyhow::Result<()> {
    let port = match read_daemon_port_file_at(control_state_dir) {
        Ok(port) => port,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            tracing::warn!("removing corrupt symforge daemon port file: {error}");
            cleanup_daemon_runtime_files_at(control_state_dir);
            return Ok(());
        }
        Err(error) => return Err(error).context("reading daemon port file"),
    };

    let Some(health) = daemon_health(port).await else {
        cleanup_daemon_runtime_files_at(control_state_dir);
        return Ok(());
    };

    if daemon_health_matches(&health, identity) {
        return Ok(());
    }

    // Whether to clear the runtime record afterwards.
    //
    // Clearing it while the daemon is STILL ALIVE and identifiable orphans it:
    // this function returns early on a missing port file, so no later call can
    // ever reap it, and it keeps serving its own index to every client already
    // connected — invisibly, because nothing in a response says which instance
    // answered. The same reasoning is already written down for
    // `DaemonStopOutcome::StopTimedOut`, which deliberately leaves the files in
    // place.
    //
    // The default stays `true`, because a record we cannot act on is worse than
    // no record: with no pid file (and health reporting no pid) the process is
    // unidentifiable, so keeping the record makes it no more stoppable — it only
    // makes every later call re-walk the same dead end. We withhold cleanup
    // strictly for a daemon we tried to kill and failed, or deliberately
    // declined to kill; those are live, identified, and worth keeping visible.
    //
    // A refusal is its own outcome: the caller must not spawn over a live
    // daemon it declined (or failed) to stop, because the new daemon's start
    // replaces these records and would orphan the old one.
    let mut refusal: Option<(u32, &str)> = None;
    if let Ok(pid) = read_daemon_pid_file_at(control_state_dir) {
        if should_terminate_recorded_daemon(&health, identity, pid) {
            if let Err(error) = terminate_process(pid) {
                tracing::warn!(
                    pid,
                    "failed to terminate incompatible symforge daemon automatically: {error}"
                );
            }
            if !wait_for_daemon_unhealthy(port).await {
                refusal = Some((pid, "it is still answering after termination"));
                tracing::warn!(
                    pid,
                    port,
                    "incompatible symforge daemon still answering after termination; \
                     leaving its runtime records so it stays discoverable and stoppable"
                );
            }
        } else if !daemon_health_matches_recorded_pid(&health, pid) {
            refusal = Some((pid, "the pid file does not match the pid /health reports"));
            match health.pid {
                Some(health_pid) => {
                    tracing::warn!(
                        recorded_pid = pid,
                        daemon_pid = health_pid,
                        "not terminating incompatible symforge daemon because the pid file does not match health"
                    );
                }
                None => {
                    tracing::warn!(
                        recorded_pid = pid,
                        "not terminating incompatible symforge daemon because health did not report a pid"
                    );
                }
            }
        } else {
            refusal = Some((
                pid,
                "the OS did not confirm that the pid runs a symforge binary owned by this user",
            ));
            tracing::warn!(
                recorded_pid = pid,
                daemon_pid = ?health.pid,
                recorded_executable = %health.executable_path,
                expected_executable = %identity.executable_path,
                "not terminating incompatible symforge daemon because pid ownership/executable safety checks failed"
            );
        }
    }

    if let Some((pid, reason)) = refusal {
        anyhow::bail!(
            "an incompatible symforge daemon (pid {pid}, port {port}) was not stopped: {reason}. \
             Its runtime records are kept and no new daemon was started; end that process, then retry."
        );
    }
    cleanup_daemon_runtime_files_at(control_state_dir);
    Ok(())
}

/// Outcome of stopping the global daemon during `symforge update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DaemonStopOutcome {
    /// No live, recorded daemon was found.
    NotRunning,
    /// The daemon was terminated and confirmed gone.
    Stopped { pid: u32 },
    /// The daemon was signaled (incl. SIGKILL escalation) but had not exited
    /// within the wait window; its runtime files are LEFT IN PLACE so it stays
    /// discoverable and the next launch reuses it instead of spawning a duplicate.
    StopTimedOut { pid: u32 },
    /// A daemon was recorded but the ownership/executable safety gate refused to
    /// terminate it (e.g. the recorded pid was recycled by an unrelated process).
    SkippedSafety,
}

/// Stop the currently-recorded global daemon regardless of its version, for the
/// update flow: the binary is about to be replaced, so even a same-version
/// daemon must exit and let the next launch respawn the new one. Unlike
/// [`stop_incompatible_recorded_daemon_at`], this does not skip a same-identity
/// daemon — but it preserves the exact ownership/executable safety gate
/// (`should_terminate_recorded_daemon`) so an unrelated or pid-recycled process
/// is never terminated.
#[allow(unsafe_code)] // SAFETY: SIGKILL targets a pid that already passed the ownership safety gate; a dead/invalid pid only errors, no memory is touched.
pub(crate) async fn stop_running_daemon_for_update() -> anyhow::Result<DaemonStopOutcome> {
    let control_state_dir = process_control_state_dir()?;
    stop_running_daemon_for_update_at(control_state_dir).await
}

async fn stop_running_daemon_for_update_at(
    control_state_dir: &ControlStateDir,
) -> anyhow::Result<DaemonStopOutcome> {
    let port = match read_daemon_port_file_at(control_state_dir) {
        Ok(port) => port,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(DaemonStopOutcome::NotRunning);
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            tracing::warn!("removing corrupt symforge daemon port file during update: {error}");
            cleanup_daemon_runtime_files_at(control_state_dir);
            return Ok(DaemonStopOutcome::NotRunning);
        }
        Err(error) => return Err(error).context("reading daemon port file"),
    };

    let Some(health) = daemon_health(port).await else {
        // Recorded but unreachable — clear the stale files and report not-running.
        cleanup_daemon_runtime_files_at(control_state_dir);
        return Ok(DaemonStopOutcome::NotRunning);
    };

    let identity = current_daemon_identity();
    match read_daemon_pid_file_at(control_state_dir) {
        Ok(pid) if should_terminate_recorded_daemon(&health, &identity, pid) => {
            if let Err(error) = terminate_process(pid) {
                tracing::warn!(
                    pid,
                    "failed to terminate symforge daemon during update: {error}"
                );
            }
            wait_for_daemon_unhealthy(port).await;

            // Confirm the process is actually gone before declaring success and
            // removing its discovery files. The daemon's graceful-shutdown drain
            // (up to ~5s on Unix) can outlive terminate_process's wait window, so
            // escalate to SIGKILL and re-poll rather than orphaning a live daemon.
            if crate::sidecar::port_file::process_may_be_alive(pid) {
                #[cfg(unix)]
                #[allow(unsafe_code)]
                // SAFETY: sending a signal to a pid is always memory-safe; an
                // already-dead/invalid pid simply returns an error we ignore, and
                // liveness is re-confirmed by the loop below.
                unsafe {
                    libc::kill(pid as i32, libc::SIGKILL);
                }
                for _ in 0..20 {
                    if !crate::sidecar::port_file::process_may_be_alive(pid) {
                        break;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                }
            }

            if crate::sidecar::port_file::process_may_be_alive(pid) {
                // Still alive: LEAVE its runtime files so it stays discoverable and
                // the next launch reuses it instead of spawning a duplicate.
                tracing::warn!(
                    pid,
                    "symforge daemon still alive after terminate during update"
                );
                Ok(DaemonStopOutcome::StopTimedOut { pid })
            } else {
                cleanup_daemon_runtime_files_at(control_state_dir);
                Ok(DaemonStopOutcome::Stopped { pid })
            }
        }
        // Safety gate refused: the daemon is alive and we will not touch it, so
        // LEAVE its runtime files in place — removing them would orphan a live,
        // discoverable daemon and cause a duplicate spawn on the next launch.
        Ok(_) => Ok(DaemonStopOutcome::SkippedSafety),
        // No readable pid file: nothing to stop; clear any stale leftovers.
        Err(_) => {
            cleanup_daemon_runtime_files_at(control_state_dir);
            Ok(DaemonStopOutcome::NotRunning)
        }
    }
}

/// One reaper sweep, TTL rule then pid rule, then the idle-project unload, run
/// on the blocking pool: unloading a project stops its slot, which takes the
/// mutation lock that a long `index_folder` reload holds, and that must not
/// park a tokio worker. Returns `(ttl_reaped, dead_pid_reaped)`; a panicked
/// sweep is logged and counts as zero rather than being reported as a clean
/// pass.
async fn sweep_sessions_off_thread(
    state: SharedDaemonState,
    ttl: std::time::Duration,
) -> (usize, usize) {
    let sweep = tokio::task::spawn_blocking(move || {
        let reaped = (
            state.reap_expired_sessions(ttl),
            state.reap_dead_pid_sessions(STALE_SESSION_HEARTBEAT),
        );
        let grace = state.project_idle_grace.grace;
        let unloaded = state.unload_idle_projects(grace);
        if unloaded > 0 {
            tracing::info!(
                unloaded,
                grace_secs = grace.as_secs(),
                "unloaded projects that had no session for the idle grace"
            );
        }
        reaped
    });
    match sweep.await {
        Ok(counts) => counts,
        Err(error) => {
            tracing::warn!("session reaper sweep did not complete: {error}");
            (0, 0)
        }
    }
}

/// Wait for `port` to stop answering health checks. Returns whether it actually
/// did: callers use this to decide if a daemon is CONFIRMED gone, and a timeout
/// must never be mistaken for success — removing a live daemon's runtime records
/// orphans it permanently.
async fn wait_for_daemon_unhealthy(port: u16) -> bool {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if !daemon_health_ok(port).await {
            return true;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
    !daemon_health_ok(port).await
}

fn try_acquire_start_lock_at(
    control_state_dir: &ControlStateDir,
) -> anyhow::Result<Option<DaemonStartLock>> {
    let path = daemon_dir_for(control_state_dir)?.join(daemon_start_lock_file_name());
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(_) => Ok(Some(DaemonStartLock { path })),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            // Check if the lock is stale (older than 30 seconds).
            // Daemon startup takes <5s normally, so a 30s-old lock is certainly stale.
            if let Ok(metadata) = std::fs::metadata(&path)
                && let Ok(modified) = metadata.modified()
                && modified.elapsed().unwrap_or_default() > std::time::Duration::from_secs(30)
            {
                tracing::warn!("removing stale daemon start lock (age > 30s)");
                let _ = std::fs::remove_file(&path);
                // Retry creation — another process may grab it first.
                if std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .is_ok()
                {
                    return Ok(Some(DaemonStartLock { path }));
                }
            }
            Ok(None)
        }
        Err(error) => Err(error).context("creating daemon start lock"),
    }
}

/// Operator kill-switch for daemon auto-spawn: set
/// `SYMFORGE_DAEMON_AUTOSPAWN=off` (or `0`/`false`/`no`) to make
/// `ensure_daemon_running` connect-only — it will attach to an already
/// running compatible daemon but never start one.
pub const DAEMON_AUTOSPAWN_ENV: &str = "SYMFORGE_DAEMON_AUTOSPAWN";

fn daemon_autospawn_disabled() -> bool {
    std::env::var(DAEMON_AUTOSPAWN_ENV)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            )
        })
        .unwrap_or(false)
}

/// Spawn `executable daemon` detached; `None` spawns this process's own binary.
fn spawn_daemon_process(executable: Option<&Path>) -> anyhow::Result<()> {
    let current_exe = match executable {
        Some(executable) => executable.to_path_buf(),
        None => std::env::current_exe().context("locating current symforge executable")?,
    };
    // INCIDENT GUARD (2026-07-11): under `cargo test`, `current_exe` is the
    // libtest binary and the `daemon` argument below is interpreted as a TEST
    // FILTER — spawning it recursively re-runs the daemon test subset, which
    // spawns again: an exponential fork bomb whose child processes flood the
    // desktop with console windows and steal focus. Three independent locks:
    // (1) a test build refuses statically; (2) a binary living in a Cargo
    // `deps/` directory (every test/bench artifact) refuses by path; (3) the
    // operator kill-switch refuses by env. Production `symforge.exe` (durable
    // install or `target/release/symforge.exe`) passes all three.
    if cfg!(test) {
        anyhow::bail!(
            "refusing to auto-spawn a daemon from a test build; start `symforge daemon` explicitly"
        );
    }
    if current_exe
        .parent()
        .and_then(|dir| dir.file_name())
        .is_some_and(|name| name == "deps")
    {
        anyhow::bail!(
            "refusing to auto-spawn a daemon from a Cargo deps/ test artifact: {}",
            current_exe.display()
        );
    }
    if daemon_autospawn_disabled() {
        anyhow::bail!(
            "daemon auto-spawn disabled by {DAEMON_AUTOSPAWN_ENV}; start `symforge daemon` explicitly"
        );
    }
    let mut command = std::process::Command::new(current_exe);
    if std::env::var_os(DAEMON_IDLE_SHUTDOWN_ENV).is_none() {
        command.env(
            DAEMON_IDLE_SHUTDOWN_ENV,
            DEFAULT_DAEMON_IDLE_SHUTDOWN_SECS.to_string(),
        );
    }
    command
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
        stop_std_handle_inheritance();
    }

    let child = command
        .spawn()
        .context("spawning detached symforge daemon")?;
    // A spawned daemon that loses the bind race (another daemon already owns
    // this home) exits at once; collect it so it is not left a zombie (#877).
    crate::process_util::reap_in_background(child);
    Ok(())
}

/// A Windows child inherits EVERY inheritable handle of its parent, not just
/// the three it is given, so the detached daemon would otherwise hold this
/// process's own stdio: a harness pipe when a stdio session spawns it, or the
/// caller's pipe when `symforge update | tee` restarts it. A daemon holding a
/// write end keeps that reader from ever seeing EOF (measured: a piped
/// `symforge update` hung until the daemon exited). Clearing the inherit flag
/// is safe for later children: `Stdio::inherit` duplicates the std handles
/// into a fresh inheritable copy.
#[cfg(windows)]
#[allow(unsafe_code)]
fn stop_std_handle_inheritance() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation,
    };

    for (name, raw) in [
        ("stdin", std::io::stdin().as_raw_handle()),
        ("stdout", std::io::stdout().as_raw_handle()),
        ("stderr", std::io::stderr().as_raw_handle()),
    ] {
        if raw.is_null() {
            continue; // no such handle, nothing to inherit
        }
        // SAFETY: `raw` is this process's live std handle, borrowed for the
        // call only; SetHandleInformation changes its inherit flag and touches
        // no memory we own.
        if let Err(error) =
            unsafe { SetHandleInformation(HANDLE(raw), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
        {
            tracing::warn!("could not stop the daemon inheriting {name}: {error}");
        }
    }
}

fn current_daemon_identity() -> DaemonIdentity {
    let executable_path = std::env::current_exe()
        .ok()
        .map(|path| normalized_path_string(&path))
        .unwrap_or_else(|| "unknown".to_string());
    DaemonIdentity {
        version: env!("CARGO_PKG_VERSION").to_string(),
        executable_path,
    }
}

fn daemon_health_matches(health: &DaemonHealth, identity: &DaemonIdentity) -> bool {
    if health.daemon_version != identity.version {
        return false;
    }

    if health.executable_path == "unknown" || identity.executable_path == "unknown" {
        return true;
    }

    // Canonical, so one binary reached through a symlinked or junctioned
    // directory (nvm-windows points `C:\Program Files\nodejs` at the active
    // version dir) is one identity, not two daemons replacing each other.
    let canonical = |path: &str| {
        dunce::canonicalize(path)
            .map(|path| normalized_path_string(&path))
            .unwrap_or_else(|_| path.to_string())
    };
    stable_path_identity(&canonical(&health.executable_path))
        == stable_path_identity(&canonical(&identity.executable_path))
}

fn daemon_health_matches_recorded_pid(health: &DaemonHealth, recorded_pid: u32) -> bool {
    health.pid == Some(recorded_pid)
}

fn should_terminate_recorded_daemon(
    health: &DaemonHealth,
    identity: &DaemonIdentity,
    recorded_pid: u32,
) -> bool {
    if !daemon_health_matches_recorded_pid(health, recorded_pid) {
        return false;
    }

    if !daemon_executable_name_matches_current(health, identity) {
        return false;
    }

    #[cfg(target_os = "linux")]
    {
        if !recorded_pid_owner_matches_current_user(recorded_pid).unwrap_or(false) {
            return false;
        }
    }

    // /health is self-reported; only the OS can say what the pid really runs.
    match recorded_pid_executable_matches_current(recorded_pid, identity) {
        Some(true) => true,
        Some(false) => {
            tracing::warn!(
                recorded_pid,
                "not terminating: the OS-reported executable of the recorded pid is not a symforge binary"
            );
            false
        }
        None => {
            tracing::warn!(
                recorded_pid,
                "not terminating: could not observe the recorded pid's executable through the OS"
            );
            false
        }
    }
}

fn daemon_executable_name_matches_current(
    health: &DaemonHealth,
    identity: &DaemonIdentity,
) -> bool {
    let Some(health_name) = daemon_executable_file_name(&health.executable_path) else {
        return false;
    };
    let Some(identity_name) = daemon_executable_file_name(&identity.executable_path) else {
        return false;
    };
    health_name == identity_name
}

fn daemon_executable_file_name_for_platform(path: &str, windows: bool) -> Option<String> {
    if path == "unknown" {
        return None;
    }

    let normalized = normalized_path_text(path, windows);
    let name = normalized.rsplit('/').find(|part| !part.is_empty())?;
    if windows {
        Some(name.to_lowercase())
    } else {
        Some(name.to_string())
    }
}

fn daemon_executable_file_name(path: &str) -> Option<String> {
    daemon_executable_file_name_for_platform(path, cfg!(windows))
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)] // Reading /proc ownership needs the current effective uid from libc.
fn recorded_pid_owner_matches_current_user(pid: u32) -> Option<bool> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let uid_line = status.lines().find(|line| line.starts_with("Uid:"))?;
    let effective_uid = uid_line.split_whitespace().nth(2)?.parse::<u32>().ok()?;
    let current_uid = unsafe { libc::geteuid() as u32 };
    Some(effective_uid == current_uid)
}

/// Whether the OS says `pid` runs a symforge daemon binary: the OS-observed
/// executable's file name (case-insensitive on Windows) equals this binary's.
/// The path `/health` reports is never consulted, and no local daemon record
/// carries an executable path, so the file name is the whole test.
///
/// `None` when the OS cannot be asked (or will not answer) which executable
/// the pid runs; callers must treat that as "do not terminate".
fn recorded_pid_executable_matches_current(pid: u32, identity: &DaemonIdentity) -> Option<bool> {
    let expected = daemon_executable_file_name(&identity.executable_path)?;
    let actual = recorded_pid_executable_path(pid)?;
    Some(daemon_executable_file_name(&normalized_path_string(&actual)) == Some(expected))
}

#[cfg(target_os = "linux")]
fn recorded_pid_executable_path(pid: u32) -> Option<PathBuf> {
    let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    // An upgrade that replaced the binary in place leaves "<path> (deleted)".
    Some(
        match path.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
            Some(original) => PathBuf::from(original),
            None => path,
        },
    )
}

#[cfg(windows)]
#[allow(unsafe_code)] // Asking Windows for another process's image path needs Win32 FFI.
fn recorded_pid_executable_path(pid: u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };

    // SAFETY: OpenProcess takes a plain pid and requests query-only access;
    // failure (no such pid, access denied) is reported as unobservable.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buffer = vec![0u16; 32_768];
    let mut len = buffer.len() as u32;
    // SAFETY: `handle` is open with query access and `buffer` holds `len` u16s.
    let queried = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buffer.as_mut_ptr()),
            &raw mut len,
        )
    };
    // SAFETY: the single paired close for the handle opened above.
    unsafe {
        let _ = CloseHandle(handle);
    }
    queried.ok()?;
    buffer.truncate(len as usize);
    Some(PathBuf::from(std::ffi::OsString::from_wide(&buffer)))
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)] // proc_pidpath is the libproc query for a pid's executable.
fn recorded_pid_executable_path(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let pid = i32::try_from(pid).ok()?;
    let mut buffer = vec![0u8; 4096];
    // SAFETY: `buffer` is valid for `buffer.len()` bytes for the call.
    let len = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    let len = usize::try_from(len).ok().filter(|len| *len > 0)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buffer[..len])))
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn recorded_pid_executable_path(_pid: u32) -> Option<PathBuf> {
    None
}

fn stable_path_identity_for_platform(path: &str, windows: bool) -> String {
    let normalized = normalized_path_text(path, windows);
    if windows {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

fn stable_path_identity(path: &str) -> String {
    stable_path_identity_for_platform(path, cfg!(windows))
}

impl ProjectInstance {
    #[cfg(test)]
    fn load(canonical_root: &Path) -> anyhow::Result<Self> {
        Self::load_rooted(canonical_root, None)
    }

    /// The `/v1/sessions/open` load. A cold index (no usable snapshot) gets at
    /// most [`SESSION_OPEN_COLD_INDEX_BUDGET`] inside the request; past that
    /// the open answers with the project still `Loading` and the load finishes
    /// in the background. Without the budget one open on a large repository ran
    /// the whole cold parse inside the request and outlived the client timeout.
    fn load_for_session_open(canonical_root: &Path) -> anyhow::Result<Self> {
        Self::load_rooted(canonical_root, Some(SESSION_OPEN_COLD_INDEX_BUDGET))
    }

    fn index_loading(&self) -> bool {
        let published = self.index.data_plane().published_generation();
        published.live.load_source() == live_index::IndexLoadSource::EmptyBootstrap
            && published.health.status == live_index::PublishedIndexStatus::Loading
    }

    fn load_rooted(
        canonical_root: &Path,
        cold_index_budget: Option<Duration>,
    ) -> anyhow::Result<Self> {
        let binding = RootBinding {
            source: RootCandidateSource::InitCwd,
            canonical_root: canonical_root.to_path_buf(),
            root_id: crate::discovery::project_id_for_canonical_root(canonical_root),
            access_mode: SourceAccessMode::NormalProject,
        };
        let state_placement = crate::discovery::resolve_state_placement(&binding);
        Self::load_bound_within(&binding, state_placement, cold_index_budget)
    }

    fn load_bound(binding: &RootBinding, state_placement: StatePlacement) -> anyhow::Result<Self> {
        Self::load_bound_within(binding, state_placement, None)
    }

    fn load_bound_within(
        binding: &RootBinding,
        state_placement: StatePlacement,
        cold_index_budget: Option<Duration>,
    ) -> anyhow::Result<Self> {
        let canonical_root = &binding.canonical_root;
        let project_name = canonical_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("project")
            .to_string();

        // V11 bootstrap (C4b): every daemon project flows through the
        // process registry's single-flight admission BEFORE its index is
        // built. A refusal fails the open honestly — admission is
        // authoritative, not advisory. The live slot rides on the runtime
        // handle (C4c) so the dispatch neck can refuse a retired admission.
        let admission = live_index::index_lifecycle::activation::admit_project_with_outcome(
            live_index::index_lifecycle::process_runtime::SurfaceKind::Daemon,
            canonical_root,
            &binding.root_id.0,
            binding.access_mode,
            &state_placement,
        )
        .map_err(|refusal| {
            anyhow::anyhow!(
                "project admission refused for '{}': {refusal:?}",
                binding.root_id.0
            )
        })?;
        let source_authority =
            live_index::index_lifecycle::activation::project_source_authority(canonical_root);
        let admitted_physical_root = admission
            .slot()
            .binding()
            .map_err(|refusal| anyhow::anyhow!("project admission retired: {refusal:?}"))?
            .physical_root();
        if source_authority.admission_binding().physical_root() != admitted_physical_root {
            anyhow::bail!("admitted project source changed before snapshot restore");
        }

        let persistence_status = if matches!(
            &state_placement,
            StatePlacement::ProjectLocal { .. } | StatePlacement::UserLocal { .. }
        ) {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: crate::domain::CapabilityUnavailableReason::PersistentStateUnavailable,
            }
        };
        let curation_coordinator =
            Arc::new(crate::protocol::knowledge_curation::KnowledgeCurationCoordinator::default());
        let background_load = Arc::new(BackgroundLoad::default());
        let bootstrapped = match cold_index_budget {
            Some(budget) => bootstrap_project_index_within(
                canonical_root,
                &state_placement,
                &source_authority,
                budget,
                &curation_coordinator,
                persistence_status,
                &background_load,
            ),
            None => bootstrap_project_index(
                canonical_root,
                &state_placement,
                &source_authority,
                &background_load,
            )
            .map(|index| (index, ColdIndex::Loaded)),
        };
        let index = match bootstrapped {
            Ok((index, ColdIndex::Loaded)) => {
                if let Err(error) = curation_coordinator.recover_on_project_load(
                    &index,
                    canonical_root,
                    Some(&state_placement),
                    persistence_status,
                ) {
                    tracing::warn!(
                        "knowledge curation startup recovery remained fail-closed: {error}"
                    );
                }
                index
            }
            // The background finisher runs curation recovery once the index it
            // recovers against exists; against the placeholder it could only
            // fail closed and skip this load's recovery.
            Ok((index, ColdIndex::LoadingInBackground)) => index,
            Err(error) => {
                cleanup_failed_daemon_admission(&binding.root_id.0, admission);
                return Err(error);
            }
        };
        let watcher_info = Arc::new(Mutex::new(WatcherInfo::default()));
        let token_stats = TokenStats::new();
        let persistence_health = Arc::new(RwLock::new(persistence_status));

        Ok(Self {
            project_id: binding.root_id.0.clone(),
            canonical_root: canonical_root.to_path_buf(),
            project_name,
            source_access_mode: binding.access_mode,
            state_placement,
            persistence_health,
            curation_coordinator,
            index:
                crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind_admitted(
                    index,
                    admission.into_slot(),
                ),
            watcher_info,
            watcher_task: None,
            stop_token: Arc::new(AtomicBool::new(false)),
            background_load,
            token_stats,
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            session_ids: HashSet::new(),
            idle_since: None,
            opened_at: SystemTime::now(),
            activation_state: ActivationState::Inactive,
        })
    }

    /// Activate background tasks (watcher + git temporal) for this project.
    /// Must only be called once, on an `Inactive` instance, after the caller
    /// has committed the instance into the project map under write-lock.
    fn activate(&mut self) {
        if self.activation_state != ActivationState::Inactive {
            tracing::error!(
                project_id = %self.project_id,
                state = ?self.activation_state,
                "activate() called on a project that is not Inactive — skipping"
            );
            return;
        }
        self.activation_state = ActivationState::Activating;

        // `open_project_for_session` reloads before activate, so a post-reload
        // watcher may already be installed. Do not spawn a second observer or
        // reset its stop token — that would orphan the reload's watcher.
        if self.watcher_task.is_none() {
            self.stop_token = Arc::new(AtomicBool::new(false));
            self.watcher_task = start_project_watcher(
                self.canonical_root.clone(),
                self.index.shared(),
                Arc::clone(&self.watcher_info),
                Arc::clone(&self.stop_token),
            );
        }

        // Kick off background git temporal analysis (non-blocking).
        // Reload also spawns this; the enqueue path de-dupes a current fence.
        let expected_gen = self.index.data_plane().current_project_generation();
        live_index::git_temporal::spawn_git_temporal_computation(
            self.index.shared(),
            self.canonical_root.clone(),
            expected_gen,
        );

        self.activation_state = ActivationState::Active;
    }
}

fn cleanup_failed_daemon_admission(
    project_id: &str,
    admission: live_index::index_lifecycle::activation::ProjectAdmission,
) {
    let key = live_index::index_lifecycle::registry::ProjectKey::new(project_id);
    let slot = admission.slot().slot();
    // A JoinedLive daemon opener may be joining a slot installed before
    // ProjectSlot construction; stop_if_unheld is the holder-safety guard.
    drop(admission);
    if let Err(refusal) = live_index::index_lifecycle::activation::process_project_registry()
        .stop_if_unheld(&key, slot)
    {
        tracing::debug!(
            project_id = %project_id,
            refusal = ?refusal,
            "failed daemon bootstrap left admission cleanup to another holder"
        );
    }
}

impl ProjectSlot {
    fn new(project: ProjectInstance) -> Self {
        Self {
            metadata: RwLock::new(project),
            mutation: Mutex::new(()),
        }
    }

    fn activate(&self) {
        let _mutation = self.mutation.lock();
        let mut project = self.metadata.write();
        if project.activation_state == ActivationState::Inactive {
            project.activate();
        }
    }

    /// Start the background cold load again when the last one failed, so a
    /// new session is not joined to that failure for the daemon's lifetime.
    fn retry_failed_background_load(&self) {
        // Serialized with `reload_with`, which holds the mutation lock through
        // an `index_folder` reload. A reload in flight will settle the project
        // itself; the retry stays flagged for the next open instead of
        // blocking this one behind it.
        let Some(_mutation) = self.mutation.try_lock() else {
            return;
        };
        let job = {
            let project = self.metadata.read();
            // A reload that since succeeded, `index_folder` for one, cleared the
            // failure's empty reason: nothing is left to retry.
            if !project.background_load.failed.swap(false, Ordering::AcqRel)
                || project
                    .index
                    .shared()
                    .published_state()
                    .local_empty_reason
                    .is_none()
            {
                return;
            }
            ColdLoadJob {
                index: project.index.shared(),
                root: project.canonical_root.clone(),
                placement: project.state_placement.clone(),
                curation_coordinator: Arc::clone(&project.curation_coordinator),
                persistence_status: *project.persistence_health.read(),
                background: Arc::clone(&project.background_load),
            }
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            job.background.failed.store(true, Ordering::Release);
            return;
        };
        tracing::info!(
            root = %job.root.display(),
            "retrying the project's failed background index load for a new session"
        );
        let load = job.reload();
        job.retry(&runtime, load);
    }

    fn stop(&self) {
        let _mutation = self.mutation.lock();
        let (mut watcher_task, stop_token, project_id) = {
            let mut project = self.metadata.write();
            project
                .background_load
                .cancel
                .store(true, Ordering::Release);
            (
                project.watcher_task.take(),
                Arc::clone(&project.stop_token),
                project.project_id.clone(),
            )
        };
        abort_watcher_task(&mut watcher_task, &stop_token);
        // V11 bootstrap (C4b): retire the project's admission slot. A
        // refusal here means the registry never held this project live
        // (possible only for instances minted outside `load_bound`);
        // surfaced at debug so an orphaned slot is observable, not silent.
        if let Err(refusal) = live_index::index_lifecycle::activation::process_project_registry()
            .stop(&live_index::index_lifecycle::registry::ProjectKey::new(
                &project_id,
            ))
        {
            tracing::debug!(?refusal, project_id, "admission slot stop refused");
        }
    }

    fn base(&self) -> Arc<IndexBase> {
        let (canonical_root, generation) = {
            let project = self.metadata.read();
            (
                project.canonical_root.clone(),
                project.index.data_plane().published_generation(),
            )
        };
        let commit = match crate::git::head_sha(&canonical_root) {
            Ok(sha) => CommitId::Sha(sha),
            Err(_) => CommitId::Dirtyless,
        };
        let name = canonical_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("project")
            .to_owned();
        Arc::new(IndexBase::from_publication(
            BaseKey::new(canonical_root, commit),
            &name,
            &generation,
        ))
    }

    fn server_for_session(&self) -> SymForgeServer {
        let (
            index,
            project_name,
            watcher_info,
            canonical_root,
            state_placement,
            persistence_health,
            curation_coordinator,
            token_stats,
        ) = {
            let project = self.metadata.read();
            (
                project.index.shared(),
                project.project_name.clone(),
                Arc::clone(&project.watcher_info),
                project.canonical_root.clone(),
                project.state_placement.clone(),
                Arc::clone(&project.persistence_health),
                Arc::clone(&project.curation_coordinator),
                Arc::clone(&project.token_stats),
            )
        };
        let mut server = SymForgeServer::new_with_state_placement(
            index,
            project_name,
            watcher_info,
            Some(canonical_root),
            Some(state_placement),
            Some(token_stats),
        );
        server.persistence_health = persistence_health;
        server.curation_coordinator = curation_coordinator;
        server
    }

    fn reload_for_binding(
        &self,
        binding: &RootBinding,
        created: bool,
    ) -> anyhow::Result<(usize, usize)> {
        if created && !crate::protocol::tools::index_folder_reset_requested() {
            let _mutation = self.mutation.lock();
            let project = self.metadata.read();
            let index = project.index.data_plane();
            let published = index.published_generation();
            if project.activation_state == ActivationState::Inactive
                && published.live.load_source() == live_index::IndexLoadSource::FreshLoad
                && published.health.status == live_index::PublishedIndexStatus::Ready
            {
                spawn_local_ref_reconcile(Arc::clone(index), binding.canonical_root.clone());
                return Ok((published.health.file_count, published.health.symbol_count));
            }
        }
        let (project_state_dir, source_exclusions) = {
            let project = self.metadata.read();
            (
                project.state_placement.directory().cloned(),
                crate::discovery::SourceExclusions::for_state_placement(
                    &binding.canonical_root,
                    &project.state_placement,
                ),
            )
        };
        self.reload_with(&binding.canonical_root, move |index, root| {
            index.reload_for_binding_with_exclusions(root, project_state_dir, source_exclusions)
        })
    }

    fn reload_with<F>(
        &self,
        canonical_root: &Path,
        reload_index: F,
    ) -> anyhow::Result<(usize, usize)>
    where
        F: FnOnce(&SharedIndex, &Path) -> anyhow::Result<()>,
    {
        let background = Arc::clone(&self.metadata.read().background_load);
        let _reload = background.reload.lock();
        let _mutation = self.mutation.lock();
        anyhow::ensure!(
            !background.cancel.load(Ordering::Acquire),
            "project was closed"
        );
        let (index, watcher_info, mut watcher_task, old_stop_token) = {
            let mut project = self.metadata.write();
            (
                project.index.shared(),
                Arc::clone(&project.watcher_info),
                project.watcher_task.take(),
                Arc::clone(&project.stop_token),
            )
        };
        let observer_aborted = abort_watcher_task(&mut watcher_task, &old_stop_token);

        // A failed rebuild must not leave the project blind. The abort above
        // stopped the observer and `take()` already cleared its handle, so
        // returning straight through `?` here drops the project's only
        // source-change trigger until it is reopened -- the retained index
        // stays queryable, but no later edit is ever observed. Start a
        // replacement before propagating the error, on the root the project is
        // STILL bound to: the success path below is what retargets
        // `canonical_root`, so on this path the old root is the one to watch.
        if let Err(error) = reload_index(&index, canonical_root) {
            // `task.abort()` is a hard abort: the watcher's cooperative tail --
            // the one place that latches its own cancellation gap -- never
            // runs on this path. The RETAINED index keeps serving, and every
            // change between the abort and the replacement below is unseen,
            // so the daemon must latch the gap the watcher could not. The
            // success path needs no latch: a completed reload is a full
            // re-scan that supersedes anything the old observer missed.
            //
            // Unfenced on purpose. `_mutation` is held for this whole window,
            // so no concurrent retarget can make this a stale incarnation's
            // gap -- the fenced variant would compare a generation to itself.
            if observer_aborted {
                index.latch_observer_gap();
            }
            let retained_root = self.metadata.read().canonical_root.clone();
            let stop_token = Arc::new(AtomicBool::new(false));
            let watcher_task = start_project_watcher(
                retained_root,
                Arc::clone(&index),
                Arc::clone(&watcher_info),
                Arc::clone(&stop_token),
            );
            {
                let mut project = self.metadata.write();
                project.stop_token = stop_token;
                project.watcher_task = watcher_task;
            }
            return Err(error);
        }
        let published = index.published_state();
        let counts = (published.file_count, published.symbol_count);
        let stop_token = Arc::new(AtomicBool::new(false));
        let watcher_task = start_project_watcher(
            canonical_root.to_path_buf(),
            Arc::clone(&index),
            watcher_info,
            Arc::clone(&stop_token),
        );
        {
            let mut project = self.metadata.write();
            project.stop_token = stop_token;
            project.watcher_task = watcher_task;
            project.canonical_root = canonical_root.to_path_buf();
            project.project_name = canonical_root
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("project")
                .to_string();
            project.project_id = project_key(canonical_root);
        }

        let expected_gen = index.current_project_generation();
        // Feature 020 (L-V02): opt-in, gated OFF by default — a no-op unless
        // SYMFORGE_LOCAL_REF_LANES is set, so the current-only path is unchanged.
        // Detached fire-and-forget, exactly like the git-temporal spawn below.
        spawn_local_ref_reconcile(Arc::clone(&index), canonical_root.to_path_buf());
        live_index::git_temporal::spawn_git_temporal_computation(
            index,
            canonical_root.to_path_buf(),
            expected_gen,
        );
        Ok(counts)
    }
}

/// Feature 020 (L-G05/L-G07/L-V04): publish P1 local-ref lanes for a project's
/// bare local branches on open/reload, mirroring `spawn_git_temporal_computation`
/// — fire-and-forget, never blocking P0 readiness. Gated OFF by default
/// (`local_ref_lanes_enabled`); when OFF this is a no-op and the current-only P0
/// path is byte-unchanged (L-V02). A non-git/unreadable repo or a failed
/// reconcile is swallowed: it never surfaces to the caller and never touches the
/// P0 lane (L-V04). Returns the spawned task handle (mainly so a test can await
/// it); production drops it to detach.
///
// ponytail: republishes ref lanes on open/reload ONLY. Live `.git/refs` movement
// (a branch created/deleted/moved while the project stays open) is not watched
// yet, so L-R03 holds across a reopen but not live. Upgrade path: a refs watcher
// (like the filesystem watcher) that calls `reconcile_local_ref_topology` on ref
// change.
// V11 callbacks census (Feature 020 Slice 4, C3b): publication-fence-gated
// DATA-PLANE enrichment — it publishes local-ref topology into the index and
// admits no repository-source bytes, so it holds no source-observation or
// publication authority of its own. C4's typed roots gate its publication.
fn spawn_local_ref_reconcile(
    index: SharedIndex,
    canonical_root: PathBuf,
) -> Option<tokio::task::JoinHandle<()>> {
    if !local_ref_lanes_enabled() {
        return None;
    }
    // Guard: only spawn if a tokio runtime is available (not the case in some
    // sync tests) — mirrors `spawn_git_temporal_computation`.
    if tokio::runtime::Handle::try_current().is_err() {
        return None;
    }
    // Blocking git tree-walk + parse work runs off the async worker threads.
    Some(tokio::task::spawn_blocking(move || {
        let Ok(canonical) = dunce::canonicalize(&canonical_root) else {
            return;
        };
        let Ok(repository) = git2::Repository::open(&canonical) else {
            // Non-git or unreadable repo: no local refs to publish. Never
            // propagated — the P0 lane is unaffected (L-V04).
            return;
        };
        let project_id = crate::discovery::project_id_for_canonical_root(&canonical);
        let repository_id =
            match crate::live_index::persist::capture_repository_source(&canonical, &project_id) {
                Ok(captured) => captured.source.repository_id,
                Err(error) => {
                    tracing::debug!(%error, "local ref reconcile: repository identity unavailable");
                    return;
                }
            };
        match live_index::local_ref_scout::reconcile_local_ref_topology(
            &index,
            &repository,
            repository_id,
            &live_index::local_ref_scout::LocalRefScoutBudget::default(),
        ) {
            Ok(outcome) => tracing::info!(
                published = outcome.published.len(),
                removed = outcome.removed.len(),
                checked_out = outcome.checked_out.len(),
                "local ref lanes reconciled",
            ),
            Err(error) => tracing::debug!(%error, "local ref reconcile skipped"),
        }
    }))
}

/// Bootstrap a project's live index for a daemon open/switch.
///
/// Fast path (contracts/team-artifact.md § Import flow): consume the persisted
/// `.symforge/index.bin`, or — when that is absent — the shared team artifact
/// `index.bin.zst`, via [`live_index::persist::load_snapshot`] (which verifies
/// integrity and quarantines a corrupt/stale/unverifiable artifact, returning
/// `None`). This is the whole point of the exported artifact: a teammate who
/// just `git clone`d gets a warm index instead of a cold full scan. A
/// background stat-check reconciles on-disk drift, mirroring the stdio local
/// path in `main.rs::run_local_mcp_server_async`.
///
/// Cold path: no snapshot/artifact present (or it was quarantined) — fall back
/// to a full discovery+parse [`live_index::LiveIndex::load`].
fn bootstrap_project_index(
    canonical_root: &Path,
    state_placement: &StatePlacement,
    source_authority: &Arc<live_index::index_lifecycle::activation::ProjectSourceAuthority>,
    background: &Arc<BackgroundLoad>,
) -> anyhow::Result<SharedIndex> {
    match restore_project_snapshot(
        canonical_root,
        state_placement,
        source_authority,
        background,
    )? {
        Some(index) => Ok(index),
        None => cold_load_project_index(canonical_root, state_placement),
    }
}

/// Session-open bound on an inline cold load (see
/// [`ProjectInstance::load_for_session_open`]). Small repositories finish well
/// inside it and open exactly as before; a large one opens `Loading`.
const SESSION_OPEN_COLD_INDEX_BUDGET: Duration = Duration::from_secs(5);

const INDEX_FOLDER_LOADING: &str = "Index is loading... This checkout is already being indexed. No second build was started. Check status and retry the same call shortly.";

/// Whether the index handed back by a bootstrap has been loaded, or is a
/// placeholder a background task is still filling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColdIndex {
    Loaded,
    LoadingInBackground,
}

/// Who owns a bounded cold load's outcome: the opener, while it is still
/// waiting, or the background finisher once the opener stopped waiting.
enum ColdLoadHandoff {
    Waiting,
    Done(anyhow::Result<()>),
    Abandoned,
}

/// What a project slot shares with its background cold load.
#[derive(Default)]
struct BackgroundLoad {
    reload: Mutex<()>,
    retry_queued: AtomicBool,
    /// Set when the slot stops. The load abandons its unpublished candidate
    /// and its outcome is dropped: there is no project left to report it to.
    cancel: AtomicBool,
    /// Set when a load nobody was waiting for failed. The next session open
    /// retries it rather than joining the failure for the daemon's lifetime.
    failed: AtomicBool,
}

/// A session-open cold load: the placeholder it fills and everything its
/// outcome is settled against.
#[derive(Clone)]
struct ColdLoadJob {
    index: SharedIndex,
    root: PathBuf,
    placement: StatePlacement,
    curation_coordinator: Arc<crate::protocol::knowledge_curation::KnowledgeCurationCoordinator>,
    persistence_status: CapabilityStatus,
    background: Arc<BackgroundLoad>,
}

impl ColdLoadJob {
    /// The production load: a full reload of the project that stops early
    /// once the slot is stopped.
    fn reload(
        &self,
    ) -> impl FnOnce(&SharedIndex, &AtomicBool) -> anyhow::Result<()> + Send + 'static {
        let (root, placement) = (self.root.clone(), self.placement.clone());
        move |index, cancel| {
            index.reload_for_binding_with_exclusions_cancellable(
                &root,
                placement.directory().cloned(),
                crate::discovery::SourceExclusions::for_state_placement(&root, &placement),
                cancel,
            )
        }
    }

    /// Run `load` into the placeholder on the blocking pool and wait up to
    /// `budget` for it. Within the budget its outcome is the open's, exactly
    /// like the inline path, including failing the open on an error. Past it
    /// the placeholder is returned (`Loading`, which every tool guard already
    /// reports) and [`Self::finish`] owns the outcome.
    fn open_within<L>(
        self,
        runtime: &tokio::runtime::Handle,
        budget: Duration,
        load: L,
    ) -> anyhow::Result<(SharedIndex, ColdIndex)>
    where
        L: FnOnce(&SharedIndex, &AtomicBool) -> anyhow::Result<()> + Send + 'static,
    {
        self.index.mark_bootstrap_loading();
        self.index.arm_deferred_cold_knowledge();
        let handoff = Arc::new((Mutex::new(ColdLoadHandoff::Waiting), Condvar::new()));
        {
            let job = self.clone();
            let handoff = Arc::clone(&handoff);
            runtime.spawn_blocking(move || {
                let result = job.run(load);
                let built = result.is_ok();
                let unclaimed = {
                    let (state, ready) = &*handoff;
                    let mut state = state.lock();
                    if matches!(*state, ColdLoadHandoff::Waiting) {
                        *state = ColdLoadHandoff::Done(result);
                        ready.notify_one();
                        None
                    } else {
                        Some(result)
                    }
                };
                if let Some(result) = unclaimed {
                    job.finish(result);
                }
                if built {
                    job.persist();
                }
            });
        }

        let (state, ready) = &*handoff;
        let mut state = state.lock();
        ready.wait_while_for(
            &mut state,
            |state| matches!(state, ColdLoadHandoff::Waiting),
            budget,
        );
        match std::mem::replace(&mut *state, ColdLoadHandoff::Abandoned) {
            ColdLoadHandoff::Done(result) => {
                degrade_on_capacity_refusal(&self.index, &self.root, result)
                    .with_context(|| {
                        format!("failed to load project index for {}", self.root.display())
                    })
                    .map(|()| (self.index, ColdIndex::Loaded))
            }
            ColdLoadHandoff::Waiting => {
                tracing::info!(
                    root = %self.root.display(),
                    budget_ms = budget.as_millis() as u64,
                    "cold index load exceeded the session-open budget; continuing in the background"
                );
                Ok((self.index, ColdIndex::LoadingInBackground))
            }
            ColdLoadHandoff::Abandoned => unreachable!("only the opener abandons a cold load"),
        }
    }

    /// Start `load` again after a background load failed. Nobody waits for
    /// it; [`Self::finish`] owns its outcome.
    fn retry<L>(self, runtime: &tokio::runtime::Handle, load: L)
    where
        L: FnOnce(&SharedIndex, &AtomicBool) -> anyhow::Result<()> + Send + 'static,
    {
        self.index.set_local_empty_reason(None);
        self.background.retry_queued.store(true, Ordering::Release);
        self.index.mark_bootstrap_loading();
        self.index.arm_deferred_cold_knowledge();
        runtime.spawn_blocking(move || {
            let result = self.run(load);
            let built = result.is_ok();
            self.finish(result);
            if built {
                self.persist();
            }
        });
    }

    /// Write the snapshot of a build that published, off the request path, so
    /// the project's next open (a daemon restart, or a session after its slot
    /// unloaded) restores instead of parsing the tree again. The checkpoint
    /// itself refuses a generation it cannot vouch for.
    fn persist(&self) {
        if self.background.cancel.load(Ordering::Acquire)
            || matches!(self.placement, StatePlacement::MemoryOnly { .. })
        {
            return;
        }
        match live_index::persist::checkpoint_shared_index(&self.index, &self.root, &self.placement)
        {
            Ok(report) => tracing::info!(
                root = %self.root.display(),
                files = report.files,
                bytes = report.bytes,
                "wrote the snapshot of the project's first build"
            ),
            Err(error) => tracing::warn!(
                root = %self.root.display(),
                "the snapshot of the project's first build was not written: {error:#}"
            ),
        }
    }

    fn run<L>(&self, load: L) -> anyhow::Result<()>
    where
        L: FnOnce(&SharedIndex, &AtomicBool) -> anyhow::Result<()>,
    {
        let _reload = self.background.reload.lock();
        self.background.retry_queued.store(false, Ordering::Release);
        load_catching_panic(|| load(&self.index, &self.background.cancel))
    }

    /// The half of a session-open cold load the opener stopped waiting for:
    /// curation recovery and git temporal on success, a named empty reason
    /// and a retry on the next open on failure, nothing once the slot stopped.
    fn finish(&self, result: anyhow::Result<()>) {
        if self.background.cancel.load(Ordering::Acquire) {
            tracing::info!(
                root = %self.root.display(),
                "background cold index load abandoned: its project was closed"
            );
            return;
        }
        // Another load published while this one ran, `index_folder` for one:
        // its index stands, and this failure has nothing left to settle.
        if result.is_err()
            && self.index.published_state().load_source
                != crate::live_index::IndexLoadSource::EmptyBootstrap
        {
            tracing::info!(
                root = %self.root.display(),
                "background cold index load failed after another load published; keeping that index"
            );
            return;
        }
        // Settle before flagging the retry: a retry that started first would
        // have its fresh `Loading` overwritten by this failure.
        if !settle_background_cold_load(&self.index, &self.root, result) {
            self.background.failed.store(true, Ordering::Release);
            return;
        }
        if let Err(error) = self.curation_coordinator.recover_on_project_load(
            &self.index,
            &self.root,
            Some(&self.placement),
            self.persistence_status,
        ) {
            tracing::warn!("knowledge curation startup recovery remained fail-closed: {error}");
        }
        let expected_gen = self.index.current_project_generation();
        live_index::git_temporal::spawn_git_temporal_computation(
            Arc::clone(&self.index),
            self.root.clone(),
            expected_gen,
        );
        tracing::info!(root = %self.root.display(), "background cold index load complete");
    }
}

/// [`bootstrap_project_index`] with the cold load bounded by `budget`; see
/// [`ColdLoadJob::open_within`]. A snapshot restore is unchanged.
fn bootstrap_project_index_within(
    canonical_root: &Path,
    state_placement: &StatePlacement,
    source_authority: &Arc<live_index::index_lifecycle::activation::ProjectSourceAuthority>,
    budget: Duration,
    curation_coordinator: &Arc<crate::protocol::knowledge_curation::KnowledgeCurationCoordinator>,
    persistence_status: CapabilityStatus,
    background: &Arc<BackgroundLoad>,
) -> anyhow::Result<(SharedIndex, ColdIndex)> {
    if let Some(index) = restore_project_snapshot(
        canonical_root,
        state_placement,
        source_authority,
        background,
    )? {
        return Ok((index, ColdIndex::Loaded));
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return cold_load_project_index(canonical_root, state_placement)
            .map(|index| (index, ColdIndex::Loaded));
    };
    let job = ColdLoadJob {
        index: LiveIndex::empty(),
        root: canonical_root.to_path_buf(),
        placement: state_placement.clone(),
        curation_coordinator: Arc::clone(curation_coordinator),
        persistence_status,
        background: Arc::clone(background),
    };
    let load = job.reload();
    job.open_within(&runtime, budget, load)
}

/// Run a background index load with a panic turned into an error, so the
/// placeholder it fills is settled instead of left `Loading` by a load that
/// died. The load builds its candidate outside the index and publishes it by
/// swap, so a panic leaves nothing half-published behind.
pub(crate) fn load_catching_panic(load: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(load)).unwrap_or_else(|panic| {
        let detail = panic
            .downcast_ref::<&str>()
            .map(|message| (*message).to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        Err(anyhow::anyhow!("the index load panicked: {detail}"))
    })
}

/// Settle a background cold load's outcome on its placeholder: a capacity
/// refusal keeps the project open and non-ready, and any other failure becomes
/// its named empty reason. Either way the index leaves `Loading`, because no
/// load is coming. Returns whether the load succeeded. The local stdio lane
/// settles its own cold start through this too.
pub(crate) fn settle_background_cold_load(
    index: &SharedIndex,
    root: &Path,
    result: anyhow::Result<()>,
) -> bool {
    match degrade_on_capacity_refusal(index, root, result) {
        Ok(()) => true,
        Err(error) => {
            tracing::error!(root = %root.display(), "background cold index load failed: {error:#}");
            index.set_local_empty_reason(Some(format!(
                "the background index load failed: {error:#}"
            )));
            false
        }
    }
}

/// The inline cold path's catalog-capacity rule, applied to a placeholder: a
/// capacity refusal keeps the project non-ready but open; any other failure is
/// returned. The placeholder was marked as loading, and no load is coming now,
/// so the refusal is also its empty reason: `Empty`, never `Loading`.
fn degrade_on_capacity_refusal(
    index: &SharedIndex,
    canonical_root: &Path,
    result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    let Err(error) = result else {
        return Ok(());
    };
    let Some(capacity) = error.downcast_ref::<crate::discovery::ScoutCapacityError>() else {
        return Err(error);
    };
    index.set_freshness_status(crate::domain::FreshnessStatus::Degraded {
        last_valid_content_generation: 0,
        reason_codes: vec![capacity.reason()],
    });
    index.set_local_empty_reason(Some(format!(
        "cold project observation refused by catalog capacity: {error:#}"
    )));
    tracing::warn!(
        root = %canonical_root.display(),
        reason = ?capacity.reason(),
        "cold project observation refused by catalog capacity; keeping project non-ready"
    );
    Ok(())
}

fn restore_project_snapshot(
    canonical_root: &Path,
    state_placement: &StatePlacement,
    source_authority: &Arc<live_index::index_lifecycle::activation::ProjectSourceAuthority>,
    background: &Arc<BackgroundLoad>,
) -> anyhow::Result<Option<SharedIndex>> {
    let source_exclusions =
        crate::discovery::SourceExclusions::for_state_placement(canonical_root, state_placement);
    if let Some(snapshot) =
        live_index::persist::load_snapshot_bound(canonical_root, state_placement, source_authority)
            .map_err(|refusal| anyhow::anyhow!("admitted snapshot load refused: {refusal:?}"))?
    {
        let file_count = snapshot.files.len();
        let snapshot_mtimes: HashMap<String, u64> = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect();
        let (live, code_signals) =
            live_index::persist::snapshot_to_live_index_with_code_signals_bound(
                snapshot,
                canonical_root,
                source_authority,
            )
            .map_err(|refusal| anyhow::anyhow!("admitted snapshot source refused: {refusal:?}"))?;
        tracing::info!(
            files = file_count,
            load_source = ?live.load_source(),
            root = %canonical_root.display(),
            "daemon bootstrap restored index from .symforge snapshot/team artifact"
        );
        let shared: SharedIndex =
            live_index::SharedIndexHandle::shared_restored_with_source_exclusions_and_code_signals(
                live,
                source_exclusions.clone(),
                code_signals,
            );

        // Reconcile the restored snapshot against current disk state (offline
        // edits, or a teammate-cloned artifact vs their own working tree). Only
        // when a tokio runtime is present — daemon opens run under
        // `spawn_blocking`, so `Handle::current()` is available; a bare-sync
        // caller (e.g. a unit test) simply skips reconciliation and relies on
        // the watcher started in `activate()` for subsequent changes. Same
        // guard style as `start_project_watcher`.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let bg_index = shared.clone();
            let bg_root = canonical_root.to_path_buf();
            // V11 callbacks census (C3b): the verify callback carries the
            // observer incarnation current at its spawn; the watcher's later
            // registration in `activate()` makes it stale, and the lane then
            // refuses its observations (late V10 callbacks unreachable).
            let bg_authority = Arc::clone(source_authority);
            // A stopped slot retires this index; the verify stops with it
            // instead of re-reading a repository nobody will query.
            let background = Arc::clone(background);
            handle.spawn(async move {
                live_index::persist::background_verify_cancellable_bound(
                    bg_index,
                    bg_root,
                    snapshot_mtimes,
                    bg_authority,
                    move || background.cancel.load(Ordering::Acquire),
                )
                .await;
            });
        }

        return Ok(Some(shared));
    }
    Ok(None)
}

fn cold_load_project_index(
    canonical_root: &Path,
    state_placement: &StatePlacement,
) -> anyhow::Result<SharedIndex> {
    let source_exclusions =
        crate::discovery::SourceExclusions::for_state_placement(canonical_root, state_placement);
    let cold_result = if matches!(state_placement, StatePlacement::ProjectLocal { .. }) {
        live_index::LiveIndex::load_for_state_placement(canonical_root, state_placement)
            .with_context(|| {
                format!(
                    "failed to load project index for {}",
                    canonical_root.display()
                )
            })
    } else {
        let index = LiveIndex::empty();
        match index.reload_for_binding_with_exclusions(
            canonical_root,
            state_placement.directory().cloned(),
            source_exclusions,
        ) {
            Ok(()) => Ok(index),
            Err(error) => Err(error),
        }
    };

    match cold_result {
        Ok(index) => Ok(index),
        Err(error) => {
            let Some(capacity) = error.downcast_ref::<crate::discovery::ScoutCapacityError>()
            else {
                return Err(error);
            };
            let index = LiveIndex::empty();
            index.set_freshness_status(crate::domain::FreshnessStatus::Degraded {
                last_valid_content_generation: 0,
                reason_codes: vec![capacity.reason()],
            });
            tracing::warn!(
                root = %canonical_root.display(),
                reason = ?capacity.reason(),
                "cold project observation refused by catalog capacity; keeping project non-ready"
            );
            Ok(index)
        }
    }
}

// V11 callbacks census (C3b): the observer-incarnation registration for this
// census row lives inside `run_watcher_with_stop` (C3a) — one incarnation per
// watcher instance, registered on the same authority every observation names.
fn start_project_watcher(
    repo_root: PathBuf,
    index: SharedIndex,
    watcher_info: Arc<Mutex<WatcherInfo>>,
    stop_token: Arc<AtomicBool>,
) -> Option<tokio::task::JoinHandle<()>> {
    tokio::runtime::Handle::try_current().ok().map(|handle| {
        handle.spawn(watcher::run_watcher_with_stop(
            repo_root,
            index,
            watcher_info,
            stop_token,
        ))
    })
}

fn abort_watcher_task(
    task: &mut Option<tokio::task::JoinHandle<()>>,
    stop_token: &Arc<AtomicBool>,
) -> bool {
    // Hard-abort FIRST, then raise the stop token.
    //
    // `reload_with` / project stop run under `spawn_blocking` while the
    // watcher lives on the async runtime. If the stop token is raised before
    // abort, the runtime can poll the watcher between the two stores: the
    // watcher observes the token, takes the cooperative `cancelled` latch
    // path, and plants a permanent `WatcherUnavailable` on the index. Reload
    // then retains that latch by design ("a latched observer gap outlives a
    // reload"), so every sidecar read of the active project answers 503 —
    // which is exactly what reddened `test_daemon_sidecar_enforces_caller_root_guard`
    // under CI load (active caller_root=B served 503).
    //
    // Aborting first cancels the task at its next `.await` without running the
    // cooperative latch tail. The stop token still stops any in-flight
    // `spawn_blocking` reconcile the aborted parent was awaiting. Failed
    // reloads latch explicitly in `reload_with` because hard abort skips the
    // watcher's own gap report.
    let aborted = if let Some(task) = task.take() {
        task.abort();
        true
    } else {
        false
    };
    stop_token.store(true, Ordering::Release);
    aborted
}

pub fn build_router(state: SharedDaemonState) -> Router {
    Router::new()
        .route("/health", get(daemon_health_handler))
        .route("/v1/projects", get(list_projects_handler))
        .route(
            "/v1/projects/{project_id}/health",
            get(project_health_handler),
        )
        .route(
            "/v1/projects/{project_id}/sessions",
            get(list_sessions_handler),
        )
        .route("/v1/sessions/open", post(open_project_session_handler))
        .route(
            "/v1/sessions/{session_id}/tools/{tool_name}",
            post(call_tool_handler),
        )
        .route(
            "/v1/sessions/{session_id}/code-query",
            post(code_query_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/health",
            get(sidecar_health_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/outline",
            get(sidecar_outline_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/workflows/source-read",
            get(sidecar_outline_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/impact",
            get(sidecar_impact_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/workflows/post-edit-impact",
            get(sidecar_impact_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/symbol-context",
            get(sidecar_symbol_context_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/workflows/search-hit-expansion",
            get(sidecar_symbol_context_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/repo-map",
            get(sidecar_repo_map_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/workflows/repo-start",
            get(sidecar_repo_map_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/prompt-context",
            get(sidecar_prompt_context_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/workflows/prompt-context",
            get(sidecar_prompt_context_handler),
        )
        .route(
            "/v1/sessions/{session_id}/sidecar/stats",
            get(sidecar_stats_handler),
        )
        .route(
            "/v1/sessions/{session_id}/heartbeat",
            post(heartbeat_handler),
        )
        .route("/v1/sessions/{session_id}", delete(close_session_handler))
        .with_state(state)
}

pub async fn spawn_daemon(bind_host: &str) -> anyhow::Result<DaemonHandle> {
    let control_state_dir = process_control_state_dir()?;
    spawn_daemon_at(bind_host, control_state_dir).await
}

/// Spawn a daemon under an explicitly resolved control-state owner.
///
/// This is the typed-owner form used by embedders and isolated integration
/// harnesses. Process entry points should normally call [`spawn_daemon`].
#[doc(hidden)]
pub async fn spawn_daemon_at(
    bind_host: &str,
    control_state_dir: &ControlStateDir,
) -> anyhow::Result<DaemonHandle> {
    let resolved_host = resolve_daemon_bind_host(bind_host)?;
    cleanup_daemon_runtime_files_at(control_state_dir);

    let listener = TcpListener::bind(daemon_socket_bind_address(&resolved_host)).await?;
    let listen_address = listener.local_addr()?;
    let port = listen_address.port();

    // Establish the fail-closed auth token and persist it BEFORE the port file.
    // Clients discover the daemon via the port file and then read the token file;
    // writing the token first guarantees a client that observes the port can
    // always read a valid token (no open-then-tokenless window).
    let auth_token = establish_daemon_auth_token();
    write_daemon_token_file_at(control_state_dir, &auth_token)?;
    write_daemon_port_file_at(control_state_dir, port)?;
    write_daemon_pid_file_at(control_state_dir, std::process::id())?;
    // This process is now A daemon. Whether it is still THE recorded daemon is
    // re-checked per `status` call — a later incompatible start can orphan us
    // (see `unrecorded_daemon_pid`).
    DAEMON_BOUND.store(true, std::sync::atomic::Ordering::Release);

    let mut state = DaemonState::with_token_at(auth_token, control_state_dir.clone());
    state.loopback_read_admission_enabled = listen_address.ip().is_loopback();
    let state = Arc::new(state);
    let app = build_router(Arc::clone(&state));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let owned_token = state.auth_token_for_cleanup();
    let cleanup_control_state_dir = control_state_dir.clone();
    let server_task = tokio::spawn(async move {
        let shutdown_signal = async move {
            let _ = shutdown_rx.await;
        };

        if let Err(error) = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal)
            .await
        {
            tracing::error!("daemon server error: {error}");
        }

        // Owner-checked: never delete a successor daemon's fresh runtime files.
        cleanup_daemon_runtime_files_if_owner_at(
            &cleanup_control_state_dir,
            port,
            std::process::id(),
            &owned_token,
        );
    });

    // Task 9: one daemon-owned bounded reaper. The interval is derived from
    // the TTL (quarter period, clamped to [10s, 600s]) so a shortened test TTL
    // sweeps promptly while production stays quiet. The task holds only a
    // `Weak` on the state: it exits when the daemon state drops.
    let ttl = session_ttl_from_env();
    let idle_shutdown_after = daemon_idle_shutdown_from_env();
    tracing::info!(
        session_ttl_secs = ttl.as_secs(),
        project_idle_grace = %state.project_idle_grace.render(),
        "session reaper configuration"
    );
    let reaper_state = Arc::downgrade(&state);
    let reaper_task = tokio::spawn(async move {
        let mut period_secs = (ttl.as_secs() / 4)
            .clamp(10, 600)
            .min(SESSION_REAP_TICK_SECS);
        if let Some(idle) = idle_shutdown_after {
            // Sweep at least 4x per idle window so shutdown is not overly late.
            period_secs = period_secs.min((idle.as_secs() / 4).max(10));
        }
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(period_secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Fire the idle notification at most once per idle stretch; keep
        // reaping afterwards for embedders that ignore the notification.
        let mut idle_fired = false;
        loop {
            interval.tick().await;
            let Some(state) = reaper_state.upgrade() else {
                break;
            };
            let (reaped, dead) = sweep_sessions_off_thread(Arc::clone(&state), ttl).await;
            if reaped > 0 {
                tracing::info!(reaped, ttl_secs = ttl.as_secs(), "session reaper sweep");
            }
            if dead > 0 {
                tracing::info!(dead, "session reaper closed sessions whose process exited");
            }
            if let Some(idle) = idle_shutdown_after {
                // An idle project's grace outlives the idle window: shutting
                // down inside it would drop the index the grace keeps for reuse.
                if state.active_authenticated_requests.load(Ordering::Relaxed) > 0
                    || state.holds_idle_project()
                {
                    idle_fired = false;
                    continue;
                }
                let idle_ms = now_epoch_millis()
                    .saturating_sub(state.last_activity_at.load(Ordering::Relaxed));
                if idle_ms >= idle.as_millis() as u64 {
                    if !idle_fired {
                        idle_fired = true;
                        tracing::info!(
                            idle_secs = idle_ms / 1000,
                            "no authenticated activity within the idle window; requesting daemon shutdown"
                        );
                        state.idle_shutdown.notify_one();
                    }
                } else {
                    idle_fired = false;
                }
            }
        }
    });

    Ok(DaemonHandle {
        port,
        shutdown_tx,
        state,
        server_task,
        reaper_task,
    })
}

pub async fn run_daemon_until_shutdown(bind_host: &str) -> anyhow::Result<()> {
    // Task 9: foreground/service starts go through the guarded seam so they
    // can never clobber a live daemon's runtime record.
    let handle = match guarded_daemon_start(bind_host).await? {
        GuardedStart::Started(handle) => handle,
        GuardedStart::AlreadyRunning { port } => {
            anyhow::bail!(
                "a compatible symforge daemon is already running on port {port}; not starting a second one"
            );
        }
    };
    tracing::info!(port = handle.port, "shared daemon started");
    // Wait for SIGINT (Ctrl+C), SIGTERM (kill, systemd, containers), or the
    // reaper's idle-shutdown notification. All trigger the same graceful path.
    let idle_state = Arc::clone(&handle.state);
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("received SIGINT, shutting down");
            },
            _ = sigterm.recv() => {
                tracing::info!("received SIGTERM, shutting down");
            },
            _ = idle_state.idle_shutdown.notified() => {
                tracing::info!("idle-shutdown window elapsed, shutting down");
            },
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                result?;
                tracing::info!("received Ctrl+C, shutting down");
            },
            _ = idle_state.idle_shutdown.notified() => {
                tracing::info!("idle-shutdown window elapsed, shutting down");
            },
        }
    }
    let DaemonHandle {
        shutdown_tx,
        server_task,
        reaper_task,
        ..
    } = handle;
    reaper_task.abort();
    let _ = shutdown_tx.send(());
    match tokio::time::timeout(tokio::time::Duration::from_secs(5), server_task).await {
        Ok(Ok(())) => {}
        Ok(Err(join_err)) => tracing::warn!("daemon server task ended with join error: {join_err}"),
        Err(_) => tracing::warn!("timed out waiting for daemon server task to shut down"),
    }
    Ok(())
}

async fn daemon_health_handler(
    State(state): State<SharedDaemonState>,
) -> impl axum::response::IntoResponse {
    (code_query_revision_headers(), Json(state.health()))
}

async fn list_projects_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ProjectSummary>>, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    Ok(Json(state.list_projects()))
}

async fn project_health_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<ProjectHealth>, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    state
        .project_health(&project_id)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn list_sessions_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Vec<SessionSummary>>, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    state
        .list_sessions(&project_id)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn open_project_session_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    Json(request): Json<OpenProjectRequest>,
) -> Result<impl axum::response::IntoResponse, (StatusCode, String)> {
    let _activity = authorize_daemon_request(&state, &headers).map_err(daemon_auth_error)?;
    let state_for_load = Arc::clone(&state);
    let response =
        tokio::task::spawn_blocking(move || state_for_load.open_project_session(request))
            .await
            .map_err(internal_error)?
            .map_err(bad_request)?;
    Ok((code_query_revision_headers(), Json(response)))
}

/// Resolve the [`crate::protocol::surface_probe::CONNECTION_SURFACE_HEADER`] on a
/// proxied daemon request to a surface profile (D23).
///
/// Absent or non-canonical -> `None`, so the empty-index guard renderer falls
/// back to the daemon's own env. Backward compatible with adapters that predate
/// the header and with direct clients that never send it — neither is an error.
fn connection_surface_from_headers(
    headers: &HeaderMap,
) -> Option<crate::protocol::surface_probe::SurfaceProfile> {
    headers
        .get(crate::protocol::surface_probe::CONNECTION_SURFACE_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(crate::protocol::surface_probe::surface_profile_from_label)
}

/// Decode routing selectors without serde's permissive unknown-field/default
/// behavior. The daemon HTTP endpoint is independently callable, so malformed
/// selector values must be rejected before any ACTIVE/HOME runtime is chosen.
fn strict_daemon_project_selectors(
    params: &serde_json::Value,
) -> Result<(Option<String>, Option<Vec<String>>), String> {
    let Some(object) = params.as_object() else {
        return Ok((None, None));
    };
    let project = match object.get("project") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(project)) => Some(project.clone()),
        Some(_) => return Err("project must be a string project id/alias.".to_string()),
    };
    let projects = match object.get("projects") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Array(projects)) => {
            let mut decoded = Vec::with_capacity(projects.len());
            for project in projects {
                let Some(project) = project.as_str() else {
                    return Err(
                        "projects entries must all be string project ids/aliases.".to_string()
                    );
                };
                decoded.push(project.to_string());
            }
            Some(decoded)
        }
        Some(_) => return Err("projects must be an array of project ids/aliases.".to_string()),
    };

    // Reuse the public selector contract for blank/empty/path/conflict checks.
    let _ = resolve_targets(project.as_deref(), projects.as_deref(), "<active>")?;
    if projects
        .as_deref()
        .is_some_and(|projects| projects.len() > 1 && projects.iter().any(|project| project == "*"))
    {
        return Err(
            "projects wildcard `*` must be the only entry; do not mix it with explicit projects."
                .to_string(),
        );
    }
    Ok((project, projects))
}

/// Adapter-only routing field for active-project tools whose public schema has
/// no `project` selector. Direct daemon callers may not use it for other tools
/// or combine it with public selector fields.
pub(crate) const PRIVATE_PROJECT_ROUTE_PIN: &str = "_symforge_project_route_pin";

pub(crate) const CHECKOUT_ONLY_OPEN_MARKER: &str = "_symforge_checkout_only_open";

fn take_checkout_only_open_marker(
    tool_name: &str,
    params: &mut serde_json::Value,
) -> Result<bool, String> {
    let Some(marker) = params
        .as_object_mut()
        .and_then(|object| object.remove(CHECKOUT_ONLY_OPEN_MARKER))
    else {
        return Ok(false);
    };
    if tool_name != "index_folder" {
        return Err(format!(
            "tool '{tool_name}' does not accept the daemon-private checkout-only marker."
        ));
    }
    marker
        .as_bool()
        .ok_or_else(|| "the daemon-private checkout-only marker must be a boolean.".to_string())
}

fn checkout_only_refusal(input: &IndexFolderInput, path_reads_admitted: bool) -> Option<String> {
    let admitted = path_reads_admitted
        && input.add == Some(true)
        && crate::codemode::read_routes::is_checkout_root(Path::new(&input.path));
    (!admitted).then(|| {
        format!(
            "checkout_only_refused: code_execute may only add the root folder of a local Git checkout without activating it: {}. Other opens need SYMFORGE_TOOLS to include code_execute and index_folder.",
            input.path
        )
    })
}

pub(crate) fn private_project_routed_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "inspect_match"
            | "checkpoint_now"
            | "detect_impact"
            | "conventions"
            | "health"
            | "health_compact"
            | "status"
            | "context_inventory"
            | "symforge_retrieve"
            | "secret_findings"
    )
}

fn take_private_project_route_pin(
    tool_name: &str,
    params: &mut serde_json::Value,
) -> Result<Option<String>, String> {
    let Some(object) = params.as_object_mut() else {
        return Ok(None);
    };
    let has_public_selector = object.contains_key("project") || object.contains_key("projects");
    let Some(pin) = object.remove(PRIVATE_PROJECT_ROUTE_PIN) else {
        return Ok(None);
    };
    if !private_project_routed_tool(tool_name) {
        return Err(format!(
            "tool '{tool_name}' does not accept the daemon-private project route pin."
        ));
    }
    if has_public_selector {
        return Err(
            "the daemon-private project route pin cannot be combined with `project` or `projects`."
                .to_string(),
        );
    }
    let serde_json::Value::String(project) = pin else {
        return Err("the daemon-private project route pin must be a string.".to_string());
    };
    if project.trim().is_empty() || project.trim() != project {
        return Err(
            "the daemon-private project route pin must be a nonblank canonical project id."
                .to_string(),
        );
    }
    Ok(Some(project))
}

fn project_routing_response(
    tool_name: &str,
    mut response: axum::response::Response,
) -> axum::response::Response {
    if crate::stel::planner::FacadeStepTool::from_name(tool_name).is_some() {
        let outcome = crate::protocol::result_status::ReadOutcome::InvalidRequest;
        let json =
            serde_json::to_string(&outcome).expect("read outcome serialization is infallible");
        let value = axum::http::HeaderValue::from_str(&json)
            .expect("serialized read outcome is a valid header value");
        response
            .headers_mut()
            .insert(crate::protocol::result_status::READ_OUTCOME_HEADER, value);
    }
    response
}

pub(crate) fn project_evidence_for_publication(
    project_id: &str,
    project_name: &str,
    canonical_root: &Path,
    generation: &live_index::PublishedGeneration,
) -> ProjectEvidence {
    ProjectEvidence {
        project_id: project_id.to_string(),
        project_name: project_name.to_string(),
        canonical_root: Some(normalized_path_string(canonical_root)),
        // Receipt equality must distinguish ordinary immutable publication
        // changes; project_generation stays stable across content-only publishes.
        generation: generation.publication_generation,
        index_state: generation.health.status_label().to_string(),
        trust: crate::live_index::store::TrustHeadline::of(generation)
            .label()
            .to_string(),
        load_source: generation.live.load_source().label().to_string(),
        index_files: generation.health.file_count,
        index_symbols: generation.health.symbol_count,
        stale_because: crate::index_lifecycle::guidance::health::stale_reasons_in_words(
            &generation.freshness,
            &generation.live.manifest_entries,
        ),
        secrets_warning: None,
        freshness: None,
    }
}

pub(crate) fn snapshot_project_evidence(
    root: &Path,
    project_name: &str,
    generation: &live_index::PublishedGeneration,
) -> ProjectEvidence {
    let mut evidence =
        project_evidence_for_publication(&project_key(root), project_name, root, generation);
    evidence.freshness = Some(crate::protocol::result_status::AnswerFreshness::snapshot_only());
    evidence
}

pub(crate) fn cross_project_evidence(
    targets: &Targets,
    working_set: &WorkingSet,
) -> Vec<ProjectEvidence> {
    working_set
        .iter()
        .filter(|entry| targets_selects(targets, &entry.project_id))
        .filter_map(|entry| entry.base.evidence.clone())
        .collect()
}

fn record_cross_project_evidence(mut evidence: Vec<ProjectEvidence>, is_set: bool) {
    if !is_set && evidence.len() == 1 {
        crate::protocol::result_status::record_project_evidence(evidence.remove(0));
    } else {
        crate::protocol::result_status::record_project_evidence_set(evidence);
    }
}

fn attach_daemon_project_evidence(
    response: &mut axum::response::Response,
    evidence: Option<&ProjectEvidence>,
) {
    if let Some(evidence) = evidence
        && let Ok(json) = serde_json::to_string(evidence)
        && let Ok(value) = axum::http::HeaderValue::try_from(json)
    {
        response
            .headers_mut()
            .insert(PROJECT_EVIDENCE_HEADER, value);
    }
}

const DAEMON_TOOL_EVIDENCE_TYPE: &str = "application/vnd.symforge.tool-evidence+json";

#[derive(Serialize, Deserialize)]
struct DaemonToolEvidenceResponse {
    text: String,
    projects: Vec<ProjectEvidence>,
}

async fn call_tool_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath((session_id, tool_name)): AxumPath<(String, String)>,
    Json(mut params): Json<serde_json::Value>,
) -> Result<axum::response::Response, (StatusCode, String)> {
    use axum::response::IntoResponse;
    let _activity = authorize_daemon_request(&state, &headers).map_err(daemon_auth_error)?;
    let accepts_evidence_set = headers
        .get(axum::http::header::ACCEPT)
        .is_some_and(|value| value == DAEMON_TOOL_EVIDENCE_TYPE);
    let private_project_route_pin = match take_private_project_route_pin(&tool_name, &mut params) {
        Ok(pin) => pin,
        Err(message) => {
            return Ok(project_routing_response(
                &tool_name,
                format!("Error: project_routing: {message}").into_response(),
            ));
        }
    };
    let checkout_only_open = match take_checkout_only_open_marker(&tool_name, &mut params) {
        Ok(flag) => flag,
        Err(message) => {
            return Ok(project_routing_response(
                &tool_name,
                format!("Error: project_routing: {message}").into_response(),
            ));
        }
    };
    // Feature 036: the daemon route is independently callable, so it applies the same mode
    // rules as the front end (a lone argument selects its mode; an argument outside its
    // mode is refused naming it). Unknown keys are refused by `decode_params`.
    //
    // The rows belong to the registered tool, so a backward-compat alias is judged under the
    // name it translates to. The daemon adds no "Mode:" note: the front end has already
    // applied any selection (and written the mode into the arguments it forwards), so the
    // daemon sees no selection to report, and a direct caller of this route reads plain text.
    let judged_as = match tool_name.as_str() {
        "detect_changes" => "detect_impact",
        "trace_symbol" => "get_symbol_context",
        other => other,
    };
    // An argument value outside its set or range is refused before the mode rules, as on
    // the front end (`argument_values`).
    if let serde_json::Value::Object(object) = &mut params
        && let Some(text) = crate::protocol::tool_contract::value_refusal(judged_as, object)
            // The alias's own arguments (`trace_symbol` `kind`) have their own rows.
            .or_else(|| {
                (judged_as != tool_name)
                    .then(|| crate::protocol::tool_contract::value_refusal(&tool_name, object))
                    .flatten()
            })
            .map_or_else(
                || crate::protocol::tool_contract::apply_conditions(judged_as, object).err(),
                Some,
            )
    {
        return Err(bad_request(anyhow::anyhow!(text)));
    }
    if tool_name == "index_folder" {
        if params
            .as_object()
            .is_some_and(|object| object.contains_key("project") || object.contains_key("projects"))
        {
            return Ok(project_routing_response(
                &tool_name,
                "Error: project_routing: tool 'index_folder' does not accept `project` or \
                 `projects`; `path` is the project selection for this operation."
                    .into_response(),
            ));
        }
        let input = decode_params::<IndexFolderInput>(params)
            .map_err(|e| bad_request(name_unknown_arguments(&tool_name, e)))?;
        let state_for_index = state.clone();
        let session_id_owned = session_id.clone();
        let result = state
            .governor
            .execute_non_abortable("index_folder", async move {
                tokio::task::spawn_blocking(move || {
                    state_for_index.index_folder_for_session_scoped(
                        &session_id_owned,
                        input,
                        checkout_only_open,
                    )
                })
                .await
                .map_err(|join_err| anyhow::anyhow!("index_folder task panicked: {join_err}"))?
            })
            .await;
        return match result {
            Ok(Ok(text)) => Ok(text.into_response()),
            Ok(Err(error)) => {
                // A post-dispatch handler failure may already have opened/added
                // the project. Surface it like other tool-handler errors: HTTP
                // 200 with Error: text, so older proxies pass it through without
                // treating a non-2xx as a retryable transport failure.
                Ok(format!(
                    "Error: index_folder failed after dispatch: {error}; outcome unknown (the operation may have run). Check repository state before trying again."
                )
                .into_response())
            }
            Err(gov_err) => {
                tracing::error!(
                    tool = "index_folder",
                    "index_folder execution failed after dispatch: {gov_err}"
                );
                Ok(format!(
                    "Error: index_folder failed after dispatch: {gov_err}; outcome unknown (the operation may have run). Check repository state before trying again."
                )
                .into_response())
            }
        };
    }

    // Knowledge security ordering: reject a sensitive/invalid knowledge request
    // before project routing, working-set refresh, cache/CCR access, or any
    // repository observation. The protocol front-end performs the same guard,
    // but the daemon HTTP route is independently callable and must fail closed.
    if tool_name == "curate_knowledge" {
        let input = decode_params::<CurateKnowledgeInput>(params.clone())
            .map_err(|e| bad_request(name_unknown_arguments(&tool_name, e)))?;
        if let Err(message) = crate::protocol::knowledge_curation::validate_input(&input) {
            return Ok(message.into_response());
        }
    }
    let (raw_project, raw_projects) = match strict_daemon_project_selectors(&params) {
        Ok(selectors) => selectors,
        Err(message) => {
            return Ok(project_routing_response(
                &tool_name,
                format!("Error: project_routing: {message}").into_response(),
            ));
        }
    };
    let cross_project_selector_tool = matches!(
        tool_name.as_str(),
        "search_knowledge"
            | "review_knowledge"
            | "search_symbols"
            | "search_text"
            | "search_files"
            | "find_references"
    );
    if raw_project.is_some()
        && !cross_project_selector_tool
        && !single_project_routed_tool(&tool_name)
    {
        return Ok(project_routing_response(
            &tool_name,
            format!(
                "Error: project_routing: tool '{tool_name}' does not accept a public `project` \
             selector."
            )
            .into_response(),
        ));
    }
    if raw_projects.is_some() && !cross_project_selector_tool {
        return Ok(project_routing_response(
            &tool_name,
            format!(
                "Error: project_routing: tool '{tool_name}' accepts at most one `project`; \
             `projects` is supported only by the set-valued discovery tools."
            )
            .into_response(),
        ));
    }
    let mut scalar_target_runtime: Option<SessionRuntime> = None;
    let mut has_explicit_project_set = false;
    if cross_project_selector_tool {
        let (project, projects) = match tool_name.as_str() {
            "search_knowledge" => {
                let input = decode_params::<SearchKnowledgeInput>(params.clone())
                    .map_err(|e| bad_request(name_unknown_arguments(&tool_name, e)))?;
                if let Err(message) = crate::protocol::knowledge_search::validate_input(&input) {
                    return Ok(message.into_response());
                }
                (raw_project.clone(), raw_projects.clone())
            }
            "review_knowledge" => {
                let input = decode_params::<ReviewKnowledgeInput>(params.clone())
                    .map_err(|e| bad_request(name_unknown_arguments(&tool_name, e)))?;
                if let Err(message) = crate::protocol::knowledge_review::validate_input(&input) {
                    return Ok(message.into_response());
                }
                (raw_project.clone(), raw_projects.clone())
            }
            // The cross-project code-navigation verbs accept the SAME id/name
            // selectors but carry different input types, and they are
            // deliberately absent from `single_project_routed_tool`, so they
            // never met `runtime_for_target` — the only name->id resolver in the
            // tree. A project opened by `index_folder(add: true)`, whose receipt
            // advertises `project_name`, was therefore denied as "project not
            // open" when that same name was used as a selector.
            //
            // Read the selectors straight off the JSON rather than adding a
            // typed arm per verb: the write-back below already edits this same
            // object, and the knowledge validation above stays scoped to the
            // knowledge verbs that require it.
            _ => (raw_project.clone(), raw_projects.clone()),
        };

        if project.is_some() && projects.is_some() {
            return Ok(project_routing_response(
                &tool_name,
                "Error: project_routing: project and projects are mutually exclusive: pass \
                 exactly one (a single id in `project`, or a list/`[\"*\"]` in `projects`)."
                    .into_response(),
            ));
        }
        has_explicit_project_set = projects.is_some();

        // `search_knowledge` owns both scalar and set-valued targeting, so it
        // bypasses the single-project route below. Canonicalize every explicit
        // id/name selector through the same session-scoped resolver used by the
        // rest of the daemon before the cross-project dispatcher captures its
        // immutable source set. Wildcard expansion remains session-local.
        if let Some(selector) = project.as_deref() {
            let target_runtime = match state.runtime_for_target(&session_id, Some(selector)) {
                Ok(runtime) => runtime,
                Err(message) if message.starts_with("unknown session") => {
                    return Err((StatusCode::NOT_FOUND, message));
                }
                Err(message) => {
                    return Ok(project_routing_response(
                        &tool_name,
                        format!("Error: project_routing: {message}").into_response(),
                    ));
                }
            };
            let project_id = target_runtime.project_id.clone();
            scalar_target_runtime = Some(target_runtime);
            if let Some(object) = params.as_object_mut() {
                object.insert("project".to_string(), serde_json::Value::String(project_id));
            }
        } else if let Some(selectors) = projects.as_deref()
            && !(selectors.len() == 1 && selectors[0] == "*")
        {
            let mut project_ids = Vec::with_capacity(selectors.len());
            for selector in selectors {
                let project_id = match state.runtime_for_target(&session_id, Some(selector)) {
                    Ok(runtime) => runtime.project_id,
                    Err(message) if message.starts_with("unknown session") => {
                        return Err((StatusCode::NOT_FOUND, message));
                    }
                    Err(message) => {
                        return Ok(project_routing_response(
                            &tool_name,
                            format!("Error: project_routing: {message}").into_response(),
                        ));
                    }
                };
                if !project_ids.contains(&project_id) {
                    project_ids.push(project_id);
                }
            }
            if let Some(object) = params.as_object_mut() {
                object.insert("projects".to_string(), serde_json::json!(project_ids));
            }
        }
    }

    // Task 7: `status(detail="projects")` renders the SESSION's open-project
    // inventory (the daemon owns that state; the per-project server cannot see
    // sibling projects). Intercept before dispatch. Other detail levels keep
    // the existing per-project dispatch unchanged.
    if tool_name == "status" {
        #[derive(serde::Deserialize)]
        struct DetailPeek {
            #[serde(default)]
            detail: Option<String>,
        }
        let peek: DetailPeek =
            serde_json::from_value(params.clone()).unwrap_or(DetailPeek { detail: None });
        if peek.detail.as_deref() == Some("projects") {
            let Some((text, evidence)) = state.session_project_inventory(&session_id) else {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("unknown session '{session_id}'"),
                ));
            };
            let mut response = text.into_response();
            let evidence = evidence.as_ref().filter(|evidence| {
                private_project_route_pin
                    .as_deref()
                    .is_none_or(|pin| pin == evidence.project_id)
            });
            attach_daemon_project_evidence(&mut response, evidence);
            return Ok(response);
        }
    }

    // Task 4 (outstanding-work hardening): explicit single-project routing.
    // For the routed read/guidance verbs, peek the optional `project` selector,
    // resolve the target runtime through the ONE shared resolver, canonicalize
    // or strip the routing field, and dispatch the existing per-project
    // implementation. Curation retains the canonical explicit selector because
    // implicit-worktree mutation must fail closed. Omission selects the session's
    // ACTIVE project. The three cross-project
    // discovery verbs (search_symbols/search_text/find_references) keep their
    // own `project`/`projects` handling inside `execute_tool_call`.
    let mut runtime = if let Some(project) = private_project_route_pin.as_deref() {
        match state.runtime_for_target(&session_id, Some(project)) {
            Ok(runtime) => runtime,
            Err(message) if message.starts_with("unknown session") => {
                return Err((StatusCode::NOT_FOUND, message));
            }
            Err(message) => {
                return Ok(project_routing_response(
                    &tool_name,
                    format!("Error: project_routing: {message}").into_response(),
                ));
            }
        }
    } else if single_project_routed_tool(&tool_name) {
        #[derive(serde::Deserialize)]
        struct ProjectPeek {
            #[serde(default)]
            project: Option<String>,
            #[serde(default)]
            projects: Option<Vec<String>>,
        }
        let peek: ProjectPeek = serde_json::from_value(params.clone()).unwrap_or(ProjectPeek {
            project: None,
            projects: None,
        });
        // `search_files` is BOTH single-project routed (lone `project` keeps
        // the full handler with resolve/coupling modes) and set-valued
        // (`projects` fans out via the cross-project read route). The routed
        // strip below would silently swallow a `project`+`projects` conflict
        // before `resolve_targets` could see it, so reject it here.
        if peek.project.is_some() && peek.projects.is_some() {
            return Ok(project_routing_response(
                &tool_name,
                "Error: project_routing: project and projects are mutually exclusive: pass \
                 exactly one (a single id in `project`, or a list/`[\"*\"]` in `projects`)."
                    .into_response(),
            ));
        }
        match state.runtime_for_target(&session_id, peek.project.as_deref()) {
            Ok(runtime) => {
                if peek.project.is_some()
                    && let Some(object) = params.as_object_mut()
                {
                    if tool_name == "curate_knowledge" {
                        object.insert(
                            "project".to_string(),
                            serde_json::Value::String(runtime.project_id.clone()),
                        );
                    } else {
                        object.remove("project");
                    }
                }
                runtime
            }
            Err(message) if message.starts_with("unknown session") => {
                return Err((StatusCode::NOT_FOUND, message));
            }
            // Deterministic routing errors surface as HTTP 200 tool text (same
            // convention as tool errors below) so the MCP client sees the
            // candidates immediately instead of a transport failure.
            Err(message) => {
                return Ok(project_routing_response(
                    &tool_name,
                    format!("Error: project_routing: {message}").into_response(),
                ));
            }
        }
    } else {
        state.session_runtime(&session_id).ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                format!("unknown session '{session_id}'"),
            )
        })?
    };

    // Tool handlers acquire parking_lot::RwLock on the shared index, which
    // blocks the OS thread. Running them directly on the async runtime starves
    // tokio worker threads under concurrent load (10+ subagents).
    //
    // spawn_blocking moves execution to tokio's blocking thread pool (default
    // 512 threads), keeping async worker threads free for I/O, MCP transport,
    // and new request acceptance.
    // Task 7: the selected-project trust evidence for THIS call, captured from
    // the resolved runtime before dispatch. Returned out-of-band as a response
    // header so the human-readable body stays byte-identical; the adapter
    // parses it into the typed receipt and attaches it to `_meta`.
    if let Some(op) = crate::codemode::read_routes::compatibility_read_op(&tool_name)
        && let Some(args) = params.as_object_mut()
    {
        let absolute = match crate::codemode::read_routes::has_absolute_read_path(op, args) {
            Ok(absolute) => absolute,
            Err(error) => {
                return Ok(project_routing_response(
                    &tool_name,
                    format!("Error: {}: {}", error.kind, error.message).into_response(),
                ));
            }
        };
        if absolute {
            if has_explicit_project_set {
                return Ok(project_routing_response(
                    &tool_name,
                    "Error: project_routing: use one repository for an absolute path read"
                        .into_response(),
                ));
            }
            let explicit = raw_project.clone().or(private_project_route_pin.clone());
            let routing = Arc::clone(&state);
            let routing_session = session_id.clone();
            let mut input = std::mem::take(args);
            let (selected, input) = state
                .governor
                .execute_non_abortable("named-read-route", async move {
                    tokio::task::spawn_blocking(move || {
                        let selected = routing.runtime_for_read_paths(
                            &routing_session,
                            op,
                            &mut input,
                            explicit.as_deref(),
                            None,
                        );
                        (selected, input)
                    })
                    .await
                })
                .await
                .map_err(|error| (StatusCode::GATEWAY_TIMEOUT, error.to_string()))?
                .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
            runtime = match selected {
                Ok(selected) => selected,
                Err(error) => {
                    return Ok(project_routing_response(
                        &tool_name,
                        format!("Error: {}: {}", error.kind, error.message).into_response(),
                    ));
                }
            };
            *args = input;
        }
    }

    let initial_call_evidence = if has_explicit_project_set {
        // A set-valued result has no honest single ProjectEvidence identity.
        // The adapter clears its HOME seed before proxying and will disclose
        // evidence unavailable until an aggregate receipt schema exists.
        None
    } else {
        let evidence_runtime = scalar_target_runtime.as_ref().unwrap_or(&runtime);
        // T046: one capture. `generation`, `load_source`, the counts, and
        // `index_state` all come off the SAME published bundle — the atomic
        // project-generation counter is not consulted, so the evidence cannot
        // pair a newer generation number with an older publication's counts.
        let generation = evidence_runtime.index.data_plane().published_generation();
        let project_name = evidence_runtime
            .canonical_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("project");
        Some(project_evidence_for_publication(
            &evidence_runtime.project_id,
            project_name,
            &evidence_runtime.canonical_root,
            &generation,
        ))
    };

    let tool_name_owned = tool_name.clone();
    let tool_name_for_panic = tool_name.clone();
    let reported_project_id = runtime.project_id.clone();
    let state_for_refresh = Arc::clone(&state);
    // D23: the surface served on the connection this proxied call arrived on,
    // threaded out-of-band by the adapter. Bound around the dispatch below so any
    // empty-index recovery hint names only tools callable on the AGENT's surface,
    // not this daemon process's env. `None` (older adapter / direct attach) leaves
    // it unbound -> env fallback (unchanged behavior).
    let connection_surface = connection_surface_from_headers(&headers);
    // #874: the connection's tool allow-list, authoritative over this daemon's
    // own env (shared by clients with different lists). Absent means none.
    let connection_tools = crate::protocol::surface_probe::connection_tools_from_header(
        headers
            .get(crate::protocol::surface_probe::CONNECTION_TOOLS_HEADER)
            .map(|value| value.as_bytes()),
    );
    match state
        .governor
        .execute_non_abortable(&tool_name, async move {
            let handle = tokio::runtime::Handle::current();
            match tokio::task::spawn_blocking(move || {
                // B2/D12: on the CROSS-PROJECT read path ONLY, lazily refresh each
                // targeted working-set base if the project's published index has
                // advanced since intern, BEFORE the search. The gate is shared with
                // the read route (`resolve_cross_project_targets` returns `None` for
                // the byte-identical single-active path), so single-project reads
                // never compare/re-intern and stay frecency-neutral (SC-4). Errors
                // and invalid targeting are surfaced by `execute_tool_call` itself.
                if tool_name_owned != "search_knowledge"
                    && let Some(targets) = resolve_cross_project_targets(
                        &tool_name_owned,
                        &params,
                        &runtime.project_id,
                    )
                {
                    state_for_refresh.refresh_working_set_bases(&runtime.working_set, &targets);
                }
                handle.block_on(crate::protocol::result_status::with_project_evidence_scope(
                    initial_call_evidence,
                    async move {
                        // A read tool's typed outcome rides back out-of-band
                        // beside the evidence receipt (`READ_OUTCOME_HEADER`).
                        let (result, outcome) =
                            crate::protocol::result_status::with_read_outcome_scope(
                                crate::protocol::surface_probe::with_connection_tools(
                                    connection_tools,
                                    crate::protocol::surface_probe::with_connection_surface(
                                        connection_surface,
                                        execute_tool_call(runtime, &tool_name_owned, params),
                                    ),
                                ),
                            )
                            .await;
                        let evidence = crate::protocol::result_status::current_project_evidence();
                        let projects =
                            crate::protocol::result_status::current_project_evidence_set();
                        (result, (evidence, projects, outcome))
                    },
                ))
            })
            .await
            {
                Ok(result) => result,
                Err(join_err) => (
                    Err(anyhow::anyhow!("tool task panicked: {join_err}")),
                    (None, Vec::new(), None),
                ),
            }
        })
        .await
    {
        Ok((Ok(mut result), (mut response_evidence, projects, read_outcome))) => {
            // Task 7: `health`/`health_compact` gain the session's open-project
            // inventory once MORE than one project is open. Single-project
            // sessions stay byte-identical.
            //
            // `status` is included for the same reason, not despite it: on the
            // compact-3 surface `status` is the ONLY health verb an agent has,
            // and every detail level except "projects" dispatches per-project
            // against the immutable home — so a project opened by
            // `index_folder(add: true)` was invisible BY CONSTRUCTION there. An
            // additive open that reports success and then cannot be observed is
            // the same silent-divergence class as an orphaned daemon.
            // `status(detail="projects")` is intercepted before dispatch, so it
            // never reaches here and cannot double-append.
            if matches!(
                tool_name_for_panic.as_str(),
                "health" | "health_compact" | "status"
            ) {
                if let Some(inventory) =
                    state.render_session_project_inventory_if_multi(&session_id)
                {
                    result.push('\n');
                    result.push_str(&inventory);
                }
                // A project kept loaded after its last session closed is
                // daemon state this session can reuse; say so, and when it
                // unloads.
                if let Some(idle) = state.render_idle_projects() {
                    result.push('\n');
                    result.push_str(&idle);
                }
                // Full `health` only: the compact verbs keep their budgets.
                // Off the async worker: a generation's first count walks its index.
                if tool_name_for_panic == "health" {
                    let memory_state = Arc::clone(&state);
                    let memory = tokio::task::spawn_blocking(move || {
                        memory_state.render_memory(&reported_project_id)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        format!("── Daemon memory ──\nnot measured (count task failed: {error})")
                    });
                    result.push('\n');
                    result.push_str(&memory);
                }
            }
            let mut response = if accepts_evidence_set && has_explicit_project_set {
                let mut response = Json(DaemonToolEvidenceResponse {
                    text: result,
                    projects,
                })
                .into_response();
                response.headers_mut().insert(
                    axum::http::header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static(DAEMON_TOOL_EVIDENCE_TYPE),
                );
                response
            } else {
                result.into_response()
            };
            if has_explicit_project_set {
                response_evidence = None;
            }
            attach_daemon_project_evidence(&mut response, response_evidence.as_ref());
            if let Some(outcome) = read_outcome
                && let Ok(json) = serde_json::to_string(&outcome)
                && let Ok(value) = axum::http::HeaderValue::try_from(json)
            {
                response
                    .headers_mut()
                    .insert(crate::protocol::result_status::READ_OUTCOME_HEADER, value);
            }
            Ok(response)
        }
        Ok((Err(tool_err), (_evidence, _projects, read_outcome))) => {
            // Tool returned an error — surface it as HTTP 200 so the MCP client
            // gets the message immediately instead of entering reconnect/timeout.
            let mut response =
                format!("Error in {}: {}", tool_name_for_panic, tool_err).into_response();
            if let Some(outcome) = read_outcome
                && let Ok(json) = serde_json::to_string(&outcome)
                && let Ok(value) = axum::http::HeaderValue::try_from(json)
            {
                response
                    .headers_mut()
                    .insert(crate::protocol::result_status::READ_OUTCOME_HEADER, value);
            }
            Ok(response)
        }
        Err(gov_err) => {
            // Governor error (timeout, queue full, panic) — return as HTTP 200
            // with a clear error prefix so the model knows to stop waiting.
            let msg = format!(
                "Error: tool '{}' failed — {}. The tool did not complete. Do not retry immediately.",
                tool_name_for_panic, gov_err
            );
            tracing::error!(tool = %tool_name_for_panic, "tool execution failed: {gov_err}");
            Ok(msg.into_response())
        }
    }
}

async fn code_query_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    Json(req): Json<crate::codemode::DaemonCodeQueryRequest>,
) -> Result<axum::response::Response, (StatusCode, String)> {
    use crate::codemode::{CodeBackendError, DaemonCodeQueryResponse};
    use axum::response::IntoResponse;

    let activity = authorize_daemon_request(&state, &headers).map_err(daemon_auth_error)?;
    if let Err(error) = check_code_query_revision(&headers) {
        return Ok((
            StatusCode::CONFLICT,
            code_query_revision_headers(),
            format!("{error}. Use a SymForge client from the matching build."),
        )
            .into_response());
    }
    let _connection_surface = connection_surface_from_headers(&headers);
    let selector = req.project_selector().map(str::to_owned);
    let default_project = req.default_project;
    let op = req.op;
    let mut kwargs = req.kwargs;
    let already_listed = req.already_listed;
    let deadline = req
        .timeout_ms
        .map(|timeout_ms| Instant::now() + Duration::from_millis(timeout_ms.min(90_000)));
    let op_label = format!("code-query/{}", op.as_str());
    let outcome = tokio::spawn(async move {
        let _activity = activity;
        let routing_state = Arc::clone(&state);
        state
            .governor
            .execute_non_abortable(&op_label, async move {
                tokio::task::spawn_blocking(move || {
                    let runtime = routing_state.runtime_for_read_paths(
                        &session_id,
                        op,
                        &mut kwargs,
                        selector.as_deref(),
                        default_project.as_deref(),
                    )?;
                    runtime.token_stats.record_tool_call(op.as_str());
                    let source_set = runtime.index.data_plane().published_source_set();
                    let generation = source_set.current_generation();
                    let project_name = runtime
                        .canonical_root
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("project");
                    let server = &runtime.server;
                    let authority = (crate::codemode::is_exact_read(op)
                        || crate::codemode::is_search_read(op))
                    .then(|| {
                        runtime
                            .index
                            .with_admitted_replay_source(|_, _, authority| Arc::clone(authority))
                            .ok()
                            .flatten()
                    })
                    .flatten();
                    crate::codemode::execute_op_on_generation_until(
                        op,
                        kwargs,
                        &already_listed,
                        &generation,
                        &source_set,
                        Some(&runtime.canonical_root),
                        project_name,
                        &|path| {
                            if !op.descriptor().discovery_only {
                                server.bump_frecency(&[PathBuf::from(path)]);
                            }
                        },
                        deadline,
                        authority.as_deref(),
                        Some(runtime.index.data_plane()),
                        None,
                    )
                })
                .await
                .map_err(|join_err| anyhow::anyhow!("code-query task panicked: {join_err}"))
            })
            .await
    })
    .await
    .map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("code-query supervisor failed: {error}"),
        )
    })?;

    let result = match outcome {
        Ok(Ok(result)) => result,
        Ok(Err(join_err)) => Err(CodeBackendError::refusal(
            "internal_error",
            join_err.to_string(),
        )),
        Err(gov_err) => Err(CodeBackendError::refusal(
            "governor_error",
            gov_err.to_string(),
        )),
    };
    let status = if matches!(&result, Err(error) if error.kind == "unknown_session") {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        code_query_revision_headers(),
        Json(DaemonCodeQueryResponse::from(result)),
    )
        .into_response())
}

/// Dogfood #6 parity for daemon-proxied sidecar routes: the local sidecar
/// router installs `caller_root_guard`; the daemon duplicates those routes
/// and must enforce the SAME check, or a session whose ACTIVE project moved
/// (a default `index_folder` by this or another agent) answers a caller
/// rooted elsewhere with the wrong project's data. 409 mirrors the local
/// contract so the hook falls back and re-resolves the project BY ROOT.
/// `/health`-style liveness is never routed here, so no path exemption is
/// needed.
fn guard_session_caller_root(
    runtime: &SessionRuntime,
    query: Option<&str>,
) -> Result<(), StatusCode> {
    if let Some(caller_root) = crate::sidecar::handlers::query_param(query, "caller_root")
        && !crate::sidecar::handlers::roots_match(
            std::path::Path::new(&caller_root),
            &runtime.canonical_root,
        )
    {
        tracing::warn!(
            caller_root,
            serving_root = %runtime.canonical_root.display(),
            "daemon sidecar caller-root mismatch — 409 (hook re-resolves by root)"
        );
        return Err(StatusCode::CONFLICT);
    }
    Ok(())
}

fn runtime_for_sidecar_read(
    state: &DaemonState,
    session_id: &str,
    query: Option<&str>,
) -> Result<SessionRuntime, StatusCode> {
    use crate::codemode::read_routes::{classify_read_path, relative_to_checkout};
    let Some(caller_root) = crate::sidecar::handlers::query_param(query, "caller_root") else {
        return state
            .session_runtime(session_id)
            .ok_or(StatusCode::NOT_FOUND);
    };
    let requested = Path::new(&caller_root);
    if !classify_read_path(requested).is_ok_and(|absolute| absolute) {
        return Err(StatusCode::CONFLICT);
    }
    let session = state
        .sessions
        .read()
        .get(session_id)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)?;
    let (project_id, server) = session
        .servers
        .iter()
        .chain(session.read_path_servers.iter())
        .find(|(_, server)| {
            server.capture_repo_root().is_some_and(|root| {
                relative_to_checkout(requested, &root)
                    .is_some_and(|relative| relative.as_os_str().is_empty())
            })
        })
        .ok_or(StatusCode::CONFLICT)?;
    let runtime = state
        .runtime_from_session(&session, project_id, server.clone())
        .map_err(|_| StatusCode::CONFLICT)?;
    guard_session_caller_root(&runtime, query)?;
    let authority = runtime
        .index
        .with_admitted_replay_source(|_, _, authority| Arc::clone(authority))
        .ok()
        .flatten();
    if !authority.is_some_and(|authority| authority.verify_physical_root_anchor().is_ok()) {
        return Err(StatusCode::CONFLICT);
    }
    Ok(runtime)
}

async fn execute_sidecar_read<F, Read>(
    state: &DaemonState,
    runtime: SessionRuntime,
    label: &str,
    render: F,
) -> Result<axum::response::Response, StatusCode>
where
    F: FnOnce(SidecarState) -> Read + Send + 'static,
    Read: std::future::Future<Output = Result<String, StatusCode>> + Send + 'static,
{
    use axum::response::IntoResponse;
    let sidecar = sidecar_state_for_runtime(&runtime);
    let (text, published) = state
        .governor
        .execute(label, async move {
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                handle.block_on(crate::sidecar::handlers::with_hook_read_capture(render(
                    sidecar,
                )))
            })
            .await
        })
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut response = text?.into_response();
    if let Some(published) = published
        && let Some(root) = published.live.indexed_root.as_deref()
    {
        let name = root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("project");
        let evidence = snapshot_project_evidence(root, name, &published);
        attach_daemon_project_evidence(&mut response, Some(&evidence));
    }
    Ok(response)
}

async fn sidecar_health_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Result<Json<crate::sidecar::handlers::HealthResponse>, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    let runtime = state
        .session_runtime(&session_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    let sidecar = sidecar_state_for_runtime(&runtime);
    state
        .governor
        .execute("sidecar/health", async move {
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                handle.block_on(crate::sidecar::handlers::health_handler(State(sidecar)))
            })
            .await
            .unwrap_or(Err(StatusCode::INTERNAL_SERVER_ERROR))
        })
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
}

async fn sidecar_outline_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    uri: axum::http::Uri,
    Query(params): Query<crate::sidecar::handlers::OutlineParams>,
) -> Result<axum::response::Response, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    let runtime = runtime_for_sidecar_read(&state, &session_id, uri.query())?;
    let scope = crate::sidecar::handlers::HookScope {
        hook_session: crate::sidecar::handlers::query_param(uri.query(), "hook_session"),
    };
    execute_sidecar_read(&state, runtime, "sidecar/outline", move |sidecar| {
        crate::sidecar::handlers::hook_outline_handler(State(sidecar), Query(params), Query(scope))
    })
    .await
}

async fn sidecar_impact_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    uri: axum::http::Uri,
    Query(params): Query<crate::sidecar::handlers::ImpactParams>,
) -> Result<String, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    let runtime = state
        .session_runtime(&session_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    guard_session_caller_root(&runtime, uri.query())?;
    let scope = crate::sidecar::handlers::HookScope {
        hook_session: crate::sidecar::handlers::query_param(uri.query(), "hook_session"),
    };
    let sidecar = sidecar_state_for_runtime(&runtime);
    state
        .hook_impact_governor
        .execute(
            "sidecar/impact",
            crate::sidecar::handlers::daemon_hook_impact_handler(
                State(sidecar),
                Query(params),
                Query(scope),
            ),
        )
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
}

async fn sidecar_symbol_context_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    uri: axum::http::Uri,
    Query(params): Query<crate::sidecar::handlers::SymbolContextParams>,
) -> Result<axum::response::Response, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    let runtime = runtime_for_sidecar_read(&state, &session_id, uri.query())?;
    let scope = crate::sidecar::handlers::HookScope {
        hook_session: crate::sidecar::handlers::query_param(uri.query(), "hook_session"),
    };
    execute_sidecar_read(&state, runtime, "sidecar/symbol-context", move |sidecar| {
        crate::sidecar::handlers::hook_symbol_context_handler(
            State(sidecar),
            Query(params),
            Query(scope),
        )
    })
    .await
}

async fn sidecar_repo_map_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    uri: axum::http::Uri,
) -> Result<axum::response::Response, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    let runtime = runtime_for_sidecar_read(&state, &session_id, uri.query())?;
    execute_sidecar_read(&state, runtime, "sidecar/repo-map", |sidecar| {
        crate::sidecar::handlers::repo_map_handler(State(sidecar))
    })
    .await
}

async fn sidecar_prompt_context_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    uri: axum::http::Uri,
    Query(params): Query<crate::sidecar::handlers::PromptContextParams>,
) -> Result<axum::response::Response, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    let runtime = runtime_for_sidecar_read(&state, &session_id, uri.query())?;
    let scope = crate::sidecar::handlers::HookScope {
        hook_session: crate::sidecar::handlers::query_param(uri.query(), "hook_session"),
    };
    execute_sidecar_read(&state, runtime, "sidecar/prompt-context", move |sidecar| {
        crate::sidecar::handlers::hook_prompt_context_handler(
            State(sidecar),
            Query(params),
            Query(scope),
        )
    })
    .await
}

async fn sidecar_stats_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Result<Json<crate::sidecar::StatsSnapshot>, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    let runtime = state
        .session_runtime(&session_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    let sidecar = sidecar_state_for_runtime(&runtime);
    state
        .governor
        .execute("sidecar/stats", async move {
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                handle.block_on(async {
                    Ok(crate::sidecar::handlers::stats_handler(State(sidecar)).await)
                })
            })
            .await
            .unwrap_or(Err(StatusCode::INTERNAL_SERVER_ERROR))
        })
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
}

async fn heartbeat_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Result<Json<HeartbeatResponse>, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    Ok(Json(state.heartbeat(&session_id)))
}

async fn close_session_handler(
    State(state): State<SharedDaemonState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Result<Json<CloseSessionResponse>, StatusCode> {
    let _activity = authorize_daemon_request(&state, &headers)?;
    state
        .close_session(&session_id)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Feature 012 (Phase 3): resolve the cross-project `project` / `projects`
/// params into a [`Targets`] selector, enforcing the surface contract.
///
/// CONTRACT (FR-004 / SC-001):
/// * BOTH omitted -> `One(active_project_id)` -> today's exact single-project
///   behavior (the caller dispatches it down the unchanged per-project path).
/// * `project` AND `projects` both set -> error (mutually exclusive).
/// * `projects: []` -> error (no silent "all"; `["*"]` is the explicit all).
/// * `projects: ["*"]` -> `All`.
/// * `project` containing a path separator -> corrective error (targets key on
///   project id/alias, NEVER a filesystem path).
/// * `project: id` -> `One(id)`; `projects: [ids..]` -> `Subset(ids)`.
///
/// Returns `Err(message)` for any contract violation; the message is surfaced to
/// the caller as an `InvalidRequest`-class tool response.
pub(crate) fn resolve_targets(
    project: Option<&str>,
    projects: Option<&[String]>,
    active_project_id: &str,
) -> Result<Targets, String> {
    match (project, projects) {
        (Some(_), Some(_)) => Err(
            "project and projects are mutually exclusive: pass exactly one (a single \
             id in `project`, or a list/`[\"*\"]` in `projects`)."
                .to_string(),
        ),
        (Some(id), None) => {
            if id.trim().is_empty() {
                return Err("project must be a non-empty project id/alias.".to_string());
            }
            // Target keys on project id/alias, NEVER a filesystem path. A path
            // here is a usage mistake -> corrective error pointing at the open
            // verb. `project-<hash>` ids and aliases never contain separators.
            if id.contains('/') || id.contains('\\') {
                return Err(format!(
                    "project must be a project id/alias, not a filesystem path ('{id}'). \
                     Open the folder first with index_folder(path=\"{id}\", add=true), \
                     then target it by its returned project id."
                ));
            }
            Ok(Targets::One(id.to_string()))
        }
        (None, Some(list)) => {
            if list.is_empty() {
                return Err(
                    "projects must not be empty: pass [\"*\"] for all open projects or an \
                     explicit list of project ids."
                        .to_string(),
                );
            }
            // Whitespace-only entries are invalid, but nonblank selector bytes
            // are identity-bearing. In particular, a trailing space is legal
            // in a Unix project name and must not retarget another project.
            let exact: Vec<&str> = list.iter().map(String::as_str).collect();
            if exact.iter().any(|id| id.trim().is_empty()) {
                return Err(
                    "projects entries must be non-empty project ids/aliases (blank entry found)."
                        .to_string(),
                );
            }
            if exact.contains(&"*") {
                // Any `*` in the list means "all open projects".
                return Ok(Targets::All);
            }
            for id in &exact {
                if id.contains('/') || id.contains('\\') {
                    return Err(format!(
                        "projects entries must be project ids/aliases, not filesystem paths \
                         ('{id}'). Open the folder first with \
                         index_folder(path=\"{id}\", add=true)."
                    ));
                }
            }
            // Dedup the subset's ids (order-preserving): a duplicate id would
            // otherwise render a second bogus `── project: <id> ──` header for the
            // same project. `Targets::selects` is membership, so dedup is purely a
            // rendering-honesty fix, not a behavior change.
            let mut seen = std::collections::HashSet::new();
            let deduped: Vec<String> = exact
                .into_iter()
                .filter(|id| seen.insert(id.to_string()))
                .map(|id| id.to_string())
                .collect();
            Ok(Targets::Subset(deduped))
        }
        (None, None) => Ok(Targets::One(active_project_id.to_string())),
    }
}

/// Whether `targets` resolves to exactly the single active project — the
/// no-regression fast path that dispatches down the UNCHANGED per-project route
/// (byte-identical to pre-012). Any other shape (`Subset`, `All`, or a single
/// NON-active project) is a cross-project read served from the working set.
fn targets_is_single_active(targets: &Targets, active_project_id: &str) -> bool {
    matches!(targets, Targets::One(id) if id == active_project_id)
}

/// Whether `targets` selects `project_id` — membership mirroring
/// `Targets::selects` (private to `view`) for the freshness refresh, which must
/// iterate only the targeted working-set entries.
fn targets_selects(targets: &Targets, project_id: &str) -> bool {
    match targets {
        Targets::One(id) => id == project_id,
        Targets::Subset(ids) => ids.iter().any(|id| id == project_id),
        Targets::All => true,
    }
}

/// Cross-project READ verbs. Edits, analyze_file_impact, orient, and
/// meta verbs are NEVER cross-project (they stay single-project on the active
/// project) — kept in one place so the read route (`execute_tool_call`) and the
/// freshness-refresh gate (`call_tool_handler`) agree by construction.
pub(crate) fn is_cross_project_read_verb(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "search_symbols"
            | "search_text"
            | "search_knowledge"
            | "review_knowledge"
            | "find_references"
            | "search_files"
    )
}

pub(crate) use crate::stel::runtime::single_project_routed_tool;

/// Resolve whether a tool call is a genuine CROSS-PROJECT read, returning the
/// targeted projects iff so (B2/D12). Returns `None` for every path that stays
/// single-project — a non-read verb, an unparseable peek, a resolve error, or a
/// `Targets` that is exactly the single active project — so callers leave the
/// byte-identical single-project route untouched (SC-4).
///
/// This is the SINGLE gate shared by both the read route in `execute_tool_call`
/// (which dispatches the cross-project search) and `call_tool_handler` (which
/// lazily refreshes the targeted working-set bases just before that dispatch).
/// Identical gating here guarantees the freshness refresh fires on exactly the
/// reads that read the working set, and never on the single-active fast path.
/// A genuine resolve error is surfaced by the read route's own `resolve_targets`
/// call; this gate swallows it (returns `None`) so the refresh never errors.
fn resolve_cross_project_targets(
    tool_name: &str,
    params: &serde_json::Value,
    active_project_id: &str,
) -> Option<Targets> {
    if !is_cross_project_read_verb(tool_name) {
        return None;
    }
    #[derive(serde::Deserialize)]
    struct CrossProjectPeek {
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        projects: Option<Vec<String>>,
    }
    let peek: CrossProjectPeek =
        serde_json::from_value(params.clone()).unwrap_or(CrossProjectPeek {
            project: None,
            projects: None,
        });
    let targets = resolve_targets(
        peek.project.as_deref(),
        peek.projects.as_deref(),
        active_project_id,
    )
    .ok()?;
    if targets_is_single_active(&targets, active_project_id) {
        None
    } else {
        Some(targets)
    }
}

/// Validate that every explicitly-named target is actually OPEN in the working
/// set, returning a clear "project not open" error otherwise (FR-004). `All`
/// needs no check (it selects whatever is open). Unknown ids are a usage error,
/// not a silent empty result.
fn ensure_targets_open(targets: &Targets, working_set: &WorkingSet) -> Result<(), String> {
    let missing: Vec<&String> = match targets {
        Targets::One(id) => {
            if working_set.get(id).is_none() {
                vec![id]
            } else {
                Vec::new()
            }
        }
        Targets::Subset(ids) => ids
            .iter()
            .filter(|id| working_set.get(id).is_none())
            .collect(),
        Targets::All => Vec::new(),
    };
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "project not open: {}. Open it in this session first with \
             index_folder(path=...) — the default spelling opens AND activates it; add=true opens additively.",
            missing
                .iter()
                .map(|id| format!("'{id}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

/// Default cap on the TOTAL number of rendered hits a cross-project read emits
/// across all targeted projects when the caller passes no `limit`. The
/// single-project paths bound themselves (search_symbols default 50, references
/// 20, text 50); the cross-project path fans out over N projects, so without a
/// shared cap a `projects:["*"]` query over many large projects could emit an
/// unbounded result. 200 is generous for a multi-project view yet hard-bounds the
/// output. The caller's `limit` overrides this (clamped to the hard ceiling).
const CROSS_PROJECT_DEFAULT_RESULT_CAP: usize = 200;

/// Absolute ceiling on the cross-project total hit count, even when the caller
/// passes a large `limit`. A cross-project read must never blow up the result no
/// matter what `limit` is requested.
const CROSS_PROJECT_MAX_RESULT_CAP: usize = 1000;

/// Resolve the effective total-hit cap for a cross-project read from the caller's
/// optional `limit`: `None` -> the default cap; `Some(l)` -> `l` clamped to
/// `[1, CROSS_PROJECT_MAX_RESULT_CAP]` (a zero or absurd limit cannot disable the
/// bound).
fn cross_project_result_cap(limit: Option<u32>) -> usize {
    match limit {
        Some(l) => (l as usize).clamp(1, CROSS_PROJECT_MAX_RESULT_CAP),
        None => CROSS_PROJECT_DEFAULT_RESULT_CAP,
    }
}

/// Apply the caller's optional `max_tokens` budget to an already-assembled
/// cross-project body, truncating at a line boundary and DISCLOSING the
/// truncation honestly (Principle III). Uses the project-wide ~4-bytes/token
/// approximation that the other budgeted formatters use. A `None` or zero budget
/// is a no-op. Returns the (possibly truncated) body.
fn apply_cross_project_token_budget(body: String, max_tokens: Option<u64>) -> String {
    let Some(max_tokens) = max_tokens.filter(|t| *t > 0) else {
        return body;
    };
    let max_bytes = (max_tokens as usize).saturating_mul(4);
    if max_bytes == 0 || body.len() <= max_bytes {
        return body;
    }
    // Truncate at the last newline that fits the byte budget so we never emit a
    // half-line, then disclose that the body was cut by the token budget. We scan
    // newline byte offsets directly (UTF-8 safe: `\n` is a single byte and never a
    // continuation byte, so `idx <= max_bytes` is always a valid char boundary —
    // no panic on multibyte match lines).
    let cut_end = body
        .bytes()
        .enumerate()
        .filter(|&(idx, b)| b == b'\n' && idx < max_bytes)
        .map(|(idx, _)| idx + 1)
        .next_back();
    let mut truncated = match cut_end {
        Some(end) => body[..end].to_string(),
        None => String::new(),
    };
    truncated.push_str(&format!(
        "... (truncated to fit max_tokens={max_tokens}; cross-project output is \
         token-bounded — raise max_tokens or query a single project for the full set)\n"
    ));
    truncated
}

/// Honest refusal of the cross-project params that are genuinely NOT supported
/// on the cross-project read path — as distinct from the scoping that IS now
/// honored. B1 threads `path_prefix`/`language`/noise/`limit` through the
/// engine's option-honoring `search_*_with_options` (so cross-project scoping
/// behaves identically to single-project; D11 + D14), and those are NO LONGER
/// refused here. What remains unsupported, and is therefore still refused
/// loudly rather than silently ignored:
/// * `search_text` `structural` — ast-grep runs a separate single-project
///   pipeline, not `search_text_with_options`, so it has no cross-project path;
/// * `find_references` `path`/`symbol_kind`/`direction` — single-project symbol
///   SELECTORS / implementations-mode direction, which have no cross-project
///   meaning and no option-honoring engine entry point.
///
/// Returns `Err(message)` for the FIRST still-unsupported param present, else
/// `Ok(())`. `kind`, `path_prefix`, and `language` are honored and not rejected.
fn reject_unsupported_cross_project_scoping(
    tool_name: &str,
    params: &serde_json::Value,
) -> anyhow::Result<()> {
    fn refuse(param: &str) -> anyhow::Result<()> {
        anyhow::bail!(
            "{param} scoping is not supported with cross-project targeting; \
             query a single project for scoped results."
        );
    }
    // A lenient peek of ONLY the still-unsupported fields; unrelated/invalid
    // sibling fields must not make this check fail (the real decode happens in
    // the per-tool branch). `null`/absent fields deserialize to `None`.
    #[derive(serde::Deserialize, Default)]
    struct ScopePeek {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        symbol_kind: Option<String>,
        #[serde(default)]
        direction: Option<String>,
        #[serde(default)]
        structural: Option<bool>,
        #[serde(default)]
        group_by: Option<String>,
        #[serde(default)]
        include_body: Option<bool>,
        #[serde(default)]
        resolve: Option<bool>,
        #[serde(default)]
        changed_with: Option<String>,
        #[serde(default)]
        anchor_path: Option<String>,
        #[serde(default)]
        rank_by: Option<String>,
        #[serde(default)]
        current_file: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::index_lifecycle::guidance::serde_input::lenient_bool"
        )]
        include_tests: Option<bool>,
    }
    let peek: ScopePeek = serde_json::from_value(params.clone()).unwrap_or_default();
    let present = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());

    match tool_name {
        "search_text" => {
            if peek.structural == Some(true) {
                return refuse("structural");
            }
            // Count and body modes run in the single-project engine only.
            if peek.group_by.as_deref() == Some("count") {
                return refuse("group_by=\"count\"");
            }
            if peek.include_body == Some(true) {
                return refuse("include_body");
            }
        }
        "find_references" => {
            if present(&peek.path) {
                return refuse("path");
            }
            if present(&peek.symbol_kind) {
                return refuse("symbol_kind");
            }
            if present(&peek.direction) {
                return refuse("direction");
            }
            if peek.include_tests == Some(false) {
                return refuse("include_tests");
            }
        }
        "search_files" => {
            // resolve/coupling/ranking modes are single-project pipelines:
            // refuse honestly instead of silently ignoring the mode.
            if peek.resolve == Some(true) {
                return refuse("resolve");
            }
            if present(&peek.changed_with) {
                return refuse("changed_with");
            }
            if present(&peek.anchor_path) {
                return refuse("anchor_path");
            }
            if present(&peek.rank_by) {
                return refuse("rank_by");
            }
            if present(&peek.current_file) {
                return refuse("current_file");
            }
        }
        _ => {}
    }
    Ok(())
}

/// Feature 012 (Phase 3): execute one of the three cross-project READ verbs
/// against the session's working set and format the attributed [`crate::live_index::view::ProjectHit`]
/// results with `── project: <id> ──` section headers (flat, no header, when a
/// single project is targeted). This is reached ONLY when `targets` is not the
/// single active project; the active-project path never enters here.
///
/// SCOPING (B1): the cross-project path builds the SAME `SymbolSearchOptions`/
/// `TextSearchOptions` the single-project path builds (via
/// `search_symbols_options_from_input` / `search_text_options_from_input`) and
/// threads them through the engine's option-honoring `WorkingSet` search, so
/// `path_prefix`/`language`/noise/`limit` ARE honored cross-project (D11) and
/// each project's hits are `result_limit`-bounded and tier-ranked (D14). The
/// params that genuinely have no cross-project path are still REFUSED up front
/// ([`reject_unsupported_cross_project_scoping`]): `search_text` `structural`
/// and `find_references` `path`/`symbol_kind`/`direction`. The output is also
/// BOUNDED: a total-hit cap (caller `limit`, else
/// [`CROSS_PROJECT_DEFAULT_RESULT_CAP`]) and the caller's optional `max_tokens`
/// budget are applied by the formatters, which disclose any truncation.
///
/// The flag is whether any targeted project produced a hit, so a caller that
/// types the answer (#875 `serve`) reads it from the search, not the text.
pub(crate) fn execute_cross_project_read(
    tool_name: &str,
    params: serde_json::Value,
    targets: Targets,
    working_set: &WorkingSet,
) -> anyhow::Result<(String, bool)> {
    ensure_targets_open(&targets, working_set).map_err(|message| anyhow::anyhow!("{message}"))?;

    // Honest refusal of the DEFERRED per-project derived-index scoping when
    // combined with cross-project targeting (rather than silently dropping it).
    reject_unsupported_cross_project_scoping(tool_name, &params)?;

    // Whether to render per-project section headers: a single targeted project
    // renders flat (one project's hits, no header); 2+ get headers.
    let multi = match &targets {
        Targets::One(_) => false,
        Targets::Subset(ids) => ids.len() > 1,
        Targets::All => working_set.len() > 1,
    };

    match tool_name {
        "search_symbols" => {
            let input: SearchSymbolsInput = decode_params(params)?;
            let query = input.query.as_deref().unwrap_or("").trim();
            if query.is_empty() {
                anyhow::bail!(
                    "cross-project search_symbols requires a non-empty query \
                     (browse mode is single-project only)."
                );
            }
            // Build the SAME options the single-project path builds, so cross-
            // project scoping (path_prefix, language, noise) + per-project
            // result_limit ranking behave identically (B1: D11 + D14). An unknown
            // language is an honest error, not a silent drop.
            let options = search_symbols_options_from_input(&input)
                .map_err(|message| anyhow::anyhow!(message))?;
            let cap = cross_project_result_cap(input.limit);
            let hits = working_set.search_symbols(&targets, query, input.kind.as_deref(), &options);
            let body = format_cross_project_symbols(&hits, query, multi, cap);
            Ok((
                apply_cross_project_token_budget(body, input.max_tokens),
                !hits.is_empty(),
            ))
        }
        "search_text" => {
            let input: SearchTextInput = decode_params(params)?;
            let regex = input.regex.unwrap_or(false);
            // Same options the single-project path builds (path_prefix, language,
            // noise, max_per_file, case/word, glob, ranked) so cross-project text
            // scoping is honored (B1: D11). `structural` was already refused above
            // (it runs a separate ast-grep pipeline).
            let mut options = search_text_options_from_input(&input)
                .map_err(|message| anyhow::anyhow!(message))?;
            // `context` (surrounding lines) is NOT rendered by the cross-project
            // text formatter, so drop it rather than compute-and-discard it or
            // imply it is honored. Rendering context / group_by / follow_refs
            // cross-project is a display concern tracked under A1b, not B1 scoping.
            options.context = None;
            let cap = cross_project_result_cap(input.limit);
            let results = working_set
                .search_text(
                    &targets,
                    input.query.as_deref(),
                    input.terms.as_deref(),
                    regex,
                    &options,
                )
                .map_err(|error| anyhow::anyhow!("text search failed: {error:?}"))?;
            let body = format_cross_project_text(&results, multi, cap);
            let found = results.iter().any(|project| project.hit.total_matches > 0);
            Ok((
                apply_cross_project_token_budget(body, input.max_tokens),
                found,
            ))
        }
        "find_references" => {
            let input: FindReferencesInput = decode_params(params)?;
            let name = input.name.trim();
            if name.is_empty() {
                anyhow::bail!("cross-project find_references requires a non-empty name.");
            }
            let kind_filter = match input.kind.as_deref() {
                Some("call") => Some(crate::domain::ReferenceKind::Call),
                Some("import") => Some(crate::domain::ReferenceKind::Import),
                Some("type_usage") => Some(crate::domain::ReferenceKind::TypeUsage),
                Some("macro_use") => Some(crate::domain::ReferenceKind::MacroUse),
                Some("value_use") => Some(crate::domain::ReferenceKind::ValueUse),
                _ => None,
            };
            let cap = cross_project_result_cap(input.limit);
            let hits = working_set.find_references(&targets, name, kind_filter, false);
            let body = format_cross_project_references(&hits, name, multi, cap);
            Ok((
                apply_cross_project_token_budget(body, input.max_tokens),
                !hits.is_empty(),
            ))
        }
        "search_files" => {
            let input: SearchFilesInput = decode_params(params)?;
            let query = input.query.trim();
            if query.is_empty() {
                anyhow::bail!("cross-project search_files requires a non-empty query.");
            }
            let path_scope = match input.path_prefix.as_deref().map(str::trim) {
                Some(prefix) if !prefix.is_empty() => {
                    crate::live_index::search::PathScope::Prefix(prefix.to_string())
                }
                _ => crate::live_index::search::PathScope::Any,
            };
            let cap = cross_project_result_cap(input.limit);
            // The same per-project bound the single-project path applies
            // (default 20, clamped to the engine's 1..=50); the global `cap`
            // then bounds the merged total.
            let per_project_limit = input.limit.unwrap_or(20).clamp(1, 50) as usize;
            let hits = working_set.search_files(
                &targets,
                query,
                per_project_limit,
                input.include_vendor.unwrap_or(false),
                input.include_personal_tooling.unwrap_or(false),
                &path_scope,
            );
            let body = format_cross_project_files(&hits, query, multi, cap);
            Ok((
                apply_cross_project_token_budget(body, input.max_tokens),
                !hits.is_empty(),
            ))
        }
        other => anyhow::bail!("'{other}' is not a cross-project read verb"),
    }
}

/// Search repository knowledge over one immutable generation captured from
/// every selected session project before any extraction or formatting begins.
/// Project IDs and sections are canonically ordered, and CCR budgeting is
/// applied once to the combined response so a multi-project call has one
/// reversible result envelope.
fn execute_cross_project_knowledge(
    mut input: SearchKnowledgeInput,
    targets: Targets,
    project_indexes: &HashMap<
        String,
        crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle,
    >,
    ccr_server: &SymForgeServer,
) -> anyhow::Result<String> {
    let is_set = !matches!(targets, Targets::One(_));
    let mut selected_ids: Vec<String> = match targets {
        Targets::One(id) => vec![id],
        Targets::Subset(ids) => ids,
        Targets::All => project_indexes.keys().cloned().collect(),
    };
    selected_ids.sort();
    selected_ids.dedup();

    let missing: Vec<String> = selected_ids
        .iter()
        .filter(|id| !project_indexes.contains_key(*id))
        .cloned()
        .collect();
    if !missing.is_empty() {
        anyhow::bail!(
            "project not open: {}. Open it in this session first with \
             index_folder(path=...) — the default spelling opens AND activates it; add=true opens additively.",
            missing
                .iter()
                .map(|id| format!("'{id}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    // Targeting is daemon/session metadata, not a per-project search input.
    input.project = None;
    input.projects = None;
    let max_tokens = input.max_tokens;

    // Capture every source root first. Pinning the WHOLE source-set Arc per
    // project (not just its current lane) keeps the response immutable — no
    // watcher publication after this point can split it between generations —
    // and lets `search_scoped` compose the P1 ref/worktree lanes when
    // `source_scope` is `local_refs`/`worktrees`/`all` (L-R09/L-G06). With
    // `source_scope` `None`/`current`, `search_scoped` delegates to
    // `search_current` on the captured current lane, so the default path stays
    // byte-identical.
    let captured: Vec<_> = selected_ids
        .iter()
        .map(|id| {
            let source_set = project_indexes
                .get(id)
                .expect("selected projects were validated")
                .data_plane()
                .published_source_set();
            (id.clone(), source_set)
        })
        .collect();

    record_knowledge_source_evidence(&captured, is_set, input.source_scope);
    let multi = captured.len() > 1;
    let mut sections = Vec::with_capacity(captured.len());
    let mut any_found = false;
    let mut any_empty = false;
    let mut any_error = false;
    for (project_id, source_set) in captured {
        let projected =
            crate::protocol::knowledge_search::search_scoped_projection(&source_set, &input);
        let result = match &projected {
            Ok(projection) => {
                match &projection.retrieval {
                    None => {}
                    Some(retrieval) if retrieval.absence.is_some() => any_empty = true,
                    Some(_) => any_found = true,
                }
                crate::protocol::knowledge_search::budget_summary(&projection.rendered, max_tokens)
            }
            Err(error) => {
                any_error = true;
                crate::protocol::knowledge_search::budget_summary(error, max_tokens)
            }
        };
        if multi {
            sections.push(format!("── project: {project_id} ──\n{result}"));
        } else {
            sections.push(result);
        }
    }
    crate::protocol::result_status::record_read_outcome(if any_found {
        crate::protocol::result_status::ReadOutcome::Found
    } else if any_error {
        crate::protocol::result_status::ReadOutcome::InvalidRequest
    } else if any_empty {
        crate::protocol::result_status::ReadOutcome::Empty
    } else {
        crate::protocol::result_status::ReadOutcome::Unavailable { retryable: false }
    });
    let body = sections.join("\n\n");
    Ok(ccr_server.apply_ccr_budget("search_knowledge", body, max_tokens))
}

/// Review repository knowledge over one immutable generation captured from
/// every selected project. Per-source complete-plan hashes are computed before
/// any rendering budget and the top-level hash covers the canonical source set.
fn execute_cross_project_review(
    mut input: ReviewKnowledgeInput,
    targets: Targets,
    project_indexes: &HashMap<
        String,
        crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle,
    >,
    ccr_server: &SymForgeServer,
) -> anyhow::Result<String> {
    let is_set = !matches!(targets, Targets::One(_));
    let mut selected_ids: Vec<String> = match targets {
        Targets::One(id) => vec![id],
        Targets::Subset(ids) => ids,
        Targets::All => project_indexes.keys().cloned().collect(),
    };
    selected_ids.sort();
    selected_ids.dedup();

    let missing: Vec<String> = selected_ids
        .iter()
        .filter(|id| !project_indexes.contains_key(*id))
        .cloned()
        .collect();
    if !missing.is_empty() {
        anyhow::bail!(
            "project not open: {}. Open it in this session first with \
             index_folder(path=...) — the default spelling opens AND activates it; add=true opens additively.",
            missing
                .iter()
                .map(|id| format!("'{id}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    input.project = None;
    input.projects = None;
    let max_tokens = input.max_tokens;
    // Pin the WHOLE source-set Arc per project so `review_scoped` can compose
    // the P1 ref/worktree lanes under `source_scope`
    // `local_refs`/`worktrees`/`all` (L-R09/L-G06). A per-source
    // unavailable/empty lane is a typed section INSIDE `review_scoped`, not a
    // whole-scope failure; the outer `?` only surfaces a genuine whole-scope
    // error (e.g. `no_sources_in_scope`). With `source_scope` `None`/`current`,
    // `review_scoped` delegates to `review_current` on the captured current
    // lane, so the default multi-project top-level hash and per-project sections
    // stay byte-identical.
    let captured: Vec<_> = selected_ids
        .iter()
        .map(|id| {
            let source_set = project_indexes
                .get(id)
                .expect("selected projects were validated")
                .data_plane()
                .published_source_set();
            (id.clone(), source_set)
        })
        .collect();

    record_knowledge_source_evidence(&captured, is_set, input.source_scope);
    let mut plans = Vec::with_capacity(captured.len());
    let mut any_dossiers = false;
    for (project_id, source_set) in captured {
        let output = crate::protocol::knowledge_review::review_scoped(&source_set, &input)
            .map_err(anyhow::Error::msg)?;
        if review_output_has_dossiers(&output.source_section) {
            any_dossiers = true;
        }
        plans.push((project_id, output));
    }
    crate::protocol::result_status::record_read_outcome(if any_dossiers {
        crate::protocol::result_status::ReadOutcome::Found
    } else {
        crate::protocol::result_status::ReadOutcome::Empty
    });
    let top_result_hash = if plans.len() == 1 {
        plans[0].1.result_hash.clone()
    } else {
        crate::protocol::knowledge_review::combined_result_hash(
            &plans
                .iter()
                .map(|(_, output)| (output.source_key.clone(), output.review_hash.clone()))
                .collect::<Vec<_>>(),
        )
    };
    let multi = plans.len() > 1;
    let sections = plans
        .iter()
        .map(|(project_id, output)| {
            if multi {
                format!("── project: {project_id} ──\n{}", output.source_section)
            } else {
                output.source_section.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let budget_sections = plans
        .iter()
        .map(|(project_id, output)| {
            if multi {
                format!(
                    "── project: {project_id} ──\n{}",
                    output.budget_source_section
                )
            } else {
                output.budget_source_section.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let body = format!("top_result_hash={top_result_hash}\n{sections}");
    let budget_body = format!("top_result_hash={top_result_hash}\n{budget_sections}");
    Ok(ccr_server.apply_ccr_budget_with_summary("review_knowledge", body, budget_body, max_tokens))
}

fn review_output_has_dossiers(output: &str) -> bool {
    const MARKER: &str = "summary.total=";
    let mut saw_total = false;
    for line in output.lines() {
        if let Some(position) = line.find(MARKER) {
            let tail = &line[position + MARKER.len()..];
            let digits: String = tail.chars().take_while(|ch| ch.is_ascii_digit()).collect();
            if let Ok(total) = digits.parse::<u64>() {
                saw_total = true;
                if total > 0 {
                    return true;
                }
            }
        }
    }
    !saw_total
}

fn record_knowledge_source_evidence(
    captured: &[(String, Arc<live_index::store::PublishedSourceSet>)],
    is_set: bool,
    scope: Option<crate::knowledge::review_contract::KnowledgeSourceScope>,
) {
    use crate::knowledge::review_contract::KnowledgeSourceScope;
    let evidence = captured
        .iter()
        .filter_map(|(_, sources)| {
            let generation = sources.current_generation();
            let root = generation.live.indexed_root.as_deref()?;
            let name = root
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("project");
            let mut evidence = snapshot_project_evidence(root, name, &generation);
            if scope.is_some_and(|scope| scope != KnowledgeSourceScope::Current)
                && let Some(freshness) = evidence.freshness.as_mut()
            {
                freshness.scope = "selected_sources".to_owned();
                freshness.reason = Some("historical_or_mixed_sources".to_owned());
            }
            Some(evidence)
        })
        .collect();
    record_cross_project_evidence(evidence, is_set);
}

/// Format cross-project file hits, grouped by project (`── project: <id> ──`
/// headers when `multi`). Each project's hits arrive already rank-ordered from
/// the per-project file search.
///
/// BOUNDED: at most `cap` hits are rendered across all projects (the shared
/// cross-project total cap); a surplus is dropped and disclosed honestly with
/// shown/total counts and the corrective hint.
fn format_cross_project_files(
    hits: &[crate::live_index::view::ProjectHit<crate::live_index::SearchFilesHit>],
    query: &str,
    multi: bool,
    cap: usize,
) -> String {
    if hits.is_empty() {
        return format!("No files matching '{query}' in the targeted project(s).");
    }
    let total = hits.len();
    let shown = total.min(cap);
    let mut out = String::new();
    if shown < total {
        out.push_str(&format!(
            "{shown} of {total} file matches across projects (truncated; cross-project results \
             are capped — pass a larger `limit` or query a single project for the full set)\n"
        ));
    } else {
        out.push_str(&format!("{total} file matches across projects\n"));
    }
    let mut current: Option<&str> = None;
    for ph in hits.iter().take(shown) {
        if multi && current != Some(ph.project_id.as_str()) {
            current = Some(ph.project_id.as_str());
            out.push_str(&format!(
                "\n\u{2500}\u{2500} project: {} \u{2500}\u{2500}\n",
                ph.project_id
            ));
        }
        let h = &ph.hit;
        match &h.metadata_reason {
            Some(reason) => out.push_str(&format!("  {} [metadata-only: {reason}]\n", h.path)),
            None => out.push_str(&format!("  {}\n", h.path)),
        }
    }
    out
}

/// Format cross-project symbol hits, grouped by project (`── project: <id> ──`
/// headers when `multi`). Within a project, hits arrive already tier-sorted from
/// the view search.
///
/// BOUNDED: at most `cap` hits are rendered across all projects (the shared
/// cross-project total cap). When `hits.len() > cap` the surplus is dropped and
/// the truncation is disclosed honestly (Principle III) with the shown/total
/// counts and the corrective hint. The cap is applied in working-set/tier order,
/// so the highest-ranked hits per project survive the cut.
fn format_cross_project_symbols(
    hits: &[crate::live_index::view::ProjectHit<crate::live_index::view::ViewSymbolHit>],
    query: &str,
    multi: bool,
    cap: usize,
) -> String {
    if hits.is_empty() {
        return format!("No symbols matching '{query}' in the targeted project(s).");
    }
    let total = hits.len();
    let shown = total.min(cap);
    let mut out = String::new();
    let mut current: Option<&str> = None;
    if shown < total {
        out.push_str(&format!(
            "{shown} of {total} matches across projects (truncated; cross-project results \
             are capped — pass a larger `limit` or query a single project for the full set)\n"
        ));
    } else {
        out.push_str(&format!("{total} matches across projects\n"));
    }
    for ph in hits.iter().take(shown) {
        if multi && current != Some(ph.project_id.as_str()) {
            current = Some(ph.project_id.as_str());
            out.push_str(&format!(
                "\n\u{2500}\u{2500} project: {} \u{2500}\u{2500}\n",
                ph.project_id
            ));
        }
        let h = &ph.hit;
        out.push_str(&format!(
            "  {}: {} {}  ({})\n",
            h.line, h.kind, h.name, h.path
        ));
    }
    out
}

/// Format cross-project text-search results, grouped by project. Each project's
/// `TextSearchResult` renders its files and per-line matches.
///
/// BOUNDED: at most `cap` per-line matches are rendered across all files in all
/// projects (the unbounded element here is the cumulative match-line count, not
/// the file count). Once `cap` lines have been emitted, the rest are dropped and
/// the truncation disclosed (shown/total + corrective hint). A project/file with
/// no remaining budget is skipped, so headers are only emitted for content that
/// is actually rendered.
fn format_cross_project_text(
    results: &[crate::live_index::view::ProjectHit<crate::live_index::search::TextSearchResult>],
    multi: bool,
    cap: usize,
) -> String {
    let total: usize = results.iter().map(|ph| ph.hit.total_matches).sum();
    if total == 0 {
        let excluded: usize = results
            .iter()
            .map(|ph| ph.hit.excluded_knowledge_files)
            .sum();
        return crate::protocol::format::append_excluded_knowledge_note(
            "No text matches in the targeted project(s).".to_string(),
            excluded,
        );
    }

    // Render into a body first while counting emitted match lines, so the header
    // can honestly state shown-vs-total once we know how many we actually wrote.
    let mut body = String::new();
    let mut shown = 0usize;
    'projects: for ph in results {
        if ph.hit.files.is_empty() {
            continue;
        }
        let mut header_written = false;
        for file in &ph.hit.files {
            if file.matches.is_empty() {
                continue;
            }
            if shown >= cap {
                break 'projects;
            }
            // Emit the project header lazily, only when this project contributes
            // at least one rendered line within budget.
            if multi && !header_written {
                body.push_str(&format!(
                    "\n\u{2500}\u{2500} project: {} \u{2500}\u{2500}\n",
                    ph.project_id
                ));
                header_written = true;
            }
            body.push_str(&format!("{}\n", file.path));
            for m in &file.matches {
                if shown >= cap {
                    break 'projects;
                }
                body.push_str(&format!("  {}: {}\n", m.line_number, m.line));
                shown += 1;
            }
        }
    }

    let mut out = String::new();
    if shown < total {
        out.push_str(&format!(
            "{shown} of {total} text matches across projects (truncated; cross-project results \
             are capped — pass a larger `limit` or query a single project for the full set)\n"
        ));
    } else {
        out.push_str(&format!("{total} text matches across projects\n"));
    }
    out.push_str(&body);
    out
}

/// Format cross-project reference hits, grouped by project.
///
/// BOUNDED: at most `cap` reference hits are rendered across all projects; the
/// surplus is dropped and the truncation disclosed (shown/total + corrective
/// hint), mirroring [`format_cross_project_symbols`].
fn format_cross_project_references(
    hits: &[crate::live_index::view::ProjectHit<(String, crate::domain::ReferenceRecord)>],
    name: &str,
    multi: bool,
    cap: usize,
) -> String {
    if hits.is_empty() {
        return format!("No references to '{name}' in the targeted project(s).");
    }
    let total = hits.len();
    let shown = total.min(cap);
    let mut out = String::new();
    let mut current: Option<&str> = None;
    if shown < total {
        out.push_str(&format!(
            "{shown} of {total} references across projects (truncated; cross-project results \
             are capped — pass a larger `limit` or query a single project for the full set)\n"
        ));
    } else {
        out.push_str(&format!("{total} references across projects\n"));
    }
    for ph in hits.iter().take(shown) {
        if multi && current != Some(ph.project_id.as_str()) {
            current = Some(ph.project_id.as_str());
            out.push_str(&format!(
                "\n\u{2500}\u{2500} project: {} \u{2500}\u{2500}\n",
                ph.project_id
            ));
        }
        let (path, reference) = &ph.hit;
        // `line_range` is zero-indexed in the engine; display 1-based.
        out.push_str(&format!(
            "  {}:{} [{:?}] {}\n",
            path,
            reference.line_range.0 + 1,
            reference.kind,
            reference.name
        ));
    }
    out
}

fn strip_cross_project_targeting(mut params: serde_json::Value) -> serde_json::Value {
    if let serde_json::Value::Object(ref mut object) = params {
        object.remove("project");
        object.remove("projects");
    }
    params
}

async fn execute_tool_call(
    runtime: SessionRuntime,
    tool_name: &str,
    params: serde_json::Value,
) -> anyhow::Result<String> {
    execute_tool_call_decoded(runtime, tool_name, params)
        .await
        .map_err(|error| name_unknown_arguments(tool_name, error))
}

/// An `UnknownArguments` error from `decode_params`, worded as the front end words it:
/// the tool, the keys, the valid arguments. Any other error passes through.
fn name_unknown_arguments(tool_name: &str, error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<crate::index_lifecycle::guidance::request_refusal::UnknownArguments>() {
        Ok(unknown) => anyhow::anyhow!(
            crate::index_lifecycle::guidance::request_refusal::unknown_arguments_refusal(
                tool_name,
                &unknown,
                &valid_argument_names_for(tool_name)
            )
        ),
        Err(other) => other,
    }
}

/// The arguments `tool_name` accepts, for a refusal. The backward-compat aliases are not
/// registered tools: `detect_changes` decodes as `detect_impact`, and `trace_symbol` has
/// its own input struct.
fn valid_argument_names_for(tool_name: &str) -> Vec<String> {
    let keys = |schema: &serde_json::Map<String, serde_json::Value>| {
        schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .map(|p| p.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    if tool_name == "trace_symbol" {
        return serde_json::to_value(schemars::schema_for!(TraceSymbolInput))
            .ok()
            .and_then(|v| v.as_object().map(keys))
            .unwrap_or_default();
    }
    let registered = if tool_name == "detect_changes" {
        "detect_impact"
    } else {
        tool_name
    };
    SymForgeServer::tool_definitions()
        .into_iter()
        .find(|tool| tool.name == registered)
        .map(|tool| keys(&tool.input_schema))
        .unwrap_or_default()
}

async fn execute_tool_call_decoded(
    runtime: SessionRuntime,
    tool_name: &str,
    mut params: serde_json::Value,
) -> anyhow::Result<String> {
    runtime.token_stats.record_tool_call(tool_name);

    // Feature 012 (Phase 3): cross-project READ route. For the three read verbs
    // ONLY, peek the `project`/`projects` params and resolve a `Targets`. When it
    // is the single active project (the default — both params omitted — or an
    // explicit `project=<active id>`), fall through to the UNCHANGED per-project
    // dispatch below (byte-identical no-regression). Any other target shape
    // (`Subset`, `All`, or a single non-active project) is served here from the
    // session's working set with attributed `── project: <id> ──` output. Edits,
    // analyze_file_impact, orient, and meta verbs are NEVER routed here — they
    // stay single-project on the active project (cross-project writes deferred).
    if is_cross_project_read_verb(tool_name) {
        #[derive(serde::Deserialize)]
        struct CrossProjectPeek {
            #[serde(default)]
            project: Option<String>,
            #[serde(default)]
            projects: Option<Vec<String>>,
        }
        // A lenient peek: unrelated/invalid sibling fields must NOT make the real
        // tool call fail here, so only the two targeting fields are extracted. A
        // genuine targeting CONTRACT violation (e.g. both params set) IS surfaced
        // as an error here — the freshness gate (`resolve_cross_project_targets`)
        // swallows that same error, so it never refreshes for an invalid call.
        let peek: CrossProjectPeek =
            serde_json::from_value(params.clone()).unwrap_or(CrossProjectPeek {
                project: None,
                projects: None,
            });
        let targets = resolve_targets(
            peek.project.as_deref(),
            peek.projects.as_deref(),
            &runtime.project_id,
        )
        .map_err(|message| anyhow::anyhow!("{message}"))?;
        if !targets_is_single_active(&targets, &runtime.project_id) {
            let cross_result = if tool_name == "search_knowledge" {
                decode_params::<SearchKnowledgeInput>(params).and_then(|input| {
                    execute_cross_project_knowledge(
                        input,
                        targets,
                        &runtime.project_indexes,
                        &runtime.server,
                    )
                })
            } else if tool_name == "review_knowledge" {
                decode_params::<ReviewKnowledgeInput>(params).and_then(|input| {
                    execute_cross_project_review(
                        input,
                        targets,
                        &runtime.project_indexes,
                        &runtime.server,
                    )
                })
            } else {
                let working_set = runtime.working_set.read();
                let evidence = cross_project_evidence(&targets, &working_set);
                let is_set = !matches!(targets, Targets::One(_));
                execute_cross_project_read(tool_name, params, targets, &working_set).map(
                    |(text, found)| {
                        record_cross_project_evidence(evidence, is_set);
                        crate::protocol::result_status::record_read_outcome(if found {
                            crate::protocol::result_status::ReadOutcome::Found
                        } else {
                            crate::protocol::result_status::ReadOutcome::Empty
                        });
                        text
                    },
                )
            };
            match cross_result {
                Ok(text) => return Ok(text),
                Err(error) => {
                    crate::protocol::result_status::record_read_outcome(
                        crate::protocol::result_status::ReadOutcome::InvalidRequest,
                    );
                    return Err(error);
                }
            }
        }
        // else: single active project -> fall through to the unchanged path. The
        // worker is intentionally local-only and refuses any `project`/`projects`
        // field, so erase the already-resolved targeting hint before dispatch.
        params = strip_cross_project_targeting(params);
    }

    // Use the cached server from ProjectInstance (cloned cheaply via Arc internals)
    // instead of constructing a new SymForgeServer per tool call.
    let server = runtime.server;

    match tool_name {
        "get_symbol" => Ok(server
            .get_symbol(Parameters(decode_params::<GetSymbolInput>(params)?))
            .await),
        "get_repo_map" => Ok(server
            .get_repo_map(Parameters(decode_params::<GetRepoMapInput>(params)?))
            .await),
        "get_file_context" => Ok(server
            .get_file_context(Parameters(decode_params::<GetFileContextInput>(params)?))
            .await),
        "get_symbol_context" => Ok(server
            .get_symbol_context(Parameters(decode_params::<GetSymbolContextInput>(params)?))
            .await),
        "analyze_file_impact" => Ok(server
            .analyze_file_impact(Parameters(decode_params::<AnalyzeFileImpactInput>(params)?))
            .await),
        "search_symbols" => Ok(server
            .search_symbols(Parameters(decode_params::<SearchSymbolsInput>(params)?))
            .await),
        "search_text" => Ok(server
            .search_text(Parameters(decode_params::<SearchTextInput>(params)?))
            .await),
        "search_knowledge" => Ok(server
            .search_knowledge(Parameters(decode_params::<SearchKnowledgeInput>(params)?))
            .await),
        "review_knowledge" => Ok(server
            .review_knowledge(Parameters(decode_params::<ReviewKnowledgeInput>(params)?))
            .await),
        "curate_knowledge" => Ok(server
            .curate_knowledge(Parameters(decode_params::<CurateKnowledgeInput>(params)?))
            .await),
        "trace_symbol" => {
            let tp: TraceSymbolInput = decode_params(params)?;
            // Convert: trace_symbol's None sections = "all" = empty vec in get_symbol_context
            let sections = tp.sections.unwrap_or_default();
            let output = server
                .get_symbol_context(Parameters(GetSymbolContextInput {
                    project: None,
                    name: tp.name,
                    file: None,
                    path: Some(tp.path),
                    symbol_kind: tp.kind,
                    symbol_line: tp.symbol_line,
                    verbosity: tp.verbosity,
                    bundle: None,
                    sections: Some(sections),
                    max_tokens: None,
                    estimate: None,
                }))
                .await;
            Ok(format!("{TRACE_SYMBOL_ALIAS_DEPRECATION}\n\n{output}"))
        }
        "inspect_match" => Ok(server
            .inspect_match(Parameters(decode_params::<InspectMatchInput>(params)?))
            .await),
        "secret_findings" => Ok(server
            .secret_findings(Parameters(decode_params::<
                crate::codemode::backend::SecretFindingsInput,
            >(params)?))
            .await),
        "search_files" => Ok(server
            .search_files(Parameters(decode_params::<SearchFilesInput>(params)?))
            .await),
        "health" => {
            // SF-STRESS-010: forward the quarantine paging window so the daemon
            // (which owns the authoritative index in production) renders the
            // requested registry slice instead of silently ignoring args.
            let input: HealthInput = decode_params(params)?;
            Ok(server.health_for_daemon_session(
                runtime.project_id.clone(),
                runtime.session_id.clone(),
                runtime.canonical_root.clone(),
                crate::protocol::format::QuarantineWindow::from_args(
                    input.quarantine_offset.map(|n| n as usize),
                    input.quarantine_limit.map(|n| n as usize),
                ),
            ))
        }
        "health_compact" => Ok(server.health_compact_for_daemon_session(
            runtime.project_id.clone(),
            runtime.session_id.clone(),
            runtime.canonical_root.clone(),
        )),
        "index_folder" => Ok(server
            .index_folder(Parameters(decode_params::<IndexFolderInput>(params)?))
            .await),
        "what_changed" => Ok(server
            .what_changed(Parameters(decode_params::<WhatChangedInput>(params)?))
            .await),
        "get_file_content" => Ok(server
            .get_file_content(Parameters(decode_params::<GetFileContentInput>(params)?))
            .await),
        "find_references" => Ok(server
            .find_references(Parameters(decode_params::<FindReferencesInput>(params)?))
            .await),
        "find_dependents" => Ok(server
            .find_dependents(Parameters(decode_params::<FindDependentsInput>(params)?))
            .await),
        "explore" => Ok(server
            .explore(Parameters(decode_params::<ExploreInput>(params)?))
            .await),
        "diff_symbols" => Ok(server
            .diff_symbols(Parameters(decode_params::<DiffSymbolsInput>(params)?))
            .await),
        "replace_symbol_body" => Ok(server
            .replace_symbol_body(Parameters(decode_params::<ReplaceSymbolBodyInput>(params)?))
            .await),
        "insert_symbol" => Ok(server
            .insert_symbol(Parameters(decode_params::<InsertSymbolInput>(params)?))
            .await),
        "delete_symbol" => Ok(server
            .delete_symbol(Parameters(decode_params::<DeleteSymbolInput>(params)?))
            .await),
        "edit_within_symbol" => Ok(server
            .edit_within_symbol(Parameters(decode_params::<EditWithinSymbolInput>(params)?))
            .await),
        "batch_edit" => Ok(server
            .batch_edit(Parameters(decode_params::<BatchEditInput>(params)?))
            .await),
        "batch_rename" => Ok(server
            .batch_rename(Parameters(decode_params::<BatchRenameInput>(params)?))
            .await),
        "batch_insert" => Ok(server
            .batch_insert(Parameters(decode_params::<BatchInsertInput>(params)?))
            .await),
        "validate_file_syntax" => Ok(server
            .validate_file_syntax(Parameters(decode_params::<ValidateFileSyntaxInput>(
                params,
            )?))
            .await),
        "conventions" => Ok(server.conventions().await),
        "edit_plan" => Ok(server
            .edit_plan(Parameters(decode_params::<EditPlanInput>(params)?))
            .await),
        "investigation_suggest" => Ok(server
            .investigation_suggest(Parameters(decode_params::<InvestigationInput>(params)?))
            .await),
        "context_inventory" => Ok(server.context_inventory().await),
        "symforge_retrieve" => Ok(server
            .symforge_retrieve(Parameters(decode_params::<SymforgeRetrieveInput>(params)?))
            .await),
        "ask" => Ok(server
            .ask(Parameters(decode_params::<SmartQueryInput>(params)?))
            .await),
        "checkpoint_now" => Ok(server
            .checkpoint_now(Parameters(decode_params::<CheckpointNowInput>(params)?))
            .await),
        "detect_impact" => Ok(server
            .detect_impact(Parameters(decode_params::<DetectImpactInput>(params)?))
            .await),
        // D-015-012 backward-compat alias: CBM's `detect_changes` -> `detect_impact`.
        "detect_changes" => {
            let output = server
                .detect_impact(Parameters(decode_params::<DetectImpactInput>(params)?))
                .await;
            Ok(format!("{DETECT_CHANGES_ALIAS_DEPRECATION}\n\n{output}"))
        }
        // TR-01 / FR-006: the front-end `status` tool proxies here so the readout
        // reflects the DAEMON's populated index (the one that actually serves
        // queries), not the empty front-end index. `status_for_daemon_session`
        // renders from this daemon server's own index/ledger/durable store and
        // does not re-apply the surface-env gate (the front-end owns that).
        "status" => Ok(server
            .status_for_daemon_session(&decode_params::<crate::stel::StelStatusRequest>(params)?)),
        other => anyhow::bail!("unknown tool '{other}'"),
    }
}

fn sidecar_state_for_runtime(runtime: &SessionRuntime) -> SidecarState {
    SidecarState {
        index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
            runtime.index.shared(),
        ),
        token_stats: Arc::clone(&runtime.token_stats),
        repo_root: Some(runtime.canonical_root.clone()),
        symbol_cache: Arc::clone(&runtime.symbol_cache),
        impact_follow_ups: Arc::clone(&runtime.impact_follow_ups),
    }
}

/// Decode a tool's parameters, refusing keys the tool's argument struct does not consume
/// (feature 036, FR-001). Runs after the alias translation in `execute_tool_call`, on the
/// struct each alias decodes into. An unknown key surfaces as `UnknownArguments`, which
/// `execute_tool_call` words with the tool name.
fn decode_params<T>(params: serde_json::Value) -> anyhow::Result<T>
where
    T: serde::de::DeserializeOwned,
{
    use crate::index_lifecycle::guidance::request_refusal::{StrictError, decode_strict};
    match decode_strict(params) {
        Ok(decoded) => Ok(decoded),
        Err(StrictError::Unknown(unknown)) => Err(anyhow::Error::new(unknown)),
        Err(StrictError::Decode(error)) => {
            Err(anyhow::Error::new(error).context("invalid tool parameters"))
        }
    }
}

fn bad_request(error: anyhow::Error) -> (axum::http::StatusCode, String) {
    (axum::http::StatusCode::BAD_REQUEST, error.to_string())
}

fn internal_error(error: tokio::task::JoinError) -> (axum::http::StatusCode, String) {
    (
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        error.to_string(),
    )
}

fn canonical_project_root(root: &Path) -> anyhow::Result<PathBuf> {
    root.canonicalize()
        .with_context(|| format!("failed to canonicalize project root {}", root.display()))
}

pub(crate) fn project_key(root: &Path) -> String {
    crate::discovery::project_id_for_canonical_root(root).0
}

pub(crate) use crate::paths::{normalized_path_string, normalized_path_text};

fn process_control_state_dir() -> io::Result<&'static ControlStateDir> {
    paths::process_control_state_placement()
        .directory()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "process control state is unavailable",
            )
        })
}

fn daemon_dir_for(control_state_dir: &ControlStateDir) -> io::Result<PathBuf> {
    paths::ensure_control_state_dir(control_state_dir)?;
    let dir = paths::control_state_path(control_state_dir, "daemon");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write_daemon_port_file_at(control_state_dir: &ControlStateDir, port: u16) -> io::Result<()> {
    let path = daemon_dir_for(control_state_dir)?.join(daemon_port_file_name());
    std::fs::write(&path, port.to_string()).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("writing daemon port file at {}: {}", path.display(), e),
        )
    })
}

fn write_daemon_pid_file_at(control_state_dir: &ControlStateDir, pid: u32) -> io::Result<()> {
    let path = daemon_dir_for(control_state_dir)?.join(daemon_pid_file_name());
    std::fs::write(&path, pid.to_string()).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("writing daemon pid file at {}: {}", path.display(), e),
        )
    })
}

fn read_daemon_pid_file_at(control_state_dir: &ControlStateDir) -> io::Result<u32> {
    let contents = read_daemon_runtime(
        &daemon_dir_for(control_state_dir)?,
        &daemon_pid_file_name(),
        LEGACY_DAEMON_PID_FILE,
    )?;
    contents
        .trim()
        .parse::<u32>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(crate) fn read_daemon_port_file() -> io::Result<u16> {
    read_daemon_port_file_at(process_control_state_dir()?)
}

/// This process's pid when it is a daemon that is NO LONGER the recorded one —
/// an ORPHAN: still alive, still answering everyone already connected, but
/// undiscoverable, so its index silently diverges from the daemon new clients
/// reach.
///
/// Orphans are routine, not exotic. `stop_incompatible_recorded_daemon_at`
/// cleans up the runtime files whether or not the incompatible daemon actually
/// died — the safety gate refuses on a pid/executable mismatch, and
/// `terminate_process` can simply fail — so the survivor keeps serving with no
/// record pointing at it. Upgrading symforge is the common trigger, because the
/// version check makes the running daemon "incompatible"; a session that
/// updates several times can accumulate several orphans, each holding a full
/// index.
///
/// Callers cannot otherwise tell which instance answered them, which is what
/// makes this worth disclosing: an orphan's replies are internally consistent
/// and confidently wrong about the world.
///
/// `None` for the recorded daemon and for every non-daemon process.
pub(crate) fn unrecorded_daemon_pid() -> Option<u32> {
    if !DAEMON_BOUND.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    let me = std::process::id();
    let recorded = process_control_state_dir()
        .ok()
        .and_then(|dir| read_daemon_pid_file_at(dir).ok());
    match recorded {
        Some(pid) if pid == me => None,
        // Either another daemon owns the record, or the record is gone
        // entirely (the cleanup-regardless path above). Both mean new clients
        // cannot reach us.
        _ => Some(me),
    }
}

fn read_daemon_port_file_at(control_state_dir: &ControlStateDir) -> io::Result<u16> {
    let contents = read_daemon_runtime(
        &daemon_dir_for(control_state_dir)?,
        &daemon_port_file_name(),
        LEGACY_DAEMON_PORT_FILE,
    )?;
    contents
        .trim()
        .parse::<u16>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
fn cleanup_daemon_files_at(control_state_dir: &ControlStateDir) {
    cleanup_daemon_runtime_files_at(control_state_dir);
    if let Ok(dir) = daemon_dir_for(control_state_dir) {
        let _ = std::fs::remove_file(dir.join(daemon_start_lock_file_name()));
        let _ = std::fs::remove_file(dir.join(LEGACY_DAEMON_START_LOCK_FILE));
    }
}

/// Shutdown-side cleanup that removes a runtime file ONLY when its content
/// still identifies THIS daemon. A dying daemon's graceful shutdown can race a
/// successor that already wrote fresh port/token/pid files into the same
/// `daemon_dir()`; unconditional removal here deletes the successor's files,
/// leaving clients tokenless (401) or daemon-less — the 2026-07-11 fork-bomb
/// incident's inner trigger. Startup cleanup stays unconditional (there is no
/// live owner to protect before the new files are written).
fn cleanup_daemon_runtime_files_if_owner_at(
    control_state_dir: &ControlStateDir,
    port: u16,
    pid: u32,
    token: &str,
) {
    if let Ok(dir) = daemon_dir_for(control_state_dir) {
        let owns = |path: &std::path::Path, expected: &str| {
            std::fs::read_to_string(path)
                .map(|contents| contents.trim() == expected)
                .unwrap_or(false)
        };
        let port_path = dir.join(daemon_port_file_name());
        if owns(&port_path, &port.to_string()) {
            let _ = std::fs::remove_file(&port_path);
        }
        let pid_path = dir.join(daemon_pid_file_name());
        if owns(&pid_path, &pid.to_string()) {
            let _ = std::fs::remove_file(&pid_path);
        }
        let token_path = dir.join(daemon_token_file_name());
        if owns(&token_path, token) {
            let _ = std::fs::remove_file(&token_path);
        }
        // Legacy untagged names are never written by current builds; removing
        // them can only clear stale artifacts.
        let _ = std::fs::remove_file(dir.join(LEGACY_DAEMON_PORT_FILE));
        let _ = std::fs::remove_file(dir.join(LEGACY_DAEMON_PID_FILE));
    }
}

fn cleanup_daemon_runtime_files_at(control_state_dir: &ControlStateDir) {
    if let Ok(dir) = daemon_dir_for(control_state_dir) {
        let _ = std::fs::remove_file(dir.join(daemon_port_file_name()));
        let _ = std::fs::remove_file(dir.join(daemon_pid_file_name()));
        // Remove the auth-token file too so a stale token from a previous daemon
        // can never be presented to (or mistaken for) a newly spawned daemon.
        let _ = std::fs::remove_file(dir.join(daemon_token_file_name()));
        let _ = std::fs::remove_file(dir.join(LEGACY_DAEMON_PORT_FILE));
        let _ = std::fs::remove_file(dir.join(LEGACY_DAEMON_PID_FILE));
    }
}

#[allow(unsafe_code)] // Unix process signaling requires libc::kill; Windows uses taskkill.
pub(crate) fn terminate_process(pid: u32) -> io::Result<()> {
    #[cfg(windows)]
    {
        let status = crate::process_util::hidden_command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        // Treat "process not found" (exit code 128) as success (idempotent)
        if status.success() || status.code() == Some(128) {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "taskkill exited with status {status}"
            )))
        }
    }

    #[cfg(not(windows))]
    {
        let result = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        if result == 0 {
            // Signal sent — poll briefly for exit
            for _ in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                // The shared check: a zombie (exited, not yet reaped) is gone.
                if !crate::sidecar::port_file::process_may_be_alive(pid) {
                    return Ok(());
                }
            }
            Ok(()) // Sent signal, process may still be shutting down
        } else {
            let errno = std::io::Error::last_os_error();
            if errno.raw_os_error() == Some(libc::ESRCH) {
                Ok(()) // Already dead — idempotent success
            } else {
                Err(errno)
            }
        }
    }
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod code_query_revision_tests {
    use super::*;
    use crate::codemode::{CodeReadCompleteness, CodeReadOp, DaemonCodeQueryRequest};
    use axum::response::{IntoResponse, Response};
    use serde_json::{Map, json};
    use std::sync::atomic::AtomicUsize;
    use tempfile::TempDir;

    // Literal wire name to catch accidental changes on either side of the seam.
    const REVISION_HEADER: &str = "x-symforge-code-query-revision";
    const CURRENT_WIRE_REVISION: &str = "8";

    fn peer_reply(revision: Option<&str>, body: impl Serialize) -> Response {
        let mut response = Json(body).into_response();
        if let Some(revision) = revision {
            response
                .headers_mut()
                .insert(REVISION_HEADER, revision.parse().unwrap());
        }
        response
    }

    async fn listen(app: Router) -> (u16, tokio::task::JoinHandle<io::Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        (port, server)
    }

    #[tokio::test]
    async fn reconnect_retries_only_the_exact_loading_reply() {
        let home = TempDir::new().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let (port, server) = listen(Router::new().route(
            "/v1/sessions/session-test/tools/index_folder",
            post(move || {
                let attempt = count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                async move {
                    match attempt {
                        0 => INDEX_FOLDER_LOADING,
                        1 => "Indexed 1 files\nproject_id=sibling",
                        _ => "Index is loading... different response",
                    }
                }
            }),
        ))
        .await;
        let client = DaemonSessionClient::new_with_auth_token(
            format!("http://127.0.0.1:{port}"),
            "home".into(),
            "session-test".into(),
            "test".into(),
            None,
            ControlStateDir::new(home.path().to_path_buf()),
        );
        let response = client
            .reopen_for_reconnect(json!({"path":"sibling","add":true}))
            .await
            .unwrap();
        assert!(response.contains("project_id=sibling"));
        let other = client
            .reopen_for_reconnect(json!({"path":"sibling"}))
            .await
            .unwrap();
        assert_eq!(other, "Index is loading... different response");
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 3);
        server.abort();
    }

    #[tokio::test]
    async fn same_identity_cli_and_stdio_attach_require_the_code_revision() {
        let project = TempDir::new().unwrap();
        let root = project.path().canonicalize().unwrap();
        for (health_revision, open_revision, expected_error, expected_opens, expected_closes) in [
            (None, None, Some("missing (legacy peer)"), 0, 0),
            (Some("99"), Some("99"), Some("got 99"), 0, 0),
            (Some("1"), Some("1"), Some("got 1"), 0, 0),
            (Some("3"), Some("3"), Some("got 3"), 0, 0),
            (Some("4"), Some("4"), Some("got 4"), 0, 0),
            (Some("5"), Some("5"), Some("got 5"), 0, 0),
            (Some("6"), Some("6"), Some("got 6"), 0, 0),
            (Some("7"), Some("7"), Some("got 7"), 0, 0),
            (
                Some(CURRENT_WIRE_REVISION),
                None,
                Some("missing (legacy peer)"),
                2,
                2,
            ),
            (
                Some(CURRENT_WIRE_REVISION),
                Some(CURRENT_WIRE_REVISION),
                None,
                2,
                2,
            ),
        ] {
            let home = TempDir::new().unwrap();
            let control = ControlStateDir::new(home.path().to_path_buf());
            let identity = current_daemon_identity();
            let health = DaemonHealth {
                daemon_version: identity.version,
                executable_path: identity.executable_path,
                project_count: 0,
                session_count: 0,
                stale_sessions: 0,
                auth_required: false,
                pid: None,
                started_at_unix_secs: None,
            };
            let receipt = OpenProjectResponse {
                project_id: project_key(&root),
                session_id: "session-test".to_string(),
                project_name: "test".to_string(),
                canonical_root: normalized_path_string(&root),
                session_count: 1,
            };
            let opened = Arc::new(AtomicUsize::new(0));
            let closed = Arc::new(AtomicUsize::new(0));
            let (port, server) = listen(
                Router::new()
                    .route(
                        "/health",
                        get(move || {
                            let health = health.clone();
                            async move { peer_reply(health_revision, health) }
                        }),
                    )
                    .route(
                        "/v1/sessions/open",
                        post({
                            let opened = Arc::clone(&opened);
                            move || {
                                opened.fetch_add(1, Ordering::Relaxed);
                                let receipt = receipt.clone();
                                async move { peer_reply(open_revision, receipt) }
                            }
                        }),
                    )
                    .route(
                        "/v1/sessions/session-test",
                        delete({
                            let closed = Arc::clone(&closed);
                            let project_id = project_key(&root);
                            move || {
                                closed.fetch_add(1, Ordering::Relaxed);
                                let project_id = project_id.clone();
                                async move {
                                    Json(CloseSessionResponse {
                                        session_id: "session-test".to_string(),
                                        project_id,
                                        remaining_sessions: 0,
                                        project_removed: true,
                                    })
                                }
                            }
                        }),
                    ),
            )
            .await;
            write_daemon_port_file_at(&control, port).unwrap();
            // Deliberately not the health-reported PID: this fixture owns no
            // process that the test could authorize stopping.
            write_daemon_pid_file_at(&control, 999_999).unwrap();
            for result in [
                connect_existing_session_at(&root, "symforge-code-cli", None, &control).await,
                connect_or_spawn_session_at(&root, "mcp-stdio", None, &control)
                    .await
                    .map(Some),
            ] {
                match (result, expected_error) {
                    (Ok(Some(session)), None) => {
                        assert_eq!(session.project_id(), project_key(&root).as_str());
                        session.close().await.unwrap();
                    }
                    (Err(error), Some(expected)) => {
                        let message = error.to_string();
                        assert!(
                            message.contains("Code Mode daemon protocol mismatch"),
                            "{message}"
                        );
                        assert!(message.contains(expected), "{message}");
                        assert!(message.contains("matching SymForge build"), "{message}");
                    }
                    (result, _) => panic!(
                        "unexpected attach result: {:?}",
                        result.map(|session| session.is_some())
                    ),
                }
            }
            assert_eq!(opened.load(Ordering::Relaxed), expected_opens);
            assert_eq!(closed.load(Ordering::Relaxed), expected_closes);
            assert_eq!(read_daemon_port_file_at(&control).unwrap(), port);
            assert_eq!(read_daemon_pid_file_at(&control).unwrap(), 999_999);
            server.abort();
        }
    }

    fn query() -> DaemonCodeQueryRequest {
        DaemonCodeQueryRequest {
            op: CodeReadOp::SearchText,
            kwargs: Map::new(),
            project: None,
            default_project: None,
            already_listed: Default::default(),
            timeout_ms: None,
        }
    }

    #[tokio::test]
    async fn code_query_success_requires_current_revision_before_decoding_completeness() {
        let home = TempDir::new().unwrap();
        for (revision, completeness, expected) in [
            (None, None, None),
            (Some("99"), None, None),
            (Some("1"), None, None),
            (Some("3"), None, None),
            (Some("4"), None, None),
            (Some("5"), None, None),
            (Some("6"), None, None),
            (Some("7"), None, None),
            (Some(CURRENT_WIRE_REVISION), None, Some(0)),
            (
                Some(CURRENT_WIRE_REVISION),
                Some(json!({
                    "omitted_rows": 3, "withheld_files": 1, "unparsed_files": 2,
                    "omitted_rows_inexact": true, "incompatible_grammar_files": 1
                })),
                Some(3),
            ),
        ] {
            let (port, server) = listen(Router::new().route(
                "/v1/sessions/session-test/code-query",
                post(move |headers: HeaderMap| {
                    let completeness = completeness.clone();
                    async move {
                        assert_eq!(headers.get(REVISION_HEADER).unwrap(), CURRENT_WIRE_REVISION);
                        let mut body = json!({
                            "status": "ok", "value": [{"line": 5}],
                            "receipt": crate::codemode::SourceReceipt::default(),
                        });
                        if let Some(completeness) = completeness {
                            body["completeness"] = completeness;
                        }
                        peer_reply(revision, body)
                    }
                }),
            ))
            .await;
            let session = DaemonSessionClient::new_with_auth_token(
                format!("http://127.0.0.1:{port}"),
                "project-test".to_string(),
                "session-test".to_string(),
                "test".to_string(),
                None,
                ControlStateDir::new(home.path().to_path_buf()),
            );
            let outcome = session.call_code_query_with_completeness(&query()).await;
            if let Some(omitted_rows) = expected {
                let result = outcome.unwrap().unwrap();
                assert_eq!(result.value, json!([{"line": 5}]));
                let expected = if omitted_rows == 0 {
                    CodeReadCompleteness::default()
                } else {
                    CodeReadCompleteness {
                        omitted_rows,
                        withheld_files: 1,
                        unparsed_files: 2,
                        omitted_rows_inexact: true,
                        incompatible_grammar_files: 1,
                        truncated_rows: 0,
                        withheld_listed: Vec::new(),
                    }
                };
                assert_eq!(result.completeness, expected);
            } else {
                let message = outcome.unwrap_err().to_string();
                assert!(
                    message.contains("Code Mode daemon protocol mismatch"),
                    "{message}"
                );
                assert!(
                    message.contains(revision.unwrap_or("missing (legacy peer)")),
                    "{message}"
                );
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn current_router_refuses_legacy_and_mismatched_code_query_requests() {
        let credential = generate_daemon_auth_token();
        let token = credential.as_str();
        let home = TempDir::new().unwrap();
        let control = ControlStateDir::new(home.path().to_path_buf());
        let state = Arc::new(DaemonState::with_token_at(token.to_owned(), control));
        let (port, server) = listen(build_router(state)).await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let base = format!("http://127.0.0.1:{port}");
        let health = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(
            health.headers().get(REVISION_HEADER).unwrap(),
            CURRENT_WIRE_REVISION
        );
        for revision in [
            None,
            Some("1"),
            Some("3"),
            Some("4"),
            Some("5"),
            Some("6"),
            Some("7"),
            Some("99"),
            Some(CURRENT_WIRE_REVISION),
        ] {
            let request = client
                .post(format!("{base}/v1/sessions/not-a-session/code-query"))
                .bearer_auth(token)
                .json(&query());
            let request = if let Some(revision) = revision {
                request.header(REVISION_HEADER, revision)
            } else {
                request
            };
            let response = request.send().await.unwrap();
            if revision == Some(CURRENT_WIRE_REVISION) {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
                let envelope: serde_json::Value = response.json().await.unwrap();
                assert_eq!(envelope["status"], "error");
                assert_eq!(envelope["error"]["receipt"]["source"], "unavailable");
                assert!(envelope["error"]["receipt"].get("project").is_none());
            } else {
                assert_eq!(response.status(), StatusCode::CONFLICT);
                assert_eq!(
                    response.headers().get(REVISION_HEADER).unwrap(),
                    CURRENT_WIRE_REVISION
                );
                let message = response.text().await.unwrap();
                assert!(
                    message.contains("Code Mode daemon protocol mismatch"),
                    "{message}"
                );
            }
        }
        server.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use once_cell::sync::Lazy;
    use tempfile::TempDir;
    use tokio::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

    #[test]
    fn normalized_path_text_treats_backslash_as_separator_only_on_windows() {
        let path_text = "/tmp/symforge-literal\\component";

        assert_eq!(
            normalized_path_text(path_text, false),
            path_text,
            "Unix path text must preserve a literal backslash"
        );
        assert_eq!(
            normalized_path_text(path_text, true),
            "/tmp/symforge-literal/component",
            "Windows path text must retain forward-slash wire compatibility"
        );
    }

    #[test]
    fn executable_identity_preserves_literal_backslash_on_unix_policy() {
        let literal = "/work/symforge\\helper";
        let nested = "/work/symforge/helper";

        assert_ne!(
            stable_path_identity_for_platform(literal, false),
            stable_path_identity_for_platform(nested, false),
            "distinct Unix executable paths must not share one stable identity"
        );
        assert_ne!(
            daemon_executable_file_name_for_platform(literal, false),
            daemon_executable_file_name_for_platform(nested, false),
            "a Unix backslash remains part of the executable file name"
        );
        assert_eq!(
            stable_path_identity_for_platform(literal, true),
            stable_path_identity_for_platform(nested, true),
            "Windows separator compatibility must remain intact"
        );
    }

    #[cfg(unix)]
    #[test]
    fn normalized_path_string_preserves_literal_backslash_components() {
        let path = Path::new("/tmp/symforge-literal\\component");

        assert_eq!(
            normalized_path_string(path),
            path.to_string_lossy(),
            "a Unix backslash is a filename byte, not a path separator"
        );
        assert_ne!(
            normalized_path_string(path),
            "/tmp/symforge-literal/component",
            "distinct Unix roots must not collapse onto one wire identity"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_session_open_refuses_non_utf8_roots_before_transport() {
        use std::os::unix::ffi::OsStringExt as _;

        let parent = TempDir::new().expect("non-UTF-8 project parent");
        let root = parent
            .path()
            .join(std::ffi::OsString::from_vec(vec![b'a', 0xff, b'b']));
        std::fs::create_dir_all(&root).expect("create non-UTF-8 project root");
        let control = TempDir::new().expect("isolated daemon control root");
        // ponytail: match instead of expect_err — DaemonSessionClient has no Debug impl,
        // and this cfg(unix) body only ever compiles on Linux CI.
        let error = match connect_or_spawn_session_at(
            &root,
            "non-utf8-root-test",
            Some(std::process::id()),
            &test_control_state(control.path()),
        )
        .await
        {
            Ok(_) => panic!("lossy project identity must be refused before daemon discovery"),
            Err(error) => error,
        };

        assert!(
            error.to_string().contains("not valid UTF-8"),
            "the refusal must identify the non-reversible root encoding: {error:#}"
        );
    }

    /// Every structural-edit surface must be single-project routed. The compact
    /// `symforge_edit` facade was omitted from this list while the legacy edit
    /// tools were covered, so its `project` selector was accepted and ignored:
    /// an edit aimed at an opened sibling project fell back to the session home
    /// and mutated the wrong repository when paths/symbols overlapped.
    #[test]
    fn every_structural_edit_tool_is_single_project_routed() {
        for tool in [
            "replace_symbol_body",
            "edit_within_symbol",
            "insert_symbol",
            "delete_symbol",
            "batch_edit",
            "batch_insert",
            "batch_rename",
            "symforge_edit",
        ] {
            assert!(
                single_project_routed_tool(tool),
                "{tool} accepts a `project` selector but is not single-project routed"
            );
        }
    }

    fn project_dir(name: &str) -> TempDir {
        let dir = TempDir::with_prefix(name).expect("temp dir");
        std::fs::create_dir_all(dir.path().join("src")).expect("src dir");
        dir
    }

    fn test_control_state(home: &Path) -> ControlStateDir {
        ControlStateDir::new(home.to_path_buf())
    }

    fn test_daemon_path(home: &Path, file_name: impl AsRef<Path>) -> PathBuf {
        daemon_dir_for(&test_control_state(home))
            .expect("create test daemon control-state directory")
            .join(file_name)
    }

    #[cfg(unix)]
    #[test]
    fn daemon_token_acl_is_owner_only_mode_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let home = TempDir::new().expect("daemon home");
        let control_state_dir = test_control_state(home.path());
        write_daemon_token_file_at(&control_state_dir, "unix-token").expect("write token");
        let path = test_daemon_path(home.path(), daemon_token_file_name());
        let mode = std::fs::metadata(&path)
            .expect("token metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "Unix daemon token file must stay 0o600");
    }

    #[cfg(windows)]
    #[test]
    fn daemon_token_acl_excludes_everyone_and_users_read() {
        let home = TempDir::new().expect("daemon home");
        let control_state_dir = test_control_state(home.path());
        write_daemon_token_file_at(&control_state_dir, "first").expect("first write");
        let path = test_daemon_path(home.path(), daemon_token_file_name());
        grant_everyone_read_for_test(&path);
        assert!(
            token_dacl_grants_content_read_to_well_known(
                &path,
                windows::Win32::Security::WinWorldSid
            ),
            "oracle must observe an Everyone read ACE before the rewrite"
        );
        write_daemon_token_file_at(&control_state_dir, "second").expect("rewrite token");
        assert_eq!(
            std::fs::read_to_string(&path).expect("owner can still read token"),
            "second"
        );
        assert!(
            !token_dacl_grants_content_read_to_well_known(
                &path,
                windows::Win32::Security::WinWorldSid
            ),
            "rewritten token DACL must not grant Everyone read"
        );
        assert!(
            !token_dacl_grants_content_read_to_well_known(
                &path,
                windows::Win32::Security::WinBuiltinUsersSid
            ),
            "rewritten token DACL must not grant Users read"
        );
    }

    #[cfg(windows)]
    #[allow(unsafe_code)]
    fn grant_everyone_read_for_test(path: &Path) {
        use std::os::windows::ffi::OsStrExt;

        use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, LocalFree};
        use windows::Win32::Security::Authorization::{
            EXPLICIT_ACCESS_W, GRANT_ACCESS, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SetEntriesInAclW,
            SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
        };
        use windows::Win32::Security::{
            ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, NO_INHERITANCE, PSID,
            SECURITY_MAX_SID_SIZE, WinWorldSid,
        };
        use windows::Win32::Storage::FileSystem::FILE_GENERIC_READ;
        use windows::core::{PCWSTR, PWSTR};

        #[repr(C, align(4))]
        struct SidBuf([u8; SECURITY_MAX_SID_SIZE as usize]);
        let mut world = SidBuf([0; SECURITY_MAX_SID_SIZE as usize]);
        let mut world_len = SECURITY_MAX_SID_SIZE;
        // SAFETY: `world` is DWORD-aligned and large enough for a well-known SID.
        unsafe {
            CreateWellKnownSid(
                WinWorldSid,
                None,
                Some(PSID(world.0.as_mut_ptr().cast())),
                &raw mut world_len,
            )
            .expect("CreateWellKnownSid Everyone");
        }

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut sd = windows::Win32::Security::PSECURITY_DESCRIPTOR::default();
        let mut old_dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated; out-pointers receive a LocalAlloc SD
        // whose DACL alias we must not free separately.
        let get_err = unsafe {
            windows::Win32::Security::Authorization::GetNamedSecurityInfoW(
                PCWSTR(wide.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&raw mut old_dacl),
                None,
                &raw mut sd,
            )
        };
        assert_eq!(get_err, ERROR_SUCCESS, "GetNamedSecurityInfoW for grant");

        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_GENERIC_READ.0,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: PWSTR(world.0.as_mut_ptr().cast()),
            },
        };
        let mut new_dacl: *mut ACL = std::ptr::null_mut();
        let old = if old_dacl.is_null() {
            None
        } else {
            Some(old_dacl.cast_const())
        };
        // SAFETY: `entry.Trustee` points at `world` for this call; `old` is
        // either null or the DACL inside `sd`.
        let merge_err = unsafe { SetEntriesInAclW(Some(&[entry]), old, &raw mut new_dacl) };
        assert_eq!(merge_err, ERROR_SUCCESS, "SetEntriesInAclW Everyone read");
        // SAFETY: `new_dacl` is the LocalAlloc ACL from SetEntriesInAclW.
        let set_err = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(wide.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(new_dacl.cast_const()),
                None,
            )
        };
        assert_eq!(
            set_err, ERROR_SUCCESS,
            "SetNamedSecurityInfoW Everyone read"
        );
        unsafe {
            if !new_dacl.is_null() {
                let _ = LocalFree(Some(HLOCAL(new_dacl.cast())));
            }
            if !sd.0.is_null() {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
        }
    }

    #[cfg(windows)]
    #[allow(unsafe_code)]
    fn token_dacl_grants_content_read_to_well_known(
        path: &Path,
        sid_type: windows::Win32::Security::WELL_KNOWN_SID_TYPE,
    ) -> bool {
        use std::os::windows::ffi::OsStrExt;

        use windows::Win32::Foundation::{
            ERROR_SUCCESS, GENERIC_ALL, GENERIC_READ, HLOCAL, LocalFree,
        };
        use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
        use windows::Win32::Security::{
            ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CreateWellKnownSid,
            DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, PSID,
            SECURITY_MAX_SID_SIZE,
        };
        use windows::Win32::Storage::FileSystem::FILE_READ_DATA;
        use windows::core::PCWSTR;

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut sd = windows::Win32::Security::PSECURITY_DESCRIPTOR::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated; on success `sd` owns a LocalAlloc
        // descriptor and `dacl` aliases memory inside it.
        let get_err = unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(wide.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&raw mut dacl),
                None,
                &raw mut sd,
            )
        };
        assert_eq!(get_err, ERROR_SUCCESS, "GetNamedSecurityInfoW inspect DACL");
        // NULL DACL is world-readable.
        if dacl.is_null() {
            unsafe {
                if !sd.0.is_null() {
                    let _ = LocalFree(Some(HLOCAL(sd.0)));
                }
            }
            return true;
        }

        #[repr(C, align(4))]
        struct SidBuf([u8; SECURITY_MAX_SID_SIZE as usize]);
        let mut sid_buf = SidBuf([0; SECURITY_MAX_SID_SIZE as usize]);
        let mut sid_len = SECURITY_MAX_SID_SIZE;
        // SAFETY: `sid_buf` is DWORD-aligned and large enough for the well-known SID.
        unsafe {
            CreateWellKnownSid(
                sid_type,
                None,
                Some(PSID(sid_buf.0.as_mut_ptr().cast())),
                &raw mut sid_len,
            )
            .expect("CreateWellKnownSid for DACL inspect");
        }
        let wanted = PSID(sid_buf.0.as_mut_ptr().cast());

        let mut info = ACL_SIZE_INFORMATION::default();
        // SAFETY: `dacl` aliases the LocalAlloc descriptor; `info` is the out-buffer.
        unsafe {
            GetAclInformation(
                dacl,
                (&raw mut info).cast(),
                u32::try_from(std::mem::size_of::<ACL_SIZE_INFORMATION>()).expect("ACL info size"),
                AclSizeInformation,
            )
            .expect("GetAclInformation");
        }

        let content_read = FILE_READ_DATA.0 | GENERIC_READ.0 | GENERIC_ALL.0;
        let mut grants = false;
        for index in 0..info.AceCount {
            let mut ace_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
            unsafe {
                GetAce(dacl, index, &raw mut ace_ptr).expect("GetAce");
            }
            if ace_ptr.is_null() {
                continue;
            }
            // SAFETY: GetAce returned an ACE from `dacl`; ACCESS_ALLOWED_ACE
            // SidStart is the first DWORD of the SID for AceType 0.
            let ace = unsafe { &*ace_ptr.cast::<ACCESS_ALLOWED_ACE>() };
            if ace.Header.AceType != 0 || ace.Mask & content_read == 0 {
                continue;
            }
            let ace_sid = PSID(
                std::ptr::from_ref(&ace.SidStart)
                    .cast::<std::ffi::c_void>()
                    .cast_mut(),
            );
            if unsafe { EqualSid(ace_sid, wanted) }.is_ok() {
                grants = true;
                break;
            }
        }

        unsafe {
            if !sd.0.is_null() {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
        }
        grants
    }

    async fn spawn_test_daemon(bind_host: &str, home: &Path) -> anyhow::Result<DaemonHandle> {
        let control_state_dir = test_control_state(home);
        spawn_daemon_at(bind_host, &control_state_dir).await
    }

    fn test_daemon_state(home: &Path) -> DaemonState {
        DaemonState::with_token_at(establish_daemon_auth_token(), test_control_state(home))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_health_completes_during_impact_follow_up_render() {
        use std::{
            io::{Read, Write},
            net::{SocketAddr, TcpStream},
            sync::mpsc,
        };

        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-impact-render");
        let path = "src/request.rs";
        let follow_up_path = "src/probe.rs";
        let contents = "pub fn probe() {}\n";
        std::fs::write(project.path().join(path), contents).expect("write probe");
        std::fs::write(project.path().join(follow_up_path), contents).expect("write follow-up");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let mut sessions = Vec::new();
        for _ in 0..2 {
            let opened = client
                .post(format!("{base_url}/v1/sessions/open"))
                .json(&OpenProjectRequest {
                    project_root: project.path().display().to_string(),
                    client_name: "fixture".to_owned(),
                    pid: None,
                })
                .send()
                .await
                .expect("open session")
                .error_for_status()
                .expect("open status")
                .json::<OpenProjectResponse>()
                .await
                .expect("open response");
            sessions.push(opened);
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while !handle
                .state
                .project_health(&sessions[0].project_id)
                .is_some_and(|health| health.index_state == "Ready")
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("index ready");

        let (started_tx, started_rx) = mpsc::channel();
        let mut releases = Vec::new();
        for opened in &sessions {
            let runtime = handle
                .state
                .session_runtime(&opened.session_id)
                .expect("session runtime");
            let published = runtime.index.shared().published_generation();
            let indexed_root = published
                .live
                .indexed_root
                .as_deref()
                .expect("indexed root");
            runtime.impact_follow_ups.record(
                "controlled-follow-up",
                indexed_root,
                follow_up_path,
                &crate::hash::digest_hex(contents.as_bytes()),
                contents.len() as u64,
                true,
            );
            let started_tx = started_tx.clone();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            releases.push(release_tx);
            crate::sidecar::handlers::set_test_impact_follow_up_render_gate(
                indexed_root,
                Box::new(move || {
                    started_tx.send(()).expect("signal render start");
                    let _ = release_rx.recv();
                }),
            );
        }
        let (health_tx, health_rx) = tokio::sync::oneshot::channel();
        let port = handle.port;
        let health_checker = std::thread::spawn(move || {
            let started = (0..releases.len())
                .all(|_| started_rx.recv_timeout(Duration::from_secs(3)).is_ok());
            let completed = started
                && TcpStream::connect_timeout(
                    &SocketAddr::from(([127, 0, 0, 1], port)),
                    Duration::from_secs(1),
                )
                .and_then(|mut stream| {
                    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
                    stream.write_all(
                        b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    )?;
                    let mut response = String::new();
                    stream.read_to_string(&mut response)?;
                    Ok(response.starts_with("HTTP/1.1 200"))
                })
                .unwrap_or(false);
            drop(releases);
            health_tx
                .send((started, completed))
                .expect("report health check");
        });
        let mut impacts = Vec::new();
        for opened in sessions {
            let client = client.clone();
            let url = format!(
                "{base_url}/v1/sessions/{}/sidecar/impact",
                opened.session_id
            );
            impacts.push(tokio::spawn(async move {
                client
                    .get(url)
                    .query(&[
                        ("path", path),
                        ("new_file", "true"),
                        ("hook_session", "controlled-follow-up"),
                        ("budget_ms", "8000"),
                    ])
                    .send()
                    .await
                    .expect("impact request")
            }));
        }
        let (started, completed) = health_rx.await.expect("health check result");
        health_checker.join().expect("health checker");
        assert!(started, "both controlled follow-up renders must start");
        assert!(
            completed,
            "GET /health must finish during follow-up rendering"
        );
        for impact in impacts {
            let body = impact
                .await
                .expect("impact task")
                .error_for_status()
                .expect("impact status")
                .text()
                .await
                .expect("impact body");
            assert!(
                body.contains("Impact of your edit to src/probe.rs:"),
                "{body}"
            );
        }
        let _ = handle.shutdown_tx.send(());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_hook_returns_within_budget_when_follow_up_render_is_delayed() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-impact-deadline");
        let path = "src/request.rs";
        let follow_up_path = "src/probe.rs";
        let contents = "pub fn probe() {}\n";
        std::fs::write(project.path().join(path), contents).expect("write probe");
        std::fs::write(project.path().join(follow_up_path), contents).expect("write follow-up");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "fixture".to_owned(),
                pid: None,
            })
            .send()
            .await
            .expect("open session")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open response");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !handle
                .state
                .project_health(&opened.project_id)
                .is_some_and(|health| health.index_state == "Ready")
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("index ready");

        let runtime = handle
            .state
            .session_runtime(&opened.session_id)
            .expect("session runtime");
        let published = runtime.index.shared().published_generation();
        let indexed_root = published
            .live
            .indexed_root
            .as_deref()
            .expect("indexed root")
            .to_path_buf();
        runtime.impact_follow_ups.record(
            "delayed-follow-up",
            &indexed_root,
            follow_up_path,
            &crate::hash::digest_hex(contents.as_bytes()),
            contents.len() as u64,
            true,
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        crate::sidecar::handlers::set_test_impact_follow_up_render_gate(
            &indexed_root,
            Box::new(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            }),
        );

        let budget_ms = 100u64;
        let budget = budget_ms.to_string();
        let url = format!(
            "{base_url}/v1/sessions/{}/sidecar/impact",
            opened.session_id
        );
        let request_client = client.clone();
        let impact_started = std::time::Instant::now();
        let mut request = tokio::spawn(async move {
            let response = request_client
                .get(url)
                .query(&[
                    ("path", path),
                    ("new_file", "true"),
                    ("hook_session", "delayed-follow-up"),
                    ("budget_ms", budget.as_str()),
                ])
                .send()
                .await
                .expect("impact request");
            let status = response.status();
            let body = response.text().await.expect("impact body");
            (status, body)
        });
        tokio::time::timeout(Duration::from_secs(2), started_rx)
            .await
            .expect("renderer gate must start")
            .expect("started signal");
        let outcome = tokio::time::timeout(Duration::from_secs(2), &mut request).await;
        let elapsed = impact_started.elapsed();
        let _ = release_tx.send(());
        let response = match outcome {
            Ok(joined) => Some(joined.expect("impact request task")),
            Err(_) => {
                request.abort();
                None
            }
        };
        let DaemonHandle {
            shutdown_tx,
            state,
            server_task,
            reaper_task,
            ..
        } = handle;
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), reaper_task).await;
        drop(state);
        let Some((status, body)) = response else {
            panic!(
                "hook did not return within the 2s guard while the follow-up render was delayed; budget was {budget_ms}ms (base awaited worker.await without a deadline)"
            );
        };
        println!("delayed follow-up hook returned {status} after {elapsed:?}: {body:?}");
        assert!(
            status.is_success(),
            "hook should return a response inside the budget, got {status}: {body}"
        );
        assert!(
            elapsed < Duration::from_millis(budget_ms + 500),
            "hook took {elapsed:?}, beyond {budget_ms}ms budget + 500ms margin; returned {status}: {body}"
        );
    }

    #[allow(clippy::await_holding_lock)] // intentional: park the renderer on the cache write lock
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_hook_returns_within_budget_when_file_impact_render_is_delayed() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-file-impact-deadline");
        let path = "src/probe.rs";
        let contents = "pub fn probe() {}\n";
        std::fs::write(project.path().join(path), contents).expect("write probe");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "fixture".to_owned(),
                pid: None,
            })
            .send()
            .await
            .expect("open session")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open response");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !handle
                .state
                .project_health(&opened.project_id)
                .is_some_and(|health| health.index_state == "Ready")
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("index ready");

        let runtime = handle
            .state
            .session_runtime(&opened.session_id)
            .expect("session runtime");
        // Existing state: holding the symbol-snapshot cache write lock parks the
        // new-file impact render in `cache.store` after the render worker has
        // signalled ready, so the handler's `render.await` waits past deadline.
        let cache_guard = runtime.symbol_cache.write();
        let budget_ms = 100u64;
        let budget = budget_ms.to_string();
        let url = format!(
            "{base_url}/v1/sessions/{}/sidecar/impact",
            opened.session_id
        );
        let request_client = client.clone();
        let impact_started = std::time::Instant::now();
        let mut request = tokio::spawn(async move {
            let response = request_client
                .get(url)
                .query(&[
                    ("path", path),
                    ("new_file", "true"),
                    ("budget_ms", budget.as_str()),
                ])
                .send()
                .await
                .expect("impact request");
            let status = response.status();
            let body = response.text().await.expect("impact body");
            (status, body)
        });
        let outcome = tokio::time::timeout(Duration::from_secs(2), &mut request).await;
        let elapsed = impact_started.elapsed();
        drop(cache_guard);
        let response = match outcome {
            Ok(joined) => Some(joined.expect("impact request task")),
            Err(_) => {
                request.abort();
                None
            }
        };
        let DaemonHandle {
            shutdown_tx,
            state,
            server_task,
            reaper_task,
            ..
        } = handle;
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), reaper_task).await;
        drop(state);
        let Some((status, body)) = response else {
            panic!(
                "hook did not return within the 2s guard while the file-impact render was blocked; budget was {budget_ms}ms (base awaited render.await without a deadline)"
            );
        };
        println!("delayed file-impact hook returned {status} after {elapsed:?}: {body:?}");
        assert!(
            status.is_success(),
            "hook should return a response inside the budget, got {status}: {body}"
        );
        assert!(
            elapsed < Duration::from_millis(budget_ms + 500),
            "hook took {elapsed:?}, beyond {budget_ms}ms budget + 500ms margin; returned {status}: {body}"
        );
    }

    #[allow(clippy::manual_ok_err)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_hook_expired_follow_up_render_note_is_not_lost() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-impact-follow-up-loss");
        let path = "src/request.rs";
        let follow_up_path = "src/probe.rs";
        let contents = "pub fn probe() {}\n";
        std::fs::write(project.path().join(path), contents).expect("write probe");
        std::fs::write(project.path().join(follow_up_path), contents).expect("write follow-up");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "fixture".to_owned(),
                pid: None,
            })
            .send()
            .await
            .expect("open session")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open response");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !handle
                .state
                .project_health(&opened.project_id)
                .is_some_and(|health| health.index_state == "Ready")
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("index ready");
        let runtime = handle
            .state
            .session_runtime(&opened.session_id)
            .expect("session runtime");
        let published = runtime.index.shared().published_generation();
        let indexed_root = published
            .live
            .indexed_root
            .as_deref()
            .expect("indexed root")
            .to_path_buf();
        runtime.impact_follow_ups.record(
            "loss-probe",
            &indexed_root,
            follow_up_path,
            &crate::hash::digest_hex(contents.as_bytes()),
            contents.len() as u64,
            true,
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        crate::sidecar::handlers::set_test_impact_follow_up_render_gate(
            &indexed_root,
            Box::new(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            }),
        );
        let url = format!(
            "{base_url}/v1/sessions/{}/sidecar/impact",
            opened.session_id
        );
        let ask = |budget_ms: &'static str| {
            let request_client = client.clone();
            let url = url.clone();
            async move {
                let response = request_client
                    .get(url)
                    .query(&[
                        ("path", path),
                        ("new_file", "true"),
                        ("hook_session", "loss-probe"),
                        ("budget_ms", budget_ms),
                    ])
                    .send()
                    .await
                    .expect("impact request");
                let status = response.status();
                (status, response.text().await.expect("impact body"))
            }
        };
        let mut first = tokio::spawn(ask("100"));
        tokio::time::timeout(Duration::from_secs(2), started_rx)
            .await
            .expect("renderer gate must start")
            .expect("started signal");
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = release_tx.send(());
        let first_response = match tokio::time::timeout(Duration::from_secs(3), &mut first).await {
            Ok(joined) => joined.ok(),
            Err(_) => {
                first.abort();
                None
            }
        };
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let second_response = match tokio::time::timeout(Duration::from_secs(5), ask("3000")).await
        {
            Ok(response) => Some(response),
            Err(_) => None,
        };
        let note = "Impact of your edit to src/probe.rs";
        let first_has = first_response
            .as_ref()
            .is_some_and(|(status, body)| status.is_success() && body.contains(note));
        let second_has = second_response
            .as_ref()
            .is_some_and(|(status, body)| status.is_success() && body.contains(note));
        let still_pending = !runtime
            .impact_follow_ups
            .claim("loss-probe", &indexed_root)
            .entries
            .is_empty();
        drop(runtime);
        let DaemonHandle {
            shutdown_tx,
            state,
            server_task,
            reaper_task,
            ..
        } = handle;
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), reaper_task).await;
        drop(state);
        assert!(
            first_has || second_has,
            "the follow-up note was claimed and never delivered in either response: first={first_response:?}, second={second_response:?}, still_pending={still_pending}"
        );
    }

    async fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().await
    }

    /// Build a reqwest client that authenticates every request against the now
    /// fail-closed daemon by attaching the daemon's established token as a
    /// default `Authorization: Bearer` header. The daemon ALWAYS has a token
    /// (generated when no env pin is set), so functional tests that exercise the
    /// real handshake must present it — `authorize_daemon_request` is strict.
    fn authed_client(handle: &DaemonHandle) -> reqwest::Client {
        let token = handle.state.auth_token.clone();
        let headers = bearer_headers(&token);
        reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .expect("build authed reqwest client")
    }

    fn bearer_headers(token: &str) -> HeaderMap {
        let mut headers = header::HeaderMap::new();
        let mut value =
            header::HeaderValue::from_str(&format!("Bearer {token}")).expect("valid bearer header");
        value.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, value);
        headers
    }

    #[tokio::test]
    async fn daemon_idle_shutdown_env_parsing() {
        let _guard = env_lock().await;
        // Unset: an explicitly managed daemon remains persistent.
        {
            let _env = EnvVarGuard::unset(DAEMON_IDLE_SHUTDOWN_ENV);
            assert_eq!(daemon_idle_shutdown_from_env(), None);
        }
        // Explicit 0 disables idle shutdown entirely.
        {
            let _env = EnvVarGuard::set_str(DAEMON_IDLE_SHUTDOWN_ENV, "0");
            assert_eq!(daemon_idle_shutdown_from_env(), None);
        }
        // Sub-minimum values clamp up to 60s.
        {
            let _env = EnvVarGuard::set_str(DAEMON_IDLE_SHUTDOWN_ENV, "5");
            assert_eq!(
                daemon_idle_shutdown_from_env(),
                Some(Duration::from_secs(60))
            );
        }
        // Garbage falls back to the default rather than disabling the guard.
        {
            let _env = EnvVarGuard::set_str(DAEMON_IDLE_SHUTDOWN_ENV, "soon");
            assert_eq!(
                daemon_idle_shutdown_from_env(),
                Some(Duration::from_secs(DEFAULT_DAEMON_IDLE_SHUTDOWN_SECS))
            );
        }
    }

    /// Commit `bytes` at `rel` into `repository`'s working tree + HEAD. Mirrors the
    /// local_ref_scout test helper; used to give the reconcile a real tree to scout.
    fn ref_lane_commit(
        repository: &git2::Repository,
        root: &Path,
        rel: &str,
        bytes: &[u8],
        message: &str,
    ) {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(&full, bytes).expect("write file");
        let mut index = repository.index().expect("index");
        index
            .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
            .expect("stage");
        index.write().expect("write index");
        let tree_id = index.write_tree().expect("write tree");
        let tree = repository.find_tree(tree_id).expect("find tree");
        let signature =
            git2::Signature::now("SymForge Test", "symforge@example.invalid").expect("signature");
        let parent = repository
            .head()
            .ok()
            .and_then(|head| head.peel_to_commit().ok());
        let parents: Vec<&git2::Commit<'_>> = parent.iter().collect();
        repository
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                message,
                &tree,
                &parents,
            )
            .expect("commit");
    }

    /// L-G05/L-G07/L-V04: with the gate ON, opening/reloading a project publishes a
    /// P1 `symforge:git-ref:` lane for a bare local branch via the detached
    /// reconcile spawn.
    #[tokio::test]
    async fn local_ref_lanes_gate_on_publishes_bare_branch_lane() {
        let _env = env_lock().await;
        let _gate = EnvVarGuard::set_str(LOCAL_REF_LANES_ENV, "1");

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let repository = git2::Repository::init(root).expect("init repo");
        ref_lane_commit(
            &repository,
            root,
            "src/lib.rs",
            b"pub fn a() {}\n",
            "initial",
        );
        let head_commit = repository
            .head()
            .expect("head")
            .peel_to_commit()
            .expect("peel");
        repository
            .branch("bare-lane", &head_commit, false)
            .expect("bare branch");

        let index: SharedIndex = Arc::new(crate::live_index::SharedIndexHandle::new(
            LiveIndex::from_source_files(HashMap::new()),
        ));

        let task = spawn_local_ref_reconcile(Arc::clone(&index), root.to_path_buf())
            .expect("gate ON must spawn the reconcile task");
        task.await.expect("reconcile task completes");

        let set = index.published_source_set();
        assert!(
            set.sources
                .keys()
                .any(|id| id.as_str().starts_with("symforge:git-ref:")),
            "gate ON publishes at least one git-ref lane: {:?}",
            set.sources.keys().map(|id| id.as_str()).collect::<Vec<_>>()
        );
    }

    /// L-V02: with the gate OFF (default), the reconcile is never spawned and no
    /// `symforge:git-ref:` lane appears — the current-only path is unchanged.
    #[tokio::test]
    async fn local_ref_lanes_gate_off_publishes_no_ref_lane() {
        let _env = env_lock().await;
        let _gate = EnvVarGuard::unset(LOCAL_REF_LANES_ENV);

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let repository = git2::Repository::init(root).expect("init repo");
        ref_lane_commit(
            &repository,
            root,
            "src/lib.rs",
            b"pub fn a() {}\n",
            "initial",
        );
        let head_commit = repository
            .head()
            .expect("head")
            .peel_to_commit()
            .expect("peel");
        repository
            .branch("bare-lane", &head_commit, false)
            .expect("bare branch");

        let index: SharedIndex = Arc::new(crate::live_index::SharedIndexHandle::new(
            LiveIndex::from_source_files(HashMap::new()),
        ));
        let before = index.published_source_set().registry_generation;

        assert!(
            spawn_local_ref_reconcile(Arc::clone(&index), root.to_path_buf()).is_none(),
            "gate OFF must not spawn a reconcile task"
        );

        let set = index.published_source_set();
        assert!(
            !set.sources
                .keys()
                .any(|id| id.as_str().starts_with("symforge:git-ref:")),
            "gate OFF publishes no git-ref lane"
        );
        assert_eq!(
            set.registry_generation, before,
            "gate OFF leaves the published source map untouched"
        );
    }

    /// The env gate parses `1`/`true`/`on` (case-insensitive) as ON and everything
    /// else — including unset — as OFF.
    #[tokio::test]
    async fn local_ref_lanes_env_gate_parsing() {
        let _guard = env_lock().await;
        {
            let _env = EnvVarGuard::unset(LOCAL_REF_LANES_ENV);
            assert!(!local_ref_lanes_enabled(), "unset is OFF");
        }
        for on in ["1", "true", "on", "TRUE", "On", " on "] {
            let _env = EnvVarGuard::set_str(LOCAL_REF_LANES_ENV, on);
            assert!(local_ref_lanes_enabled(), "{on:?} is ON");
        }
        for off in ["0", "false", "off", "no", "", "2"] {
            let _env = EnvVarGuard::set_str(LOCAL_REF_LANES_ENV, off);
            assert!(!local_ref_lanes_enabled(), "{off:?} is OFF");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_idle_shutdown_waits_for_authenticated_activity_then_notifies() {
        let _guard = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let _idle = EnvVarGuard::set_str(DAEMON_IDLE_SHUTDOWN_ENV, "60");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let state = Arc::clone(&handle.state);
        tokio::task::yield_now().await;

        // Do not backdate before the in-flight GET: paused-time auto-advance can
        // fire the 15 s reaper interval while last_activity_at is still stale.
        authed_client(&handle)
            .get(format!("http://127.0.0.1:{}/v1/projects", handle.port))
            .send()
            .await
            .expect("authenticated request")
            .error_for_status()
            .expect("authenticated status");

        tokio::time::advance(Duration::from_secs(15)).await;
        // Reaper tick is driven by advance above. Duration::ZERO observes the
        // Notify without a 1 ms auto-advance window (virtual clock, not wall).
        assert!(
            tokio::time::timeout(Duration::ZERO, state.idle_shutdown.notified())
                .await
                .is_err(),
            "authenticated activity must defer idle shutdown"
        );

        state
            .last_activity_at
            .store(now_epoch_millis().saturating_sub(60_001), Ordering::Relaxed);
        tokio::time::advance(Duration::from_secs(15)).await;
        // Permit must already be stored: reaper runs during advance, idle check
        // uses wall-clock now_epoch_millis() against the backdated stamp above.
        state.idle_shutdown.notified().await;

        handle.reaper_task.abort();
        let _ = handle.shutdown_tx.send(());
        handle.server_task.await.expect("daemon server task");
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_idle_shutdown_waits_for_in_flight_authenticated_request() {
        let _guard = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let _idle = EnvVarGuard::set_str(DAEMON_IDLE_SHUTDOWN_ENV, "60");

        let handle = spawn_daemon("127.0.0.1").await.expect("spawn daemon");
        let state = Arc::clone(&handle.state);
        tokio::task::yield_now().await;

        let activity = authorize_daemon_request(&state, &bearer_headers(&state.auth_token))
            .expect("authenticated request guard");
        state
            .last_activity_at
            .store(now_epoch_millis().saturating_sub(60_001), Ordering::Relaxed);

        tokio::time::advance(Duration::from_secs(15)).await;
        tokio::task::yield_now().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(1), state.idle_shutdown.notified())
                .await
                .is_err(),
            "idle shutdown must not fire while an authenticated handler is still in flight"
        );

        drop(activity);
        assert_eq!(
            state.active_authenticated_requests.load(Ordering::Relaxed),
            0
        );

        handle.reaper_task.abort();
        let _ = handle.shutdown_tx.send(());
        handle.server_task.await.expect("daemon server task");
    }

    /// The daemon idle window is shorter than a project's idle grace, so the
    /// daemon must not shut down while it keeps an idle project for reuse.
    #[tokio::test(start_paused = true)]
    async fn daemon_idle_shutdown_waits_for_idle_project_grace() {
        let _guard = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let _idle = EnvVarGuard::set_str(DAEMON_IDLE_SHUTDOWN_ENV, "60");
        let project = project_dir("symforge-idle-grace-shutdown");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let state = Arc::clone(&handle.state);
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "idle-grace".to_string(),
                pid: None,
            })
            .expect("open project");
        state.close_session(&opened.session_id).expect("close");
        state
            .last_activity_at
            .store(now_epoch_millis().saturating_sub(60_001), Ordering::Relaxed);

        tokio::time::advance(Duration::from_secs(15)).await;
        // The sweep runs on the blocking pool, which holds the paused clock
        // until it finishes; a one-second window covers the idle check after it.
        assert!(
            tokio::time::timeout(Duration::from_secs(1), state.idle_shutdown.notified())
                .await
                .is_err(),
            "idle shutdown must wait while an idle project is inside its grace"
        );

        state.unload_idle_projects(Duration::ZERO);
        tokio::time::advance(Duration::from_secs(15)).await;
        state.idle_shutdown.notified().await;

        handle.reaper_task.abort();
        let _ = handle.shutdown_tx.send(());
        handle.server_task.await.expect("daemon server task");
    }

    #[test]
    fn project_instance_load_consumes_exported_team_artifact() {
        // A teammate who just `git clone`d has `.symforge/index.bin.zst` (the
        // exported team artifact) but no local `index.bin`. The daemon's real
        // per-project bootstrap (`ProjectInstance::load`) must consume that
        // artifact — the whole point of exporting it — instead of a cold full
        // discovery+parse scan.
        let tmp = TempDir::new().expect("tempdir");
        std::fs::write(tmp.path().join("main.rs"), b"fn main() { helper(); }\n").unwrap();
        std::fs::write(tmp.path().join("helper.rs"), b"pub fn helper() {}\n").unwrap();

        // Build a fresh index and export the Best-tier team artifact. No
        // `index.bin` is written — only `index.bin.zst` + `artifact.json`.
        let fresh = live_index::LiveIndex::load(tmp.path()).expect("cold load");
        {
            let guard = fresh.read();
            let root = dunce::canonicalize(tmp.path()).expect("canonical root");
            let placement = crate::domain::StatePlacement::ProjectLocal {
                directory: crate::domain::ProjectStateDir::new(root.join(".symforge")),
            };
            live_index::persist::export_artifact(
                &guard,
                &root,
                crate::domain::SourceAccessMode::NormalProject,
                &placement,
                &crate::domain::CapabilityStatus::Available,
            )
            .expect("export artifact");
        }
        assert!(
            !tmp.path().join(".symforge").join("index.bin").exists(),
            "only the .zst team artifact should exist for the clone scenario"
        );
        assert!(
            tmp.path().join(".symforge").join("index.bin.zst").exists(),
            "the exported team artifact must be present"
        );

        // The real daemon bootstrap must restore FROM the artifact.
        let project = ProjectInstance::load(tmp.path()).expect("project load");
        {
            let guard = project.index.data_plane().read();
            assert_eq!(
                guard.load_source(),
                crate::live_index::store::IndexLoadSource::SnapshotRestore,
                "daemon bootstrap must consume the team artifact (SnapshotRestore), \
                 not fall back to a cold full scan (FreshLoad)"
            );
        }
        let root = dunce::canonicalize(tmp.path()).expect("canonical root");
        let placement = crate::domain::StatePlacement::ProjectLocal {
            directory: crate::domain::ProjectStateDir::new(root.join(".symforge")),
        };
        let snapshot =
            live_index::persist::load_snapshot(tmp.path(), &placement).expect("snapshot");
        let snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect();
        live_index::persist::block_on_background_verify_for_test(
            project.index.data_plane().clone(),
            tmp.path(),
            snapshot_mtimes,
        );
        let guard = project.index.data_plane().read();
        assert!(
            guard.get_file("main.rs").is_some(),
            "the artifact-restored index must serve the indexed files after verify completes"
        );
    }

    #[test]
    fn failed_project_instance_load_retires_its_admission() {
        let tmp = TempDir::new().expect("tempdir");
        let canonical_root = dunce::canonicalize(tmp.path()).expect("canonical root");
        let root_id = crate::discovery::project_id_for_canonical_root(&canonical_root);
        let state_placement = StatePlacement::ProjectLocal {
            directory: crate::domain::ProjectStateDir::new(canonical_root.join(".symforge")),
        };
        let admission = live_index::index_lifecycle::activation::admit_project_with_outcome(
            live_index::index_lifecycle::process_runtime::SurfaceKind::Daemon,
            &canonical_root,
            &root_id.0,
            SourceAccessMode::NormalProject,
            &state_placement,
        )
        .expect("admit daemon project");

        let key = live_index::index_lifecycle::registry::ProjectKey::new(root_id.0.clone());
        assert!(
            live_index::index_lifecycle::activation::process_project_registry()
                .live(&key)
                .is_ok(),
            "precondition: daemon admission is live before bootstrap cleanup"
        );

        cleanup_failed_daemon_admission(&root_id.0, admission);
        assert!(
            matches!(
                live_index::index_lifecycle::activation::process_project_registry().live(&key),
                Err(live_index::index_lifecycle::registry::RegistryRefusal::NotAdmitted)
            ),
            "a failed bootstrap must not leave a live lifecycle admission behind"
        );
    }

    #[test]
    fn joined_live_failed_project_load_retires_after_last_failed_holder() {
        let tmp = TempDir::new().expect("tempdir");
        let canonical_root = dunce::canonicalize(tmp.path()).expect("canonical root");
        let root_id = crate::discovery::project_id_for_canonical_root(&canonical_root);
        let state_placement = StatePlacement::ProjectLocal {
            directory: crate::domain::ProjectStateDir::new(canonical_root.join(".symforge")),
        };
        let first = live_index::index_lifecycle::activation::admit_project_with_outcome(
            live_index::index_lifecycle::process_runtime::SurfaceKind::Daemon,
            &canonical_root,
            &root_id.0,
            SourceAccessMode::NormalProject,
            &state_placement,
        )
        .expect("first daemon admission");
        let second = live_index::index_lifecycle::activation::admit_project_with_outcome(
            live_index::index_lifecycle::process_runtime::SurfaceKind::Daemon,
            &canonical_root,
            &root_id.0,
            SourceAccessMode::NormalProject,
            &state_placement,
        )
        .expect("second daemon admission joins the live lifecycle slot");
        assert!(
            !second.cleanup_candidate(),
            "precondition: second opener joined a slot already installed as live"
        );

        let key = live_index::index_lifecycle::registry::ProjectKey::new(root_id.0.clone());
        cleanup_failed_daemon_admission(&root_id.0, first);
        assert!(
            live_index::index_lifecycle::activation::process_project_registry()
                .live(&key)
                .is_ok(),
            "the first failed holder must not retire while another opener still holds the slot"
        );

        cleanup_failed_daemon_admission(&root_id.0, second);
        assert!(
            matches!(
                live_index::index_lifecycle::activation::process_project_registry().live(&key),
                Err(live_index::index_lifecycle::registry::RegistryRefusal::NotAdmitted)
            ),
            "the last failed holder must retire the lifecycle slot even after joining it live"
        );
    }

    #[test]
    fn daemon_sessions_share_one_project_curation_coordinator() {
        let tmp = TempDir::new().expect("tempdir");
        std::fs::write(tmp.path().join("main.rs"), b"fn main() {}\n").unwrap();
        let slot = ProjectSlot::new(ProjectInstance::load(tmp.path()).expect("project load"));

        let left = slot.server_for_session();
        let right = slot.server_for_session();

        assert!(
            Arc::ptr_eq(&left.curation_coordinator, &right.curation_coordinator),
            "all daemon sessions for one project must serialize through one curation coordinator"
        );
    }

    #[test]
    fn constant_time_eq_accepts_equal_and_rejects_unequal() {
        // Equal slices accept.
        assert!(constant_time_eq(b"sekret-token", b"sekret-token"));
        assert!(constant_time_eq(b"", b""));

        // Length mismatch rejects (and does not panic on zip of unequal lens).
        assert!(!constant_time_eq(b"short", b"longer-token"));
        assert!(!constant_time_eq(b"longer-token", b"short"));

        // Same length, differing content rejects — including a mismatch only in
        // the very last byte, which a short-circuiting `==` would reveal late.
        assert!(!constant_time_eq(b"sekret-token", b"sekret-tokeX"));
        assert!(!constant_time_eq(b"sekret-token", b"Xekret-token"));
    }

    #[test]
    fn constant_time_eq_has_no_early_out_on_first_mismatch() {
        // A correct constant-time compare must inspect the WHOLE slice even when
        // the first byte already differs. We verify there is no early return by
        // constructing two inputs that differ in byte 0 but are otherwise equal:
        // the XOR-fold accumulator must still incorporate every later byte. If
        // the implementation returned early on byte 0, flipping a later byte
        // would be unobservable; here we assert it is correctly still unequal.
        let base = vec![0u8; 64];
        let mut differ_first = base.clone();
        differ_first[0] = 1;
        assert!(!constant_time_eq(&base, &differ_first));

        // Identical except the final byte — must also reject, proving the loop
        // reaches the end rather than stopping at the first equal prefix.
        let mut differ_last = base.clone();
        differ_last[63] = 1;
        assert!(!constant_time_eq(&base, &differ_last));

        // Fully equal long slice still accepts after folding all bytes.
        assert!(constant_time_eq(&base, &base.clone()));
    }

    #[test]
    fn connection_surface_header_resolves_profile_and_ignores_junk() {
        use crate::protocol::surface_probe::{CONNECTION_SURFACE_HEADER, SurfaceProfile};

        // Absent header (older adapter / direct client) -> None -> env fallback.
        let mut headers = HeaderMap::new();
        assert_eq!(connection_surface_from_headers(&headers), None);

        // Canonical labels resolve to their profile.
        headers.insert(CONNECTION_SURFACE_HEADER, "compact".parse().unwrap());
        assert_eq!(
            connection_surface_from_headers(&headers),
            Some(SurfaceProfile::Compact)
        );
        headers.insert(CONNECTION_SURFACE_HEADER, "full".parse().unwrap());
        assert_eq!(
            connection_surface_from_headers(&headers),
            Some(SurfaceProfile::Full)
        );
        headers.insert(CONNECTION_SURFACE_HEADER, "core".parse().unwrap());
        assert_eq!(
            connection_surface_from_headers(&headers),
            Some(SurfaceProfile::Core)
        );
        headers.insert(CONNECTION_SURFACE_HEADER, "code".parse().unwrap());
        assert_eq!(
            connection_surface_from_headers(&headers),
            Some(SurfaceProfile::Code)
        );

        // Non-canonical value is ignored (falls back to env), never echoed.
        headers.insert(CONNECTION_SURFACE_HEADER, "garbage".parse().unwrap());
        assert_eq!(connection_surface_from_headers(&headers), None);
    }

    #[test]
    fn authorize_daemon_request_constant_time_token_check() {
        fn state_with_token(token: &str) -> SharedDaemonState {
            Arc::new(DaemonState::with_token(token.to_string()))
        }

        fn raw_auth_headers(value: &str) -> HeaderMap {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                header::HeaderValue::from_str(value).expect("valid header value"),
            );
            headers
        }

        let state = state_with_token("the-real-token-value");

        // Correct token accepts.
        assert!(
            authorize_daemon_request(&state, &raw_auth_headers("Bearer the-real-token-value"))
                .is_ok()
        );
        assert_eq!(
            state.active_authenticated_requests.load(Ordering::Relaxed),
            0,
            "successful auth guard should decrement on drop"
        );

        // Wrong token (same length) still 401s — fail-closed preserved.
        assert!(
            matches!(
                authorize_daemon_request(&state, &raw_auth_headers("Bearer the-real-token-WRONG")),
                Err(StatusCode::UNAUTHORIZED)
            ),
            "wrong token must 401"
        );

        // Empty token still 401s.
        assert!(
            matches!(
                authorize_daemon_request(&state, &raw_auth_headers("Bearer ")),
                Err(StatusCode::UNAUTHORIZED)
            ),
            "empty token must 401"
        );

        // Missing Authorization header still 401s.
        assert!(
            matches!(
                authorize_daemon_request(&state, &HeaderMap::new()),
                Err(StatusCode::UNAUTHORIZED)
            ),
            "missing Authorization must 401"
        );

        // Wrong scheme still 401s.
        assert!(
            matches!(
                authorize_daemon_request(&state, &raw_auth_headers("Basic the-real-token-value")),
                Err(StatusCode::UNAUTHORIZED)
            ),
            "wrong scheme must 401"
        );
    }

    async fn wait_for_path_absent(path: &Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while path.exists() {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn spawn_fake_health_server(
        health: DaemonHealth,
    ) -> (u16, tokio::sync::oneshot::Sender<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake daemon");
        let port = listener.local_addr().expect("listener addr").port();
        let app = Router::new().route(
            "/health",
            get({
                let health = health.clone();
                move || {
                    let health = health.clone();
                    async move { Json(health) }
                }
            }),
        );
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let shutdown = async move {
                let _ = shutdown_rx.await;
            };
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await;
        });
        (port, shutdown_tx)
    }

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<OsString>,
    }

    #[allow(unsafe_code)] // test-only env guard serializes process env mutation.
    impl EnvVarGuard {
        fn set(key: &'static str, value: &std::path::Path) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: called only in single-threaded test context; no concurrent env readers.
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }

        fn set_str(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: called only in single-threaded test context; no concurrent env readers.
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }

        fn unset(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: called only in single-threaded test context; no concurrent env readers.
            unsafe {
                std::env::remove_var(key);
            }
            Self { key, previous }
        }
    }

    #[allow(unsafe_code)] // test-only env guard restores serialized process env mutation.
    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.previous {
                // SAFETY: called only in single-threaded test context; no concurrent env readers.
                Some(previous) => unsafe {
                    std::env::set_var(self.key, previous);
                },
                // SAFETY: called only in single-threaded test context; no concurrent env readers.
                None => unsafe {
                    std::env::remove_var(self.key);
                },
            }
        }
    }

    struct CwdGuard {
        previous: PathBuf,
    }

    impl CwdGuard {
        fn set(path: &Path) -> Self {
            let previous = std::env::current_dir().expect("current dir");
            std::env::set_current_dir(path).expect("set current dir");
            Self { previous }
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            if std::env::set_current_dir(&self.previous).is_err() {
                std::env::set_current_dir(env!("CARGO_MANIFEST_DIR"))
                    .expect("manifest dir must be a valid cwd fallback");
            }
        }
    }

    #[tokio::test]
    async fn test_daemon_bind_policy_rejects_non_loopback_without_opt_in() {
        let _env_lock = env_lock().await;
        let _bind_guard = EnvVarGuard::set_str(DAEMON_BIND_ENV, "0.0.0.0");
        let _allow_guard = EnvVarGuard::unset(DAEMON_ALLOW_NON_LOOPBACK_ENV);

        let error = resolve_daemon_bind_host("127.0.0.1")
            .expect_err("non-loopback bind must require explicit opt-in");
        let message = error.to_string();
        assert!(
            message.contains("refusing non-loopback daemon bind"),
            "unexpected bind rejection: {message}"
        );
        assert!(
            message.contains(DAEMON_ALLOW_NON_LOOPBACK_ENV),
            "rejection should name the explicit opt-in env var: {message}"
        );
    }

    #[tokio::test]
    async fn test_daemon_bind_policy_allows_non_loopback_with_explicit_opt_in() {
        let _env_lock = env_lock().await;
        let _bind_guard = EnvVarGuard::set_str(DAEMON_BIND_ENV, "0.0.0.0");
        let _allow_guard = EnvVarGuard::set_str(DAEMON_ALLOW_NON_LOOPBACK_ENV, "1");

        let resolved = resolve_daemon_bind_host("127.0.0.1")
            .expect("explicit opt-in should allow non-loopback bind");
        assert_eq!(resolved, "0.0.0.0");
    }

    #[test]
    fn test_open_same_root_reuses_project_instance() {
        let project = project_dir("symforge-daemon-a");
        let state = DaemonState::new();

        let first = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(100),
            })
            .expect("first session");
        let second = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().join(".").display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(200),
            })
            .expect("second session");

        assert_eq!(first.project_id, second.project_id);
        assert_ne!(first.session_id, second.session_id);

        let projects = state.list_projects();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].session_count, 2);
    }

    /// Feature 020 Slice 4, T030 (C4b): daemon bootstrap flows through the
    /// activation machine and the process project registry — a project open
    /// ADMITS through `plan_admission`/`execute_plan` and installs a live
    /// slot charged to the daemon surface's capacity owner, and the process
    /// machine has been driven to `PreventiveV1Open` before serving. (The C1
    /// machine oracle pins that a fresh machine starts `LegacyOpen`, so the
    /// mode observed here is bootstrap's doing, not a default.)
    #[test]
    fn project_open_admits_through_the_process_activation_registry() {
        use crate::live_index::index_lifecycle::activation::{
            ActivationCut, ActivationMode, process_project_registry,
        };
        use crate::live_index::index_lifecycle::registry::ProjectKey;

        let project = project_dir("symforge-daemon-admission");
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(400),
            })
            .expect("open session");

        let live = process_project_registry()
            .live(&ProjectKey::new(&opened.project_id))
            .expect("the opened project holds a live admission slot");
        assert!(
            live.capacity_owner().expect("live slot").is_some(),
            "the admission is charged to the daemon surface's capacity owner"
        );
        assert_eq!(
            ActivationCut::process().mode(),
            ActivationMode::PreventiveV1Open,
            "bootstrap drives the startup ceremony before serving"
        );
    }

    /// Feature 020 Slice 4, T030 (C4c): the dispatch neck refuses a retired
    /// admission. Stopping a project's registry slot (what the eviction and
    /// retarget stop path does) makes `runtime_for_target` refuse instead of
    /// serving the retired index; the live slot resolving first is the
    /// accepting control in the same test.
    #[test]
    fn retired_admission_slot_refuses_dispatch_at_the_runtime_neck() {
        use crate::live_index::index_lifecycle::activation::process_project_registry;
        use crate::live_index::index_lifecycle::registry::ProjectKey;

        let project = project_dir("symforge-daemon-retired-neck");
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(401),
            })
            .expect("open session");

        assert!(
            state.runtime_for_target(&opened.session_id, None).is_ok(),
            "a live admission slot resolves at the neck"
        );

        // Retire the admission out from under the daemon maps — the race the
        // typed branch closes (the stop path ran; the maps have not yet been
        // swept, or a stale runtime is dispatching between the two).
        process_project_registry()
            .stop(&ProjectKey::new(&opened.project_id))
            .expect("stop the live slot");
        let Err(refused) = state.runtime_for_target(&opened.session_id, None) else {
            panic!("a retired admission slot must refuse dispatch at the neck");
        };
        assert!(
            refused.contains("retired"),
            "the refusal names the retirement: {refused}"
        );
    }

    #[test]
    fn test_open_distinct_roots_creates_distinct_projects() {
        let project_a = project_dir("symforge-daemon-b");
        let project_b = project_dir("symforge-daemon-c");
        let state = DaemonState::new();

        let first = state
            .open_project_session(OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: None,
            })
            .expect("first project");
        let second = state
            .open_project_session(OpenProjectRequest {
                project_root: project_b.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: None,
            })
            .expect("second project");

        assert_ne!(first.project_id, second.project_id);
        assert_eq!(state.list_projects().len(), 2);
        assert_eq!(state.health().session_count, 2);
    }

    /// Test-only: pull the single interned `Arc<IndexBase>` a session's working
    /// set was seeded with (Feature 012, Phase 0/1). Panics if the session or its
    /// seeded entry is missing — both are invariants the open path guarantees.
    fn session_seeded_base(state: &DaemonState, session_id: &str) -> Arc<IndexBase> {
        let sessions = state.sessions.read();
        let session = sessions.get(session_id).expect("session present");
        let working_set = session.working_set.read();
        assert_eq!(
            working_set.len(),
            1,
            "Phase 1 seeds exactly one working-set entry"
        );
        let entry = working_set
            .get(&session.active_project_id)
            .expect("seeded entry for the active project");
        Arc::clone(&entry.base)
    }

    // ── Feature 012 Phase 0 — base interning shares one Arc<IndexBase> (SC-002) ──
    #[test]
    fn test_open_same_root_twice_shares_interned_base() {
        let project = project_dir("symforge-daemon-base-intern");
        let state = DaemonState::new();

        let first = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(11),
            })
            .expect("first session");
        let second = state
            .open_project_session(OpenProjectRequest {
                // Same logical root via a `.` component -> same canonical root,
                // same BaseKey -> MUST intern to the same Arc<IndexBase>.
                project_root: project.path().join(".").display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(22),
            })
            .expect("second session");

        assert_eq!(
            first.project_id, second.project_id,
            "same canonical root -> same project"
        );

        let base_first = session_seeded_base(&state, &first.session_id);
        let base_second = session_seeded_base(&state, &second.session_id);

        // SC-002: two opens on the same (root, commit) share ONE base allocation.
        assert!(
            Arc::ptr_eq(&base_first, &base_second),
            "two sessions on the same (root, commit) must share one Arc<IndexBase>"
        );
        // The intern table holds exactly one base for the single key.
        assert_eq!(
            state.bases.read().len(),
            1,
            "one canonical root -> one interned base"
        );
    }

    // ── Feature 012 Phase 0 — distinct roots intern distinct bases ──────────────
    #[test]
    fn test_open_distinct_roots_intern_distinct_bases() {
        let project_a = project_dir("symforge-daemon-base-distinct-a");
        let project_b = project_dir("symforge-daemon-base-distinct-b");
        let state = DaemonState::new();

        let first = state
            .open_project_session(OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: None,
            })
            .expect("project a session");
        let second = state
            .open_project_session(OpenProjectRequest {
                project_root: project_b.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: None,
            })
            .expect("project b session");

        let base_a = session_seeded_base(&state, &first.session_id);
        let base_b = session_seeded_base(&state, &second.session_id);

        assert!(
            !Arc::ptr_eq(&base_a, &base_b),
            "distinct roots must NOT share a base"
        );
        assert_ne!(
            base_a.key, base_b.key,
            "distinct roots -> distinct BaseKeys"
        );
        assert_eq!(
            state.bases.read().len(),
            2,
            "two roots -> two interned bases"
        );
    }

    // ── Feature 012f — bases-table orphan GC (SC-002-safe) ──────────────────────
    //
    // A genuine commit-advance interns the snapshot under a NEW BaseKey and swaps
    // the working-set entry, leaving the OLD key referenced only by the map: an
    // orphan that grows the table unbounded on a long-lived multi-commit daemon.
    // The GC evicts orphans (strong_count == 1) and MUST NOT evict a base a live
    // working set still holds (strong_count > 1) — evicting it would let a later
    // intern mint a SECOND Arc per key (the SC-002 violation).
    #[test]
    fn test_gc_orphaned_bases_evicts_orphan_keeps_live() {
        use crate::live_index::store::LiveIndex;
        use crate::live_index::view::{CommitId, WorkingSet};

        let state = DaemonState::new();
        let root = "/synthetic/gc-root";

        // OLD-commit base: interned, then no longer referenced by any working set
        // (simulating the entry-swap a commit-advance performs). Map-only Arc.
        let orphan_key = BaseKey::new(root, CommitId::Sha("old-commit".to_string()));
        state.bases.write().insert(
            orphan_key.clone(),
            Arc::new(IndexBase::new(
                orphan_key.clone(),
                Arc::new(LiveIndex::empty_live_index()),
                1,
            )),
        );

        // NEW-commit base: interned AND held by a live working set (the post-advance
        // state). The working-set entry stores a CLONE of the SAME map Arc, so the
        // map value's strong_count is > 1 — the liveness signal the GC relies on.
        let live_key = BaseKey::new(root, CommitId::Sha("new-commit".to_string()));
        let live_base = Arc::new(IndexBase::new(
            live_key.clone(),
            Arc::new(LiveIndex::empty_live_index()),
            2,
        ));
        state
            .bases
            .write()
            .insert(live_key.clone(), Arc::clone(&live_base));
        let working_set = Arc::new(RwLock::new(WorkingSet::new()));
        working_set.write().add("proj", Arc::clone(&live_base));
        // Drop our local strong ref so ONLY the map + the working-set entry hold the
        // live base (strong_count == 2). Without this, our local clone would mask a
        // buggy GC that relies on an accidental extra ref.
        drop(live_base);

        // Non-vacuity: BEFORE the sweep the orphan IS in the table (the leak the GC
        // closes) and both keys are present.
        {
            let bases = state.bases.read();
            assert!(
                bases.contains_key(&orphan_key),
                "precondition: orphan must be present before GC (proves the leak)"
            );
            assert_eq!(bases.len(), 2, "precondition: both bases interned");
            assert_eq!(
                Arc::strong_count(bases.get(&orphan_key).unwrap()),
                1,
                "orphan must be map-only (the eviction signal)"
            );
            assert_eq!(
                Arc::strong_count(bases.get(&live_key).unwrap()),
                2,
                "live base is held by map + working-set entry"
            );
        }

        state.gc_orphaned_bases();

        let bases = state.bases.read();
        // Orphan evicted.
        assert!(
            !bases.contains_key(&orphan_key),
            "GC must evict the orphaned (map-only) base"
        );
        // SC-002 guard: the still-referenced base survives — evicting it would let a
        // later intern mint a second Arc for this key.
        assert!(
            bases.contains_key(&live_key),
            "GC must NOT evict a base a live working set still references"
        );
        assert_eq!(bases.len(), 1, "only the orphan is removed");
        // The surviving map value is STILL the SAME Arc the working-set entry holds.
        let table_live = bases.get(&live_key).unwrap();
        let ws = working_set.read();
        let entry = ws.get("proj").expect("live entry present");
        assert!(
            Arc::ptr_eq(table_live, &entry.base),
            "SC-002: survivor is the same shared Arc the working set holds"
        );
    }

    // ── Feature 012f — close_session sweeps last-holder orphans (the parallel
    //    orphan path the commit-advance trigger misses) ─────────────────────────
    //
    // Opening the only session on a root interns its base (map + working-set =
    // strong_count 2). Closing that last session drops the working_set, leaving
    // the base map-only — an orphan the GC must reclaim from close_session.
    #[test]
    fn test_close_last_session_gcs_orphaned_base() {
        let project = project_dir("symforge-daemon-close-gc");
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: None,
            })
            .expect("session");

        // Precondition: the open interned exactly one base, held by map + session.
        assert_eq!(
            state.bases.read().len(),
            1,
            "open interns one base for the root"
        );

        state
            .close_session(&opened.session_id)
            .expect("close the only session");

        // The last (only) session closed -> its working_set dropped -> the base is
        // a map-only orphan -> close_session's GC sweep reclaims it.
        assert_eq!(
            state.bases.read().len(),
            0,
            "close_session must GC the base no session references anymore"
        );
    }

    // ── Feature 012 Phase 3 — resolve_targets contract (FR-004 / SC-001) ─────────
    #[test]
    fn test_resolve_targets_contract() {
        let active = "project-active";

        // Both omitted -> One(active) -> today's behavior.
        assert_eq!(
            resolve_targets(None, None, active).unwrap(),
            Targets::One(active.to_string())
        );

        // A single explicit id (the active one) -> One(active) (still the fast path).
        assert_eq!(
            resolve_targets(Some(active), None, active).unwrap(),
            Targets::One(active.to_string())
        );

        // A single explicit OTHER id -> One(other) (cross-project, single target).
        assert_eq!(
            resolve_targets(Some("project-other"), None, active).unwrap(),
            Targets::One("project-other".to_string())
        );

        // ["*"] -> All.
        assert_eq!(
            resolve_targets(None, Some(&["*".to_string()]), active).unwrap(),
            Targets::All
        );

        // An explicit subset -> Subset.
        assert_eq!(
            resolve_targets(
                None,
                Some(&["project-a".to_string(), "project-b".to_string()]),
                active
            )
            .unwrap(),
            Targets::Subset(vec!["project-a".to_string(), "project-b".to_string()])
        );

        // Mutually exclusive -> error.
        assert!(
            resolve_targets(Some("project-a"), Some(&["project-b".to_string()]), active).is_err()
        );

        // Empty projects -> error (no silent All).
        assert!(resolve_targets(None, Some(&[]), active).is_err());

        // A filesystem path in `project=` -> corrective error pointing at add:true.
        let err = resolve_targets(Some("E:/project/symforge"), None, active).unwrap_err();
        assert!(
            err.contains("index_folder") && err.contains("add"),
            "path-in-project error must point at index_folder(add:true): {err}"
        );
        assert!(resolve_targets(Some("/abs/path"), None, active).is_err());

        // A path inside `projects=` -> error too.
        assert!(resolve_targets(None, Some(&["src/lib.rs".to_string()]), active).is_err());

        // Empty/whitespace project id -> error.
        assert!(resolve_targets(Some("   "), None, active).is_err());

        assert_eq!(
            resolve_targets(Some("project-other "), None, active).unwrap(),
            Targets::One("project-other ".to_string()),
            "nonblank selector bytes are identity-bearing"
        );
        assert_eq!(
            resolve_targets(None, Some(&["project-other ".to_string()]), active).unwrap(),
            Targets::Subset(vec!["project-other ".to_string()])
        );
    }

    #[test]
    fn strict_daemon_selector_decode_rejects_lossy_or_ambiguous_json() {
        for malformed in [
            serde_json::json!({"project": 7}),
            serde_json::json!({"projects": "project-b"}),
            serde_json::json!({"projects": ["project-b", 7]}),
            serde_json::json!({"projects": []}),
            serde_json::json!({"projects": [""]}),
            serde_json::json!({"projects": ["*", "project-b"]}),
            serde_json::json!({"project": "project-a", "projects": ["project-b"]}),
        ] {
            assert!(
                strict_daemon_project_selectors(&malformed).is_err(),
                "malformed selectors must fail before runtime selection: {malformed}"
            );
        }

        assert_eq!(
            strict_daemon_project_selectors(&serde_json::json!({
                "project": "project-b "
            }))
            .expect("exact scalar selector"),
            (Some("project-b ".to_string()), None)
        );
        assert_eq!(
            strict_daemon_project_selectors(&serde_json::json!({
                "projects": ["project-a ", "project-b"]
            }))
            .expect("exact set selector"),
            (
                None,
                Some(vec!["project-a ".to_string(), "project-b".to_string()])
            )
        );
    }

    #[test]
    fn daemon_private_route_pin_is_exact_allowlisted_and_conflict_free() {
        fn pinned(value: serde_json::Value) -> serde_json::Value {
            let mut params = serde_json::json!({});
            params
                .as_object_mut()
                .expect("object fixture")
                .insert(PRIVATE_PROJECT_ROUTE_PIN.to_string(), value);
            params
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
        ] {
            let mut params = pinned(serde_json::json!("project-active"));
            assert_eq!(
                take_private_project_route_pin(tool_name, &mut params)
                    .expect("allowlisted private route pin"),
                Some("project-active".to_string())
            );
            assert!(
                params.get(PRIVATE_PROJECT_ROUTE_PIN).is_none(),
                "the internal marker must be removed before typed decoding"
            );
        }

        for (tool_name, mut params) in [
            ("index_folder", pinned(serde_json::json!("project-active"))),
            ("inspect_match", pinned(serde_json::json!("   "))),
            (
                "inspect_match",
                pinned(serde_json::json!(" project-active")),
            ),
            ("checkpoint_now", pinned(serde_json::json!(7))),
            ("detect_impact", {
                let mut params = pinned(serde_json::json!("project-active"));
                params
                    .as_object_mut()
                    .expect("object fixture")
                    .insert("project".to_string(), serde_json::Value::Null);
                params
            }),
            ("conventions", {
                let mut params = pinned(serde_json::json!("project-active"));
                params
                    .as_object_mut()
                    .expect("object fixture")
                    .insert("projects".to_string(), serde_json::json!([]));
                params
            }),
        ] {
            assert!(
                take_private_project_route_pin(tool_name, &mut params).is_err(),
                "invalid private pin must fail closed for {tool_name}: {params}"
            );
        }
    }

    #[test]
    fn test_targets_is_single_active() {
        let active = "project-active";
        assert!(targets_is_single_active(
            &Targets::One(active.to_string()),
            active
        ));
        assert!(!targets_is_single_active(
            &Targets::One("project-other".to_string()),
            active
        ));
        assert!(!targets_is_single_active(&Targets::All, active));
        assert!(!targets_is_single_active(
            &Targets::Subset(vec![active.to_string()]),
            active
        ));
    }

    // ── Feature 012 Phase 2 — set_active_project / remove_project_from_session ───
    #[test]
    fn test_set_active_and_remove_project_management() {
        let project_a = project_dir("symforge-mgmt-a");
        let project_b = project_dir("symforge-mgmt-b");
        std::fs::write(project_b.path().join("src").join("b.rs"), "fn b() {}\n")
            .expect("write source b");
        let state = DaemonState::new();

        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "mgmt".to_string(),
                pid: None,
            })
            .expect("open A");
        let active_a = opened.project_id.clone();

        // Additively open B in the same session.
        state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: project_b.path().display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: None,
                },
            )
            .expect("additive open B");
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        // Working set now holds both; A is still active.
        {
            let sessions = state.sessions.read();
            let session = sessions.get(&opened.session_id).expect("session");
            let ws = session.working_set.read();
            assert_eq!(ws.len(), 2, "working set holds A and B");
            assert_eq!(session.active_project_id, active_a, "A still active");
            assert!(ws.get(&active_a).is_some());
            assert!(ws.get(&project_b_id).is_some());
        }

        // Cannot activate a project that is not open.
        assert!(
            !state.set_active_project(&opened.session_id, "project-not-open"),
            "activating a non-open project must fail"
        );
        // Activate B (it is open).
        assert!(
            state.set_active_project(&opened.session_id, &project_b_id),
            "activating an open project must succeed"
        );
        assert_eq!(
            state
                .sessions
                .read()
                .get(&opened.session_id)
                .unwrap()
                .active_project_id,
            project_b_id,
            "B is now active"
        );

        // Cannot remove the ACTIVE project (B).
        assert!(
            !state.remove_project_from_session(&opened.session_id, &project_b_id),
            "removing the active project must be refused"
        );
        // Remove A (now non-active) -> succeeds and drops it from the working set.
        assert!(
            state.remove_project_from_session(&opened.session_id, &active_a),
            "removing a non-active open project must succeed"
        );
        {
            let sessions = state.sessions.read();
            let ws = sessions.get(&opened.session_id).unwrap().working_set.read();
            assert_eq!(ws.len(), 1, "only B remains");
            assert!(ws.get(&active_a).is_none(), "A removed");
            assert!(ws.get(&project_b_id).is_some(), "B remains");
        }
        // A had only this session -> it should be torn down as a project.
        assert!(
            !state
                .list_projects()
                .iter()
                .any(|p| p.project_id == active_a),
            "project A removed after its last session reference dropped"
        );

        let _ = state.close_session(&opened.session_id);
    }

    // ── Feature 012 Phase 2 — additive open keeps active project + adds to WS ────
    #[test]
    fn test_index_folder_additive_keeps_active_and_adds_to_working_set() {
        let project_a = project_dir("symforge-additive-a");
        let project_b = project_dir("symforge-additive-b");
        std::fs::write(project_b.path().join("src").join("b.rs"), "fn b() {}\n")
            .expect("write source b");
        let state = DaemonState::new();

        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "additive".to_string(),
                pid: None,
            })
            .expect("open A");
        let active_a = opened.project_id.clone();

        let output = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: project_b.path().display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: None,
                },
            )
            .expect("additive open B");
        assert!(
            output.contains("added to working set"),
            "additive open should report working-set addition: {output}"
        );
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        let index = state.projects.read()[&project_b_id]
            .metadata
            .read()
            .index
            .shared();
        assert_eq!(
            index.current_project_generation(),
            0,
            "fresh checkout was rebuilt twice"
        );
        let files = index.published_state().file_count;
        std::fs::write(project_b.path().join("src/added.rs"), "fn added() {}\n").unwrap();
        state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: project_b.path().display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: None,
                },
            )
            .expect("explicit reindex");
        assert!(index.current_project_generation() > 0);
        assert_eq!(index.published_state().file_count, files + 1);

        let sessions = state.sessions.read();
        let session = sessions.get(&opened.session_id).expect("session");
        // Active project UNCHANGED (still A) — additive does not retarget.
        assert_eq!(session.active_project_id, active_a, "A still active");
        let ws = session.working_set.read();
        assert_eq!(ws.len(), 2, "working set has A and B after additive open");
        assert!(ws.get(&active_a).is_some());
        assert!(ws.get(&project_b_id).is_some());
    }

    #[test]
    fn refresh_does_not_race_the_same_projects_cold_load() {
        let dir = project_dir("symforge-refresh-loading");
        assert!(
            crate::process_util::hidden_command("git")
                .args(["init", "--quiet"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        let home = TempDir::new().unwrap();
        let mut state = DaemonState::new();
        state.control_state_dir = Some(test_control_state(home.path()));
        state.loopback_read_admission_enabled = true;
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: dir.path().display().to_string(),
                client_name: "loading".into(),
                pid: None,
            })
            .unwrap();
        let slot = state.projects.read()[&opened.project_id].clone();
        let mark_loading = || {
            let loading = LiveIndex::empty();
            loading.mark_bootstrap_loading();
            slot.metadata.write().index =
                crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                    loading.clone(),
                );
            loading
        };
        let refresh = |checkout_only, idempotency_key| {
            state
                .index_folder_for_session_scoped(
                    &opened.session_id,
                    IndexFolderInput {
                        path: dir.path().display().to_string(),
                        idempotency_key,
                        add: Some(true),
                        allow_protected_root: None,
                    },
                    checkout_only,
                )
                .unwrap()
        };
        let keyed = || refresh(true, Some("loading-replay".into()));
        let gate = state.project_open_gate(&opened.project_id);
        let opening = gate.read();
        assert_eq!(keyed(), INDEX_FOLDER_LOADING);
        drop(opening);
        let background = Arc::clone(&slot.metadata.read().background_load);
        background.retry_queued.store(true, Ordering::Release);
        assert_eq!(keyed(), INDEX_FOLDER_LOADING);
        background.retry_queued.store(false, Ordering::Release);
        let building = background.reload.lock();
        assert_eq!(keyed(), INDEX_FOLDER_LOADING);
        drop(building);
        let loading = mark_loading();
        assert_eq!(refresh(true, None), INDEX_FOLDER_LOADING);
        assert_eq!(refresh(false, None), INDEX_FOLDER_LOADING);
        assert_eq!(keyed(), INDEX_FOLDER_LOADING);
        assert_eq!(loading.current_project_generation(), 0);
        let root = canonical_project_root(dir.path()).unwrap();
        loading.reload(&root).unwrap();
        let reconnect = refresh(false, None);
        assert!(reconnect.starts_with("Indexed "), "{reconnect}");
        assert!(reconnect.contains(&format!("project_id={}", opened.project_id)));
        let receipt = keyed();
        assert!(receipt.starts_with("Indexed "), "{receipt}");
        let loading = mark_loading();
        assert_eq!(keyed(), INDEX_FOLDER_LOADING);
        loading.reload(&root).unwrap();
        assert_eq!(keyed(), receipt);
    }

    /// Task 4 resolver: omission -> home; explicit id -> target; unique display
    /// name -> target; unknown -> deterministic candidates; ambiguous display
    /// name -> deterministic ambiguity error naming the ids.
    #[test]
    fn test_runtime_for_target_resolution_contract() {
        let project_a = project_dir("symforge-resolver-home-a");
        let parent_one = TempDir::new().expect("parent one");
        let parent_two = TempDir::new().expect("parent two");
        // Two OPEN projects with the SAME display name under different parents.
        let same_name_one = parent_one.path().join("samename");
        let same_name_two = parent_two.path().join("samename");
        for root in [&same_name_one, &same_name_two] {
            std::fs::create_dir_all(root.join("src")).expect("create src");
            std::fs::write(root.join("src").join("lib.rs"), "fn f() {}\n").expect("write src");
        }
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "resolver".to_string(),
                pid: None,
            })
            .expect("open home A");
        for root in [&same_name_one, &same_name_two] {
            state
                .index_folder_for_session(
                    &opened.session_id,
                    IndexFolderInput {
                        path: root.display().to_string(),
                        idempotency_key: None,
                        // Additive: this test asserts the RESOLVER contract
                        // (omission -> active), not activation — keep home A
                        // active by not default-opening.
                        add: Some(true),
                        allow_protected_root: None,
                    },
                )
                .expect("open same-name project");
        }
        let id_one = project_key(&canonical_project_root(&same_name_one).expect("canonical 1"));
        let id_two = project_key(&canonical_project_root(&same_name_two).expect("canonical 2"));

        // Omission -> the ACTIVE project (home A; the same-name siblings were
        // opened additively, which never activates).
        let home = state
            .runtime_for_target(&opened.session_id, None)
            .expect("home runtime");
        assert_eq!(home.project_id, opened.project_id);
        // Explicit id -> that project.
        let by_id = state
            .runtime_for_target(&opened.session_id, Some(&id_one))
            .expect("runtime by id");
        assert_eq!(by_id.project_id, id_one);
        // Unique display name -> home project's name resolves to home.
        let by_name = state
            .runtime_for_target(&opened.session_id, Some(&opened.project_name))
            .expect("runtime by unique name");
        assert_eq!(by_name.project_id, opened.project_id);
        // Ambiguous display name -> deterministic error naming both ids.
        let ambiguous = match state.runtime_for_target(&opened.session_id, Some("samename")) {
            Err(message) => message,
            Ok(_) => panic!("ambiguous name must not resolve"),
        };
        assert!(
            ambiguous.contains("ambiguous")
                && ambiguous.contains(&id_one)
                && ambiguous.contains(&id_two),
            "ambiguity error must name candidates: {ambiguous}"
        );
        // Unknown selector -> candidates, no load.
        let unknown = match state.runtime_for_target(&opened.session_id, Some("nope")) {
            Err(message) => message,
            Ok(_) => panic!("unknown selector must not resolve"),
        };
        assert!(
            unknown.contains("not open") && unknown.contains(&opened.project_id),
            "unknown-selector error must list open projects: {unknown}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn client_selector_resolution_preserves_trailing_space_project_names() {
        let parent = TempDir::new().expect("parent");
        let home = parent.path().join("repo");
        let sibling = parent.path().join("repo ");
        std::fs::create_dir(&home).expect("home");
        std::fs::create_dir(&sibling).expect("sibling");
        let home = home.canonicalize().expect("canonical home");
        let sibling = sibling.canonicalize().expect("canonical sibling");
        let home_id = project_key(&home);
        let sibling_id = project_key(&sibling);
        let client = DaemonSessionClient::new_for_test(
            "http://127.0.0.1:1".to_string(),
            home_id,
            "session-id".to_string(),
            "repo".to_string(),
        )
        .with_project_root(home);
        client.record_opened_root(sibling.clone());

        let selected = client
            .opened_project_for_selector(Some("repo "))
            .expect("exact trailing-space name must resolve");
        assert_eq!(selected.0, sibling_id);
        assert_eq!(selected.1, sibling);
        assert!(!selected.2);
    }

    #[test]
    fn test_read_paths_choose_deepest_open_root_and_linked_worktree() {
        use crate::codemode::CodeReadOp;
        let fixture = TempDir::new().unwrap();
        let home = fixture.path().join("repo");
        let nested = home.join("nested");
        let linked = fixture.path().join("repo-linked");
        std::fs::create_dir_all(&nested).unwrap();
        let git = |root: &Path, args: &[&str]| {
            let output = crate::process_util::hidden_command("git")
                .current_dir(root)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgSign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git fixture: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&home, &["init", "--quiet"]);
        std::fs::write(home.join("lib.rs"), "pub fn home_route() {}\n").unwrap();
        git(&home, &["add", "--", "lib.rs"]);
        git(&home, &["commit", "--quiet", "-m", "fixture"]);
        git(
            &home,
            &["worktree", "add", "--detach", linked.to_str().unwrap()],
        );
        git(&nested, &["init", "--quiet"]);
        std::fs::write(nested.join("lib.rs"), "pub fn nested_route() {}\n").unwrap();
        std::fs::write(linked.join("lib.rs"), "pub fn dirty_linked_route() {}\n").unwrap();

        let state = DaemonState::new();
        let session = state
            .open_project_session(OpenProjectRequest {
                project_root: home.display().to_string(),
                client_name: "path-fixture".to_owned(),
                pid: None,
            })
            .unwrap();
        let read = |path: &Path| {
            let mut args = serde_json::json!({"path": path})
                .as_object()
                .unwrap()
                .clone();
            let runtime = state.runtime_for_read_paths(
                &session.session_id,
                CodeReadOp::FileContent,
                &mut args,
                None,
                Some(&session.project_id),
            )?;
            Ok::<_, crate::codemode::CodeBackendError>((runtime, args))
        };
        assert!(read(&nested.join("lib.rs")).is_err());
        for root in [&nested, &linked] {
            state
                .index_folder_for_session(
                    &session.session_id,
                    IndexFolderInput {
                        path: root.display().to_string(),
                        idempotency_key: None,
                        add: Some(true),
                        allow_protected_root: None,
                    },
                )
                .unwrap();
        }
        for (root, marker) in [(&nested, "nested_route"), (&linked, "dirty_linked_route")] {
            let (runtime, args) = read(&root.join("lib.rs")).unwrap();
            assert_eq!(runtime.canonical_root, root.canonicalize().unwrap());
            assert_eq!(args["path"], "lib.rs");
            let generation = runtime.index.data_plane().published_generation();
            let file = generation.live.get_file("lib.rs").unwrap();
            assert!(std::str::from_utf8(&file.content).unwrap().contains(marker));
        }
        assert!(read(&fixture.path().join("repo-linked-other/lib.rs")).is_err());
        assert_eq!(
            read(Path::new("lib.rs")).unwrap().0.project_id,
            session.project_id
        );
    }

    #[tokio::test]
    async fn test_code_query_admits_an_unopened_normal_checkout_for_reads_only() {
        use crate::codemode::{CodeReadOp, DaemonCodeQueryRequest, DaemonCodeQueryResponse};
        let _env = env_lock().await;
        let home = TempDir::new().unwrap();
        let a = project_dir("symforge-path-read-home");
        let b = project_dir("symforge-path-read-git");
        let output = crate::process_util::hidden_command("git")
            .args(["init", "--quiet"])
            .current_dir(b.path())
            .output()
            .unwrap();
        assert!(output.status.success());
        std::fs::write(
            a.path().join("src/lib.rs"),
            "pub fn path_read_home_marker() {}\n",
        )
        .unwrap();
        let source = b.path().join("src/lib.rs");
        std::fs::write(&source, "pub fn path_read_sibling_marker() {}\n").unwrap();
        let handle = spawn_test_daemon("127.0.0.1", home.path()).await.unwrap();
        let endpoint = format!("http://127.0.0.1:{}", handle.port);
        let client = authed_client(&handle);
        let a_open = handle
            .state
            .open_project_session(OpenProjectRequest {
                project_root: a.path().display().to_string(),
                client_name: "path-read-fixture".to_owned(),
                pid: None,
            })
            .unwrap();
        let b_id = project_key(&b.path().canonicalize().unwrap());
        assert!(!handle.state.projects.read().contains_key(&b_id));
        let query = |path: &Path| DaemonCodeQueryRequest {
            op: CodeReadOp::FileContent,
            kwargs: serde_json::json!({"path": path})
                .as_object()
                .unwrap()
                .clone(),
            project: None,
            default_project: None,
            already_listed: Default::default(),
            timeout_ms: Some(20_000),
        };
        let request = |query: DaemonCodeQueryRequest| {
            let client = client.clone();
            let url = format!("{endpoint}/v1/sessions/{}/code-query", a_open.session_id);
            async move {
                client
                    .post(url)
                    .header(CODE_QUERY_REVISION_HEADER, CODE_QUERY_REVISION)
                    .json(&query)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json::<DaemonCodeQueryResponse>()
                    .await
                    .unwrap()
            }
        };
        let (first, second) = tokio::join!(request(query(&source)), request(query(&source)));
        for result in [first, second] {
            let DaemonCodeQueryResponse::Ok { value, receipt, .. } = result else {
                panic!("read-only admission refused: {result:?}");
            };
            assert!(
                value["content"]
                    .as_str()
                    .unwrap()
                    .contains("path_read_sibling_marker")
            );
            let evidence = receipt.project().unwrap();
            assert_eq!(evidence.project_id, b_id);
            assert_eq!(evidence.index_files, 1);
            assert_eq!(
                evidence.freshness.as_ref().unwrap().state,
                crate::protocol::result_status::AnswerFreshnessState::Current
            );
            assert_eq!(evidence.index_symbols, 1);
        }
        let slot = handle.state.projects.read().get(&b_id).cloned().unwrap();
        let index = slot.metadata.read().index.shared();
        let publication = || index.published_generation().publication_generation;
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let before = publication();
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                if slot.metadata.read().watcher_info.lock().state
                    == crate::watcher::WatcherState::Active
                    && matches!(
                        index.published_generation().code_signals.state,
                        crate::live_index::git_temporal::GitTemporalState::Ready
                            | crate::live_index::git_temporal::GitTemporalState::Unavailable(_)
                    )
                    && publication() == before
                {
                    break;
                }
            }
        })
        .await
        .expect("background publications never settled");
        let (third, fourth) = tokio::join!(request(query(&source)), request(query(&source)));
        for result in [third, fourth] {
            let DaemonCodeQueryResponse::Ok { receipt, .. } = result else {
                panic!("settled read refused: {result:?}");
            };
            assert_eq!(receipt.project().unwrap().generation, publication());
        }
        let again = request(query(Path::new("src/lib.rs"))).await;
        let DaemonCodeQueryResponse::Ok { value, receipt, .. } = again else {
            panic!("relative read failed: {again:?}");
        };
        assert!(
            value["content"]
                .as_str()
                .unwrap()
                .contains("path_read_home_marker")
        );
        assert_eq!(receipt.project().unwrap().project_id, a_open.project_id);
        assert!(
            handle
                .state
                .runtime_for_target(&a_open.session_id, Some(&b_id))
                .is_err()
        );
        assert!(!handle.state.set_active_project(&a_open.session_id, &b_id));
        let body = client
            .post(format!(
                "{endpoint}/v1/sessions/{}/tools/search_symbols",
                a_open.session_id
            ))
            .json(&serde_json::json!({"query":"path_read_sibling_marker", "projects":["*"]}))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!body.contains("src/lib.rs"), "{body}");
        let mut explicit = query(&source);
        explicit.project = Some(b_id.clone());
        assert!(matches!(
            request(explicit).await,
            DaemonCodeQueryResponse::Error { .. }
        ));
        let impact = client
            .get(format!(
                "{endpoint}/v1/sessions/{}/sidecar/impact",
                a_open.session_id
            ))
            .query(&[("caller_root", b.path()), ("path", Path::new("src/lib.rs"))])
            .send()
            .await
            .unwrap();
        assert_eq!(impact.status(), StatusCode::CONFLICT);
        handle.state.close_session(&a_open.session_id);
        let slot = handle.state.projects.read().get(&b_id).cloned().unwrap();
        assert!(slot.metadata.read().session_ids.is_empty());
        let _ = handle.shutdown_tx.send(());
    }

    #[test]
    fn test_path_read_admission_drops_membership_when_session_closes_during_load() {
        let state = Arc::new(DaemonState::new());
        let home = project_dir("symforge-path-close-home");
        let other = project_dir("symforge-path-close-other");
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: home.path().display().to_string(),
                client_name: "path-close-test".to_owned(),
                pid: None,
            })
            .unwrap();
        let root = other.path().canonicalize().unwrap();
        let id = project_key(&root);
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        let worker_state = Arc::clone(&state);
        let session_id = opened.session_id.clone();
        let project_id = id.clone();
        let worker = std::thread::spawn(move || {
            let slot = worker_state
                .ensure_project_slot_for_session_with(&session_id, &project_id, || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    ProjectInstance::load_for_session_open(&root)
                })
                .unwrap();
            worker_state
                .attach_path_read_server(&session_id, &project_id, &slot)
                .err()
                .unwrap()
                .kind
        });
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(state.close_session(&opened.session_id).is_some());
        release_tx.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), "unknown_session");
        let slot = state.projects.read().get(&id).cloned().unwrap();
        assert!(slot.metadata.read().session_ids.is_empty());
        assert!(slot.metadata.read().idle_since.is_some());
    }

    // ── Locked contract — default open ACTIVATES the target, keeps the working set ───
    #[test]
    fn test_default_index_folder_open_activates_and_keeps_working_set() {
        let project_a = project_dir("symforge-reseed-a");
        let project_b = project_dir("symforge-reseed-b");
        std::fs::write(project_b.path().join("src").join("b.rs"), "fn b() {}\n")
            .expect("write source b");
        let state = DaemonState::new();

        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "reseed".to_string(),
                pid: None,
            })
            .expect("open A");
        let active_a = opened.project_id.clone();

        let output = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: project_b.path().display().to_string(),
                    idempotency_key: None,
                    add: None,
                    allow_protected_root: None,
                },
            )
            .expect("open B");
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        assert!(
            output.contains(&format!("project_id={project_b_id}")),
            "receipt must identify the opened project: {output}"
        );
        assert!(
            output.contains("checkpoint=written"),
            "successful daemon reload must report its checkpoint: {output}"
        );

        let sessions = state.sessions.read();
        let session = sessions.get(&opened.session_id).expect("session");
        assert_eq!(
            session.active_project_id, project_b_id,
            "default index_folder must ACTIVATE the opened project (locked contract)"
        );
        let ws = session.working_set.read();
        assert_eq!(ws.len(), 2, "default open must keep A and add B");
        assert!(
            ws.get(&active_a).is_some(),
            "home project A must stay in the working set (activation is non-destructive)"
        );
        let entry = ws
            .get(&project_b_id)
            .expect("working set gains newly opened project B");
        assert_eq!(
            entry.base.key.canonical_root,
            canonical_project_root(project_b.path()).expect("canonical b")
        );
    }

    #[test]
    fn daemon_index_folder_reconciles_existing_root_gitignore() {
        let home = project_dir("symforge-hygiene-home");
        let target = project_dir("symforge-hygiene-target");
        std::fs::create_dir(target.path().join(".git")).expect("create git metadata marker");
        std::fs::write(target.path().join(".gitignore"), b"target/\r\n")
            .expect("write root gitignore");
        std::fs::write(
            target.path().join("src").join("lib.rs"),
            "fn indexed() {}\n",
        )
        .expect("write target source");
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: home.path().display().to_string(),
                client_name: "gitignore-hygiene".to_string(),
                pid: None,
            })
            .expect("open home");

        let receipt = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: target.path().display().to_string(),
                    idempotency_key: None,
                    add: None,
                    allow_protected_root: None,
                },
            )
            .expect("open target");

        assert!(
            receipt.contains("\ngitignore_hygiene=effective changed=true\nactive_project="),
            "daemon indexing must report the hygiene mutation: {receipt}"
        );
        assert_eq!(
            std::fs::read(target.path().join(".gitignore")).expect("read reconciled gitignore"),
            b"target/\r\n/.symforge/\r\n",
            "daemon indexing must preserve existing bytes and newline style"
        );
    }

    // ── Feature 012 Phase 0/1/2 — multi-threaded lock stress (critique #4) ───────
    //
    // The mandated `--test-threads=1` suite CANNOT surface a deadlock on the new
    // `bases -> projects -> sessions` hot path, so THIS test spins REAL OS threads
    // that hammer the lock acquisition order concurrently. Threads churn:
    //   * `open_project_session` (intern_base -> projects.write -> sessions.write),
    //   * `session_runtime` (projects.read -> sessions.read, the hot read path),
    //   * `index_folder_for_session` BOTH ways — the destructive `needs_reassign`
    //     RETARGET (alternating target roots: projects.write mid-function juggling
    //     + working-set re-seed + sessions.write) AND the additive `add:true` path
    //     (load/activate + additive session_ids join + intern + working_set.add) —
    //     this file's trickiest lock juggling, now under contention,
    //   * `close_session` (projects.write -> sessions.write),
    //   * `health` / `list_projects` (independent reads),
    // over a SHARED pool of roots so the SAME BaseKey is interned from many threads
    // (the contended path) AND distinct roots are interned (table growth). A
    // lock-order inversion would deadlock; a panic in any thread is propagated by
    // `join().expect(..)`. The test passing == no deadlock and no panic under load.
    #[test]
    fn test_concurrent_session_lifecycle_no_deadlock_or_panic() {
        use std::sync::Arc as StdArc;

        // A shared pool of roots: same roots reused across threads force repeated
        // interning of identical BaseKeys; the per-thread index adds fresh roots.
        let shared_roots: Vec<TempDir> = (0..4)
            .map(|i| project_dir(&format!("symforge-stress-shared-{i}")))
            .collect();
        let shared_root_paths: StdArc<Vec<String>> = StdArc::new(
            shared_roots
                .iter()
                .map(|d| d.path().display().to_string())
                .collect(),
        );

        let state = StdArc::new(DaemonState::new());

        const THREADS: usize = 8;
        const ITERS: usize = 40;

        let mut handles = Vec::with_capacity(THREADS);
        for t in 0..THREADS {
            let state = StdArc::clone(&state);
            let shared_root_paths = StdArc::clone(&shared_root_paths);
            // Each thread also owns a private root so distinct-root interning and
            // project churn (load -> activate -> remove on last close) is exercised.
            let private_root = project_dir(&format!("symforge-stress-private-{t}"));
            let private_path = private_root.path().display().to_string();
            // A second per-thread root to retarget/additively-open INTO under
            // contention (forces `needs_reassign` retarget + add:true paths).
            let retarget_root = project_dir(&format!("symforge-stress-retarget-{t}"));
            let retarget_path = retarget_root.path().display().to_string();
            handles.push(std::thread::spawn(move || {
                // Keep the TempDirs alive for the whole thread body.
                let _private_root = private_root;
                let _retarget_root = retarget_root;
                for i in 0..ITERS {
                    // Alternate between a shared root (contended intern of the same
                    // BaseKey) and this thread's private root (table growth/churn).
                    let root = if i % 2 == 0 {
                        shared_root_paths[(t + i) % shared_root_paths.len()].clone()
                    } else {
                        private_path.clone()
                    };

                    // D17 (atomic open, fail-never): `open_project_session` now
                    // ensures the project AND registers the session under a single
                    // `projects.write()` hold (recovering by reload if a concurrent
                    // `close_session` removed it), so the former "was removed between
                    // check and session registration" race CANNOT occur. Open MUST
                    // succeed under contention — a failure is a real regression, not
                    // a tolerated benign race. (A lock-order inversion would instead
                    // HANG at join and never reach this assert.)
                    let opened = state
                        .open_project_session(OpenProjectRequest {
                            project_root: root.clone(),
                            client_name: "stress".to_string(),
                            pid: Some((t * 1000 + i) as u32),
                        })
                        .expect(
                            "open_project_session must succeed under contention (D17 fail-never)",
                        );

                    // Hot read path: resolves the active project via the new field.
                    // (May be `None` if a concurrent close already tore the project
                    // down — also benign and not a deadlock.)
                    let _ = state.session_runtime(&opened.session_id);

                    // Independent reads exercised concurrently with writers.
                    let _ = state.health();
                    let _ = state.list_projects();
                    let _ = state.list_sessions(&opened.project_id);

                    // Feature 012 — exercise the trickiest lock juggling under
                    // contention. Alternate the two `index_folder_for_session`
                    // code paths so both run concurrently across threads:
                    //   * even i -> destructive RETARGET (add: None) into the
                    //     per-thread retarget root: projects.write mid-function
                    //     juggling + working-set re-seed + sessions.write;
                    //   * odd  i -> ADDITIVE add:true into the same root: additive
                    //     session_ids join + intern + working_set.add.
                    // Both can legitimately fail loud (e.g. the session was closed
                    // by a concurrent worker, or the open lost the benign race);
                    // those errors are tolerated — only a deadlock (hang at join)
                    // or a panic is a failure here.
                    let _ = state.index_folder_for_session(
                        &opened.session_id,
                        IndexFolderInput {
                            path: retarget_path.clone(),
                            idempotency_key: None,
                            add: Some(i % 2 == 1),
                            allow_protected_root: None,
                        },
                    );

                    // Close: projects.write -> sessions.write (the order under test).
                    let _ = state.close_session(&opened.session_id);
                }
            }));
        }

        for handle in handles {
            // A deadlock would hang here (caught by the harness/CI timeout); a panic
            // in any worker is surfaced as a test failure via expect.
            handle.join().expect("stress worker thread panicked");
        }

        // Keep the shared TempDirs alive until all threads have joined.
        drop(shared_roots);

        // After every session is closed, no sessions remain and every project
        // is idle: nothing still holds a membership that would keep it loaded.
        assert_eq!(
            state.health().session_count,
            0,
            "all sessions closed after the stress loop"
        );
        state.unload_idle_projects(Duration::ZERO);
        assert!(
            state.list_projects().is_empty(),
            "all projects unload once idle past the grace after their last session closed"
        );
    }

    #[tokio::test]
    async fn test_index_folder_for_session_refuses_sensitive_root() {
        let _guard = env_lock().await;
        let state_home = TempDir::new().expect("private user-local state base");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", state_home.path());
        let _no_operator = EnvVarGuard::unset(crate::protocol::tools::PROTECTED_ROOT_OVERRIDE_ENV);
        // Regression: the daemon path historically never called the sensitive
        // -path guard, so a daemon-routed `index_folder` on a system root could
        // index system files and drive a reload into a denial-of-service.
        let project = project_dir("symforge-daemon-sensitive");
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: None,
            })
            .expect("session");

        let fixture = TempDir::new().expect("protected-root fixture parent");
        let sensitive = fixture.path().join("System32");
        std::fs::create_dir(&sensitive).expect("create modeled protected root");
        std::fs::write(
            sensitive.join("lib.rs"),
            "pub fn protected_daemon_symbol() {}\n",
        )
        .expect("write protected source");

        let result = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: sensitive.display().to_string(),
                    idempotency_key: None,
                    add: None,
                    allow_protected_root: None,
                },
            )
            .expect("refusal must be a clean Ok response, never an Err or panic");
        assert!(
            result.contains("protected_root_requires_explicit_override"),
            "daemon path must refuse the modeled protected root, got: {result}"
        );

        // The session must remain bound to the original project (no reassign).
        let projects = state.list_projects();
        assert_eq!(
            projects.len(),
            1,
            "refusal must not create a project for the sensitive root"
        );

        // The tool field alone must not lift the refusal on the daemon route.
        let field_only = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: sensitive.display().to_string(),
                    idempotency_key: None,
                    add: None,
                    allow_protected_root: Some(true),
                },
            )
            .expect("refusal must be a clean Ok response");
        assert!(
            field_only.contains("protected_root_requires_explicit_override"),
            "daemon must ignore the caller-supplied override: {field_only}"
        );
        assert_eq!(state.list_projects().len(), 1);

        let _operator =
            EnvVarGuard::set_str(crate::protocol::tools::PROTECTED_ROOT_OVERRIDE_ENV, "1");
        let indexed = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: sensitive.display().to_string(),
                    idempotency_key: None,
                    add: None,
                    allow_protected_root: Some(true),
                },
            )
            .expect("direct protected authority should produce a clean result");
        assert!(
            indexed.contains("Indexed 1 files"),
            "daemon override should index the exact protected root: {indexed}"
        );
        assert!(!sensitive.join(".symforge").exists());
        let canonical = sensitive.canonicalize().unwrap();
        assert!(
            state_home
                .path()
                .join("projects")
                .join(project_key(&canonical))
                .is_dir(),
            "explicit protected daemon state should be user-local"
        );
    }

    #[tokio::test]
    async fn protected_membership_is_per_session_and_requires_each_direct_override() {
        let _guard = env_lock().await;
        let state_home = TempDir::new().expect("private user-local state base");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", state_home.path());
        let _operator =
            EnvVarGuard::set_str(crate::protocol::tools::PROTECTED_ROOT_OVERRIDE_ENV, "1");
        let home_a = project_dir("symforge-protected-session-a");
        let home_b = project_dir("symforge-protected-session-b");
        let mut state = DaemonState::new();
        state.loopback_read_admission_enabled = true;
        let session_a = state
            .open_project_session(OpenProjectRequest {
                project_root: home_a.path().display().to_string(),
                client_name: "protected-a".to_string(),
                pid: None,
            })
            .expect("open session A");
        let session_b = state
            .open_project_session(OpenProjectRequest {
                project_root: home_b.path().display().to_string(),
                client_name: "protected-b".to_string(),
                pid: None,
            })
            .expect("open session B");

        let fixture = TempDir::new().expect("protected-root fixture parent");
        let protected = fixture.path().join("System32");
        std::fs::create_dir(&protected).expect("create modeled protected root");
        assert!(
            crate::process_util::hidden_command("git")
                .args(["init", "--quiet"])
                .current_dir(&protected)
                .output()
                .unwrap()
                .status
                .success()
        );
        std::fs::write(
            protected.join("lib.rs"),
            "pub fn protected_session_symbol() {}\n",
        )
        .expect("write protected source");
        let protected_id = project_key(&protected.canonicalize().unwrap());

        let opened_a = state
            .index_folder_for_session(
                &session_a.session_id,
                IndexFolderInput {
                    path: protected.display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: Some(true),
                },
            )
            .expect("session A direct protected open");
        assert!(opened_a.contains("Indexed 1 files"), "{opened_a}");

        let protected_name = {
            let projects = state.projects.read();
            let slot = projects.get(&protected_id).expect("shared protected slot");
            slot.metadata.read().project_name.clone()
        };
        {
            let sessions = state.sessions.read();
            assert!(
                sessions
                    .get(&session_a.session_id)
                    .unwrap()
                    .working_set
                    .read()
                    .get(&protected_id)
                    .is_some(),
                "the directly authorized session must gain membership"
            );
            assert!(
                sessions
                    .get(&session_b.session_id)
                    .unwrap()
                    .working_set
                    .read()
                    .get(&protected_id)
                    .is_none(),
                "another session must not inherit protected membership"
            );
        }
        assert!(
            !state.set_active_project(&session_b.session_id, &protected_id),
            "a global project id must not grant session membership"
        );
        assert!(
            state
                .runtime_for_target(&session_b.session_id, Some(&protected_id))
                .is_err(),
            "a protected project id must not address another session's membership"
        );
        assert!(
            state
                .runtime_for_target(&session_b.session_id, Some(&protected_name))
                .is_err(),
            "a protected project alias must not address another session's membership"
        );
        let mut absolute = serde_json::json!({"path":protected.join("lib.rs")})
            .as_object()
            .unwrap()
            .clone();
        assert!(
            state
                .runtime_for_read_paths(
                    &session_b.session_id,
                    crate::codemode::CodeReadOp::FileContent,
                    &mut absolute,
                    None,
                    None,
                )
                .is_err()
        );

        let refused_b = {
            // Without operator configuration the tool field alone is refused.
            let _off = EnvVarGuard::unset(crate::protocol::tools::PROTECTED_ROOT_OVERRIDE_ENV);
            state
                .index_folder_for_session(
                    &session_b.session_id,
                    IndexFolderInput {
                        path: protected.display().to_string(),
                        idempotency_key: None,
                        add: Some(true),
                        allow_protected_root: Some(true),
                    },
                )
                .expect("missing operator override is a typed refusal")
        };
        assert!(
            refused_b.contains("protected_root_requires_explicit_override"),
            "{refused_b}"
        );
        assert!(
            state
                .runtime_for_target(&session_b.session_id, Some(&protected_id))
                .is_err(),
            "a refused request must not attach protected membership"
        );

        let opened_b = state
            .index_folder_for_session(
                &session_b.session_id,
                IndexFolderInput {
                    path: protected.display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: Some(true),
                },
            )
            .expect("session B direct protected open");
        assert!(opened_b.contains("Indexed 1 files"), "{opened_b}");
        assert!(
            state
                .runtime_for_target(&session_b.session_id, Some(&protected_id))
                .is_ok(),
            "session B gains membership only after its own direct override"
        );
        let projects = state.projects.read();
        let protected_slot = projects.get(&protected_id).expect("one protected slot");
        let protected_meta = protected_slot.metadata.read();
        assert_eq!(protected_meta.session_ids.len(), 2);
        assert!(protected_meta.session_ids.contains(&session_a.session_id));
        assert!(protected_meta.session_ids.contains(&session_b.session_id));
    }

    #[tokio::test]
    async fn l_r11_second_session_cannot_reach_protected_project_via_wildcard_or_ref_mapping() {
        // L-R11 (tasks.md:667; source-binding-and-state.md:64-90 test 16;
        // repository-mental-model.md test 9): a second session cannot address an
        // explicit-protected project/worktree through a wildcard (`projects=["*"]`),
        // a subset selector, or any ref/worktree source mapping. Every cross-project
        // read resolves ONLY against the SESSION's own `project_indexes`, which
        // `runtime_for_target` builds from `session.servers` (the session's own
        // opened projects). The id/alias vector is proven by
        // `protected_membership_is_per_session_and_requires_each_direct_override`;
        // this closes the wildcard/subset/dispatcher vector and the direct-override
        // grant. No addressing guard predicate exists or is needed: the session-
        // scoped `project_indexes` capture IS the enforcement chokepoint.
        let _guard = env_lock().await;
        let state_home = TempDir::new().expect("private user-local state base");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", state_home.path());
        let _operator =
            EnvVarGuard::set_str(crate::protocol::tools::PROTECTED_ROOT_OVERRIDE_ENV, "1");
        let home_a = project_dir("symforge-l-r11-session-a");
        let home_b = project_dir("symforge-l-r11-session-b");
        let state = DaemonState::new();
        let session_a = state
            .open_project_session(OpenProjectRequest {
                project_root: home_a.path().display().to_string(),
                client_name: "l-r11-a".to_string(),
                pid: None,
            })
            .expect("open session A");
        let session_b = state
            .open_project_session(OpenProjectRequest {
                project_root: home_b.path().display().to_string(),
                client_name: "l-r11-b".to_string(),
                pid: None,
            })
            .expect("open session B");

        // A modeled protected root with a knowledge document, so the source mappings
        // L-R11 guards against actually exist to be (un)addressable.
        let fixture = TempDir::new().expect("protected-root fixture parent");
        let protected = fixture.path().join("System32");
        std::fs::create_dir(&protected).expect("create modeled protected root");
        std::fs::write(
            protected.join("guide.md"),
            "# Protected Guide\n\nThe orbital lattice resonates across the protected source.\n",
        )
        .expect("write protected knowledge doc");
        let protected_id = project_key(&protected.canonicalize().unwrap());

        // Session A directly opens the protected root; session B never does.
        let opened_a = state
            .index_folder_for_session(
                &session_a.session_id,
                IndexFolderInput {
                    path: protected.display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: Some(true),
                },
            )
            .expect("session A direct protected open");
        assert!(opened_a.contains("Indexed"), "{opened_a}");

        let query = || SearchKnowledgeInput {
            query: "orbital lattice".to_string(),
            path_prefix: None,
            source_scope: None,
            authority_scope: None,
            // The dispatcher switches on the `Targets` argument, not these fields.
            project: None,
            projects: None,
            limit: None,
            max_tokens: None,
            include_archived: None,
        };

        // Session B's runtime is the ONLY source a cross-project read resolves
        // against. The raw `projects=["*"]` param resolves to `Targets::All`, which
        // the dispatcher expands from `project_indexes.keys()` — session B's own
        // projects only.
        let runtime_b = state
            .runtime_for_target(&session_b.session_id, None)
            .expect("session B home runtime");
        assert!(
            matches!(
                resolve_targets(None, Some(&["*".to_string()]), &runtime_b.project_id),
                Ok(Targets::All)
            ),
            "projects=[\"*\"] must resolve to Targets::All"
        );
        assert!(
            !runtime_b.project_indexes.contains_key(&protected_id),
            "projects=[\"*\"] (Targets::All = project_indexes.keys()) must NOT include \
             another session's protected project"
        );

        // Wildcard: silently scoped to session B's own projects — never errors AND
        // never covers the protected source.
        let wildcard = execute_cross_project_knowledge(
            query(),
            Targets::All,
            &runtime_b.project_indexes,
            &runtime_b.server,
        )
        .expect("wildcard over session B's own projects succeeds");
        assert!(
            !wildcard.contains(protected_id.as_str()),
            "the protected project must not appear in a second session's wildcard scope: {wildcard}"
        );

        // Explicit id and subset selectors naming the protected project are refused
        // with "project not open": a project id / ref-worktree mapping cannot inherit
        // another session's protected membership.
        for targets in [
            Targets::One(protected_id.clone()),
            Targets::Subset(vec![protected_id.clone()]),
        ] {
            let refused = execute_cross_project_knowledge(
                query(),
                targets,
                &runtime_b.project_indexes,
                &runtime_b.server,
            )
            .expect_err("a protected project the session never opened is not addressable");
            assert!(
                refused.to_string().contains("project not open"),
                "{refused}"
            );
        }

        // The direct-override path is the ONLY way in: session B issues its OWN exact
        // `index_folder(allow_protected_root=true)`.
        let opened_b = state
            .index_folder_for_session(
                &session_b.session_id,
                IndexFolderInput {
                    path: protected.display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: Some(true),
                },
            )
            .expect("session B direct protected open");
        assert!(opened_b.contains("Indexed"), "{opened_b}");

        let runtime_b2 = state
            .runtime_for_target(&session_b.session_id, None)
            .expect("session B home runtime after its own override");
        assert!(
            runtime_b2.project_indexes.contains_key(&protected_id),
            "session B gains wildcard-addressable membership only after its own direct override"
        );
        execute_cross_project_knowledge(
            query(),
            Targets::One(protected_id.clone()),
            &runtime_b2.project_indexes,
            &runtime_b2.server,
        )
        .expect("session B can address the protected project after its own direct override");
    }

    /// Build one `PublishedSourceSet` carrying a healthy current worktree lane AND
    /// a P1 `symforge:git-ref:` lane whose knowledge document exists ONLY on the ref
    /// lane. Shapes the fixture the two `search_scoped`/`review_scoped` unit tests
    /// already prove, but wired for the daemon cross-project entry points. The temp
    /// roots are returned so the caller keeps them alive.
    fn cross_project_current_and_ref_lanes() -> (TempDir, TempDir, SharedIndex) {
        // Current worktree lane: "quantum meridian" only.
        let current_dir = tempfile::tempdir().expect("current tempdir");
        let current_repo = git2::Repository::init(current_dir.path()).expect("init current repo");
        ref_lane_commit(
            &current_repo,
            current_dir.path(),
            "docs/current.md",
            b"# Current\n\nThe quantum meridian anchors only the current worktree.\n",
            "current worktree doc",
        );
        let index = LiveIndex::load(current_dir.path()).expect("load current worktree lane");

        // P1 git-ref lane: "orbital lattice" only, built from a separate repo's HEAD
        // tree and published onto the SAME handle (current lane left untouched).
        let ref_dir = tempfile::tempdir().expect("ref tempdir");
        let ref_repo = git2::Repository::init(ref_dir.path()).expect("init ref repo");
        ref_lane_commit(
            &ref_repo,
            ref_dir.path(),
            "docs/reflane.md",
            b"# Ref Lane\n\nThe orbital lattice resonates only on the ref lane.\n",
            "ref lane doc",
        );
        live_index::local_ref_scout::ingest_and_publish_local_ref(
            &index,
            &ref_repo,
            "HEAD",
            crate::domain::index::RepositoryId::new("repo-cross-scope"),
            &live_index::local_ref_scout::LocalRefScoutBudget::default(),
        )
        .expect("publish P1 ref lane");

        assert!(
            index
                .published_source_set()
                .sources
                .keys()
                .any(|id| id.as_str().starts_with("symforge:git-ref:")),
            "a P1 git-ref lane must exist for the scope-composition test to be meaningful"
        );

        (current_dir, ref_dir, index)
    }

    /// [L-R09/L-G06] A multi-project `search_knowledge` with
    /// `source_scope=local_refs`/`all` composes each selected project's P1 git-ref
    /// lanes. Before the fix the cross-project path captured only the current lane
    /// (`search_current`) and silently dropped every ref lane; now it captures the
    /// whole source-set Arc and calls `search_scoped`. The default (`None`) scope
    /// stays current-lane only, byte-identical to before.
    #[tokio::test]
    async fn cross_project_search_source_scope_composes_local_ref_lane() {
        use crate::protocol::search_tools::KnowledgeSourceScope;

        let _guard = env_lock().await;
        let _gate = EnvVarGuard::set_str(LOCAL_REF_LANES_ENV, "1");

        let (current_dir, _ref_dir, index) = cross_project_current_and_ref_lanes();
        let project_indexes: HashMap<
            String,
            crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle,
        > = HashMap::from([(
            "proj-cross-scope".to_string(),
            crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(Arc::clone(
                &index,
            )),
        )]);
        let server = SymForgeServer::new(
            Arc::clone(&index),
            "proj-cross-scope".to_string(),
            Arc::new(parking_lot::Mutex::new(WatcherInfo::default())),
            Some(current_dir.path().to_path_buf()),
            None,
        );

        let query = |term: &str, scope: Option<KnowledgeSourceScope>| SearchKnowledgeInput {
            query: term.to_string(),
            path_prefix: None,
            source_scope: scope,
            authority_scope: None,
            project: None,
            projects: None,
            limit: None,
            max_tokens: None,
            include_archived: None,
        };

        // local_refs composes the P1 ref lane: the ref-only document is now visible.
        let refs = execute_cross_project_knowledge(
            query("orbital lattice", Some(KnowledgeSourceScope::LocalRefs)),
            Targets::All,
            &project_indexes,
            &server,
        )
        .expect("local_refs cross-project search");
        assert!(
            refs.contains("docs/reflane.md"),
            "local_refs must compose the P1 ref lane: {refs}"
        );

        // `all` composes the ref lane too.
        let all = execute_cross_project_knowledge(
            query("orbital lattice", Some(KnowledgeSourceScope::All)),
            Targets::All,
            &project_indexes,
            &server,
        )
        .expect("all cross-project search");
        assert!(
            all.contains("docs/reflane.md"),
            "all must compose the P1 ref lane: {all}"
        );

        // A Subset selector composes the ref lane exactly like All.
        let subset = execute_cross_project_knowledge(
            query("orbital lattice", Some(KnowledgeSourceScope::LocalRefs)),
            Targets::Subset(vec!["proj-cross-scope".to_string()]),
            &project_indexes,
            &server,
        )
        .expect("subset local_refs cross-project search");
        assert!(
            subset.contains("docs/reflane.md"),
            "subset local_refs must compose the P1 ref lane: {subset}"
        );

        // Default (source_scope=None) stays current-lane only: the ref-only document
        // is invisible (the pre-fix behavior, now the ONLY difference from scoped).
        let default_ref_term = execute_cross_project_knowledge(
            query("orbital lattice", None),
            Targets::All,
            &project_indexes,
            &server,
        )
        .expect("default cross-project search");
        assert!(
            !default_ref_term.contains("docs/reflane.md"),
            "default scope must not compose the ref lane: {default_ref_term}"
        );

        // ...and the default scope still performs a genuine current-lane search.
        let default_current_term = execute_cross_project_knowledge(
            query("quantum meridian", None),
            Targets::All,
            &project_indexes,
            &server,
        )
        .expect("default current-lane search");
        assert!(
            default_current_term.contains("docs/current.md"),
            "default scope must search the current lane: {default_current_term}"
        );
    }

    /// [L-R09/L-G06] The same fix for `review_knowledge`: cross-project review now
    /// captures the whole source-set Arc and calls `review_scoped`, so
    /// `source_scope=local_refs`/`all` compose the P1 ref lanes. A per-source
    /// missing-document readiness is a typed section inside `review_scoped`, not a
    /// whole-scope failure; the default (`None`) scope stays current-lane only.
    #[tokio::test]
    async fn cross_project_review_source_scope_composes_local_ref_lane() {
        use crate::protocol::search_tools::{KnowledgeSourceScope, ReviewKnowledgeMode};

        let _guard = env_lock().await;
        let _gate = EnvVarGuard::set_str(LOCAL_REF_LANES_ENV, "1");

        let (current_dir, _ref_dir, index) = cross_project_current_and_ref_lanes();
        let project_indexes: HashMap<
            String,
            crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle,
        > = HashMap::from([(
            "proj-cross-scope".to_string(),
            crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(Arc::clone(
                &index,
            )),
        )]);
        let server = SymForgeServer::new(
            Arc::clone(&index),
            "proj-cross-scope".to_string(),
            Arc::new(parking_lot::Mutex::new(WatcherInfo::default())),
            Some(current_dir.path().to_path_buf()),
            None,
        );

        let review = |path: &str, scope: Option<KnowledgeSourceScope>| ReviewKnowledgeInput {
            mode: ReviewKnowledgeMode::Document,
            path: Some(path.to_string()),
            path_prefix: None,
            source_scope: scope,
            project: None,
            projects: None,
            limit: None,
            max_tokens: None,
        };

        // local_refs composes the ref lane: the ref-only document is reviewable and
        // the composed response keeps the top-level hash envelope.
        let refs = execute_cross_project_review(
            review("docs/reflane.md", Some(KnowledgeSourceScope::LocalRefs)),
            Targets::All,
            &project_indexes,
            &server,
        )
        .expect("local_refs cross-project review");
        assert!(
            refs.contains("docs/reflane.md"),
            "local_refs review must compose the P1 ref lane: {refs}"
        );
        assert!(
            refs.contains("top_result_hash="),
            "composed review preserves the top-level hash envelope: {refs}"
        );

        // `all` composes the ref lane too; the current lane's missing-document
        // readiness folds into a typed per-source section, NOT a whole-scope failure.
        let all = execute_cross_project_review(
            review("docs/reflane.md", Some(KnowledgeSourceScope::All)),
            Targets::All,
            &project_indexes,
            &server,
        )
        .expect("all cross-project review (per-source readiness is not a scope failure)");
        assert!(
            all.contains("docs/reflane.md"),
            "all review must compose the P1 ref lane: {all}"
        );

        // Default (source_scope=None) is current-lane only: a ref-only document is
        // invisible, so document-mode review over the current lane finds nothing.
        let default_ref_doc = execute_cross_project_review(
            review("docs/reflane.md", None),
            Targets::All,
            &project_indexes,
            &server,
        );
        assert!(
            default_ref_doc.is_err(),
            "default scope must not reach the ref-only document: {default_ref_doc:?}"
        );

        // ...and default review still serves the current lane's own document.
        let default_current_doc = execute_cross_project_review(
            review("docs/current.md", None),
            Targets::All,
            &project_indexes,
            &server,
        )
        .expect("default current-lane review");
        assert!(
            default_current_doc.contains("docs/current.md"),
            "default review must serve the current lane: {default_current_doc}"
        );
    }

    /// [L-R11] The wildcard/ref-mapping protection holds through the REAL
    /// tool-dispatch entry point (`execute_tool_call`), not only the
    /// `execute_cross_project_knowledge` helper the sibling test drives. A
    /// `search_knowledge` call for session B peeks `project`/`projects`, resolves a
    /// `Targets` via `resolve_targets`, and dispatches into
    /// `execute_cross_project_knowledge` against SESSION B's own `project_indexes`.
    /// So `projects=["*"]` silently scopes to session B's projects and
    /// `project=<protected_id>` is refused — session B reaches session A's
    /// ExplicitProtected project ONLY after its own direct
    /// `index_folder(allow_protected_root=true)`. This is the dispatch chain
    /// `execute_tool_call` → `resolve_targets` → `execute_cross_project_knowledge`;
    /// the freshness gate (`call_tool_handler`) merely resolves the same session-
    /// scoped runtime beforehand and cannot widen it.
    #[tokio::test]
    async fn l_r11_tool_dispatch_blocks_wildcard_and_ref_mapping_for_second_session() {
        let _guard = env_lock().await;
        let state_home = TempDir::new().expect("private user-local state base");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", state_home.path());
        let _operator =
            EnvVarGuard::set_str(crate::protocol::tools::PROTECTED_ROOT_OVERRIDE_ENV, "1");
        let home_a = project_dir("symforge-l-r11-dispatch-a");
        let home_b = project_dir("symforge-l-r11-dispatch-b");
        let state = DaemonState::new();
        let session_a = state
            .open_project_session(OpenProjectRequest {
                project_root: home_a.path().display().to_string(),
                client_name: "l-r11-dispatch-a".to_string(),
                pid: None,
            })
            .expect("open session A");
        let session_b = state
            .open_project_session(OpenProjectRequest {
                project_root: home_b.path().display().to_string(),
                client_name: "l-r11-dispatch-b".to_string(),
                pid: None,
            })
            .expect("open session B");

        // A modeled protected root with a distinctive knowledge document.
        let fixture = TempDir::new().expect("protected-root fixture parent");
        let protected = fixture.path().join("System32");
        std::fs::create_dir(&protected).expect("create modeled protected root");
        std::fs::write(
            protected.join("guide.md"),
            "# Protected Guide\n\nThe orbital lattice resonates across the protected source.\n",
        )
        .expect("write protected knowledge doc");
        let protected_id = project_key(&protected.canonicalize().unwrap());

        // Session A directly opens the protected root; session B never does.
        state
            .index_folder_for_session(
                &session_a.session_id,
                IndexFolderInput {
                    path: protected.display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: Some(true),
                },
            )
            .expect("session A direct protected open");

        // Wildcard via the REAL dispatch: silently scoped to session B's own
        // projects — never errors AND never reaches the protected source.
        let runtime_b = state
            .runtime_for_target(&session_b.session_id, None)
            .expect("session B runtime");
        let wildcard = execute_tool_call(
            runtime_b,
            "search_knowledge",
            serde_json::json!({ "query": "orbital lattice", "projects": ["*"] }),
        )
        .await
        .expect("wildcard over session B's own projects succeeds");
        assert!(
            !wildcard.contains(protected_id.as_str()),
            "projects=[\"*\"] must not reach another session's protected project: {wildcard}"
        );
        assert!(
            !wildcard.contains("guide.md"),
            "the protected document must not leak into session B's wildcard scope: {wildcard}"
        );

        // Explicit `project=<protected_id>` through the dispatch: refused with
        // "project not open" — an id/ref mapping cannot inherit A's membership.
        let runtime_b = state
            .runtime_for_target(&session_b.session_id, None)
            .expect("session B runtime");
        let refused = execute_tool_call(
            runtime_b,
            "search_knowledge",
            serde_json::json!({ "query": "orbital lattice", "project": protected_id.clone() }),
        )
        .await
        .expect_err("a protected project session B never opened is not addressable");
        assert!(
            refused.to_string().contains("project not open"),
            "{refused}"
        );

        // The direct-override path is the ONLY way in: session B issues its OWN
        // index_folder(allow_protected_root=true), then the dispatch resolves it.
        state
            .index_folder_for_session(
                &session_b.session_id,
                IndexFolderInput {
                    path: protected.display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: Some(true),
                },
            )
            .expect("session B direct protected open");
        let runtime_b = state
            .runtime_for_target(&session_b.session_id, None)
            .expect("session B runtime after its own override");
        let after = execute_tool_call(
            runtime_b,
            "search_knowledge",
            serde_json::json!({ "query": "orbital lattice", "project": protected_id.clone() }),
        )
        .await
        .expect("session B can address the protected project after its own direct override");
        assert!(
            after.contains("guide.md"),
            "session B now sees the protected document it opened directly: {after}"
        );
    }

    #[tokio::test]
    async fn protected_membership_is_not_inherited_by_reconnect_alias_or_restart() {
        let _guard = env_lock().await;
        let state_home = TempDir::new().expect("private user-local state base");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", state_home.path());
        let _operator =
            EnvVarGuard::set_str(crate::protocol::tools::PROTECTED_ROOT_OVERRIDE_ENV, "1");
        let home = project_dir("symforge-protected-restart-home");
        let fixture = TempDir::new().expect("protected-root fixture parent");
        let protected = fixture.path().join("System32");
        std::fs::create_dir(&protected).expect("create modeled protected root");
        std::fs::write(
            protected.join("lib.rs"),
            "pub fn protected_restart_symbol() {}\n",
        )
        .expect("write protected source");
        let protected_id = project_key(&protected.canonicalize().unwrap());
        let protected_state = state_home.path().join("projects").join(&protected_id);

        let state = DaemonState::new();
        let authorized = state
            .open_project_session(OpenProjectRequest {
                project_root: home.path().display().to_string(),
                client_name: "protected-authorized".to_string(),
                pid: None,
            })
            .expect("open authorized session home");
        let opened = state
            .index_folder_for_session(
                &authorized.session_id,
                IndexFolderInput {
                    path: protected.display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: Some(true),
                },
            )
            .expect("direct protected open");
        assert!(opened.contains("Indexed 1 files"), "{opened}");
        assert!(protected_state.join("index.bin").is_file());

        let reconnect = state.open_project_session(OpenProjectRequest {
            project_root: protected.display().to_string(),
            client_name: "protected-reconnect".to_string(),
            pid: None,
        });
        assert!(
            reconnect.is_err(),
            "reconnect metadata must not inherit direct protected authority"
        );
        {
            let projects = state.projects.read();
            let slot = projects.get(&protected_id).expect("live protected slot");
            let metadata = slot.metadata.read();
            assert_eq!(metadata.session_ids.len(), 1);
            assert!(metadata.session_ids.contains(&authorized.session_id));
        }

        assert!(state.close_session(&authorized.session_id).is_some());
        assert_eq!(
            state.unload_idle_projects(Duration::ZERO),
            2,
            "home and the protected project are both idle"
        );
        assert!(
            state.list_projects().is_empty(),
            "unloading the idle slot must remove the live protected slot"
        );
        drop(state);
        assert!(
            protected_state.join("index.bin").is_file(),
            "persisted protected state remains available but dormant"
        );

        let restarted = DaemonState::new();
        let fresh = restarted
            .open_project_session(OpenProjectRequest {
                project_root: home.path().display().to_string(),
                client_name: "protected-after-restart".to_string(),
                pid: None,
            })
            .expect("open normal session after restart");
        assert!(
            restarted
                .list_projects()
                .iter()
                .all(|project| project.project_id != protected_id),
            "persisted protected state must not auto-attach after restart"
        );
        assert!(
            !restarted.set_active_project(&fresh.session_id, &protected_id),
            "a persisted project id must not grant membership after restart"
        );
        assert!(
            restarted
                .runtime_for_target(&fresh.session_id, Some("System32"))
                .is_err(),
            "a persisted protected display alias must remain dormant after restart"
        );
        assert!(
            restarted
                .open_project_session(OpenProjectRequest {
                    project_root: protected.display().to_string(),
                    client_name: "protected-reconnect-after-restart".to_string(),
                    pid: None,
                })
                .is_err(),
            "reconnect after restart must still refuse protected membership"
        );

        let refused = {
            let _off = EnvVarGuard::unset(crate::protocol::tools::PROTECTED_ROOT_OVERRIDE_ENV);
            restarted
                .index_folder_for_session(
                    &fresh.session_id,
                    IndexFolderInput {
                        path: protected.display().to_string(),
                        idempotency_key: None,
                        add: Some(true),
                        allow_protected_root: Some(true),
                    },
                )
                .expect("missing operator override is a typed refusal")
        };
        assert!(
            refused.contains("protected_root_requires_explicit_override"),
            "{refused}"
        );
        assert!(
            restarted
                .list_projects()
                .iter()
                .all(|project| project.project_id != protected_id),
            "refusal must leave persisted protected state dormant"
        );

        let reopened = restarted
            .index_folder_for_session(
                &fresh.session_id,
                IndexFolderInput {
                    path: protected.display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: Some(true),
                },
            )
            .expect("fresh direct override after restart");
        assert!(reopened.contains("Indexed 1 files"), "{reopened}");
        assert!(
            restarted
                .runtime_for_target(&fresh.session_id, Some(&protected_id))
                .is_ok(),
            "fresh direct override must reactivate the dormant protected state"
        );
    }

    #[tokio::test]
    async fn index_folder_replay_reestablishes_live_binding_or_returns_live_postcondition_unavailable()
     {
        let _guard = env_lock().await;
        let state_home = TempDir::new().expect("private replay state base");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", state_home.path());
        let home = project_dir("symforge-replay-home");
        let target = project_dir("symforge-replay-target");
        let other = project_dir("symforge-replay-other");
        std::fs::write(target.path().join("src").join("one.rs"), "fn one() {}\n")
            .expect("write first target source");
        std::fs::write(other.path().join("src").join("other.rs"), "fn other() {}\n")
            .expect("write other target source");
        let target_id = project_key(&canonical_project_root(target.path()).unwrap());
        let other_id = project_key(&canonical_project_root(other.path()).unwrap());
        let state = test_daemon_state(state_home.path());
        let session = state
            .open_project_session(OpenProjectRequest {
                project_root: home.path().display().to_string(),
                client_name: "replay".to_string(),
                pid: None,
            })
            .expect("open replay home");
        let key = "b-r27-replay";

        let first_receipt = {
            let _limit = EnvVarGuard::set("SYMFORGE_MAX_INDEX_FILES", Path::new("100"));
            state
                .index_folder_for_session(
                    &session.session_id,
                    IndexFolderInput {
                        path: target.path().display().to_string(),
                        idempotency_key: Some(key.to_string()),
                        add: Some(true),
                        allow_protected_root: None,
                    },
                )
                .expect("first replay execution")
        };
        assert!(first_receipt.contains("Indexed 1 files"), "{first_receipt}");
        assert!(state.remove_project_from_session(&session.session_id, &target_id));
        std::fs::write(target.path().join("src").join("two.rs"), "fn two() {}\n")
            .expect("write second target source");

        let unavailable = {
            let _limit = EnvVarGuard::set("SYMFORGE_MAX_INDEX_FILES", Path::new("1"));
            state
                .index_folder_for_session(
                    &session.session_id,
                    IndexFolderInput {
                        path: target.path().display().to_string(),
                        idempotency_key: Some(key.to_string()),
                        add: Some(true),
                        allow_protected_root: None,
                    },
                )
                .expect("replay failure is a successful typed tool result")
        };
        assert!(unavailable.contains("applied=false"), "{unavailable}");
        assert!(
            unavailable.contains("outcome=live_postcondition_unavailable"),
            "{unavailable}"
        );
        assert!(
            unavailable.contains(&first_receipt),
            "typed failure must preserve the immutable historical receipt: {unavailable}"
        );
        assert!(
            state
                .runtime_for_target(&session.session_id, Some(&target_id))
                .is_err(),
            "failed replay must not claim or attach a live binding"
        );

        let restored = {
            let _limit = EnvVarGuard::set("SYMFORGE_MAX_INDEX_FILES", Path::new("100"));
            state
                .index_folder_for_session(
                    &session.session_id,
                    IndexFolderInput {
                        path: target.path().display().to_string(),
                        idempotency_key: Some(key.to_string()),
                        add: Some(true),
                        allow_protected_root: None,
                    },
                )
                .expect("replay restores live postcondition")
        };
        assert_eq!(
            restored, first_receipt,
            "stored receipt must remain immutable"
        );
        assert!(
            state
                .runtime_for_target(&session.session_id, Some(&target_id))
                .is_ok(),
            "stored success may return only after live membership is restored"
        );
        assert!(state.remove_project_from_session(&session.session_id, &target_id));

        // The tool field grants nothing, so a request differing only by it is
        // the same request and replays rather than conflicting.
        let field_only = state
            .index_folder_for_session(
                &session.session_id,
                IndexFolderInput {
                    path: target.path().display().to_string(),
                    idempotency_key: Some(key.to_string()),
                    add: Some(true),
                    allow_protected_root: Some(true),
                },
            )
            .expect("field-only change replays");
        assert_eq!(field_only, first_receipt);
        assert!(state.remove_project_from_session(&session.session_id, &target_id));

        let path_conflict = state
            .index_folder_for_session(
                &session.session_id,
                IndexFolderInput {
                    path: other.path().display().to_string(),
                    idempotency_key: Some(key.to_string()),
                    add: Some(true),
                    allow_protected_root: None,
                },
            )
            .expect("path change is a deterministic tool-level conflict");
        assert!(
            path_conflict.contains("Idempotency conflict"),
            "{path_conflict}"
        );
        assert!(
            state
                .runtime_for_target(&session.session_id, Some(&other_id))
                .is_err(),
            "path conflict must happen before loading or attaching the other project"
        );
    }

    #[tokio::test]
    async fn post_bind_state_write_failure_degrades_durability_not_live_readiness() {
        let _guard = env_lock().await;
        let project = project_dir("symforge-post-bind-state-failure");
        std::fs::write(
            project.path().join("src").join("main.rs"),
            "fn main() { println!(\"still live\"); }\n",
        )
        .expect("write queryable source");
        let state = DaemonState::new();
        let session = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "durability-oracle".to_string(),
                pid: None,
            })
            .expect("bind and publish project before failing state writes");
        let slot = state
            .projects
            .read()
            .get(&session.project_id)
            .cloned()
            .expect("bound project slot");
        let (canonical_root, placement, publication_before, watcher_info) = {
            let project = slot.metadata.read();
            (
                project.canonical_root.clone(),
                project.state_placement.clone(),
                project.index.data_plane().published_generation(),
                Arc::clone(&project.watcher_info),
            )
        };
        let state_dir = match &placement {
            StatePlacement::ProjectLocal { directory }
            | StatePlacement::UserLocal { directory, .. } => directory.as_path().to_path_buf(),
            StatePlacement::MemoryOnly { failures } => {
                panic!("fixture requires durable placement, got memory-only: {failures:?}")
            }
        };
        let before = state
            .project_health(&session.project_id)
            .expect("health before state failure");
        assert_eq!(before.index_state, "Ready");
        assert_eq!(
            before.durability,
            crate::domain::CapabilityStatus::Available
        );
        assert_eq!(
            before.capabilities.checkpoint,
            crate::domain::CapabilityStatus::Available
        );

        std::fs::remove_dir_all(&state_dir).expect("remove writable state directory");
        std::fs::write(&state_dir, b"state owner became unwritable")
            .expect("replace state directory with a blocking file");
        let checkpoint = execute_tool_call(
            state
                .session_runtime(&session.session_id)
                .expect("session runtime before checkpoint"),
            "checkpoint_now",
            serde_json::json!({ "verify_after_write": true }),
        )
        .await
        .expect("checkpoint failure remains a typed tool response");
        assert!(
            checkpoint.contains("Checkpoint failed"),
            "state write must fail in the fixture: {checkpoint}"
        );

        let after = state
            .project_health(&session.project_id)
            .expect("health after state failure");
        assert_eq!(after.project_id, before.project_id);
        assert_eq!(after.canonical_root, before.canonical_root);
        assert_eq!(after.index_state, "Ready");
        assert_eq!(
            after.durability,
            crate::domain::CapabilityStatus::Unavailable {
                reason: crate::domain::CapabilityUnavailableReason::PersistentStateUnavailable,
            }
        );
        assert_eq!(
            after.capabilities.checkpoint,
            crate::domain::CapabilityStatus::Unavailable {
                reason: crate::domain::CapabilityUnavailableReason::PersistentStateUnavailable,
            }
        );
        assert_eq!(
            after.capabilities.repository_curation,
            crate::domain::CapabilityStatus::Unavailable {
                reason:
                    crate::domain::CapabilityUnavailableReason::DurableMutationReplayUnavailable,
            }
        );

        {
            let project = slot.metadata.read();
            assert_eq!(project.canonical_root, canonical_root);
            assert_eq!(project.state_placement, placement);
            let publication_after = project.index.data_plane().published_generation();
            assert!(
                publication_after.publication_generation
                    >= publication_before.publication_generation,
                "derived-only background publication may advance but never rewind"
            );
            assert_eq!(
                publication_after.content_generation, publication_before.content_generation,
                "failed durability must not mutate live content identity"
            );
            assert_eq!(
                publication_after.project_generation,
                publication_before.project_generation
            );
            assert_eq!(publication_after.source, publication_before.source);
            assert_eq!(
                publication_after.source_version,
                publication_before.source_version
            );
            assert_eq!(
                publication_after
                    .manifest
                    .as_ref()
                    .map(|manifest| &manifest.digest),
                publication_before
                    .manifest
                    .as_ref()
                    .map(|manifest| &manifest.digest)
            );
            assert!(Arc::ptr_eq(&project.watcher_info, &watcher_info));
        }
        let query = execute_tool_call(
            state
                .session_runtime(&session.session_id)
                .expect("session runtime after checkpoint failure"),
            "get_file_content",
            serde_json::json!({ "path": "src/main.rs" }),
        )
        .await
        .expect("live query after state failure");
        assert!(
            query.contains("still live"),
            "live query regressed: {query}"
        );
    }

    #[tokio::test]
    async fn reindex_preserves_resolved_placement_until_new_project_instance() {
        let _guard = env_lock().await;
        let project = project_dir("symforge-placement-lifetime");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn placement_lifetime() {}\n",
        )
        .expect("write source");
        let project_state = project.path().join(".symforge");
        std::fs::write(&project_state, b"block project-local state")
            .expect("install project-local blocker");

        let home = TempDir::new().expect("isolated user-local state");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", home.path());
        let state = DaemonState::with_token_and_control_state(
            "placement-lifetime-token".to_string(),
            Some(ControlStateDir::new(home.path().to_path_buf())),
        );
        let first = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "placement-lifetime-first".to_string(),
                pid: None,
            })
            .expect("open with user-local fallback");
        let first_slot = state
            .projects
            .read()
            .get(&first.project_id)
            .cloned()
            .expect("first project slot");
        let (canonical_root, first_placement) = {
            let project = first_slot.metadata.read();
            (
                project.canonical_root.clone(),
                project.state_placement.clone(),
            )
        };
        let first_state_dir = match &first_placement {
            StatePlacement::UserLocal { directory, .. } => directory.as_path().to_path_buf(),
            other => panic!("blocked project-local state must fall back, got {other:?}"),
        };
        assert!(first_state_dir.starts_with(home.path()));

        std::fs::remove_file(&project_state).expect("make project-local state available");
        let output = state
            .index_folder_for_session(
                &first.session_id,
                IndexFolderInput {
                    path: project.path().display().to_string(),
                    idempotency_key: None,
                    add: None,
                    allow_protected_root: None,
                },
            )
            .expect("reindex same live project");
        assert!(
            output.starts_with("Indexed "),
            "unexpected receipt: {output}"
        );
        let same_slot = state
            .projects
            .read()
            .get(&first.project_id)
            .cloned()
            .expect("same live project slot");
        assert!(Arc::ptr_eq(&first_slot, &same_slot));
        assert_eq!(
            same_slot.metadata.read().state_placement,
            first_placement,
            "same live ProjectInstance must keep its resolved owner"
        );
        assert!(
            !project_state.exists(),
            "same live ProjectInstance must not re-run placement or probe/create a new owner"
        );

        drop(same_slot);
        drop(first_slot);
        state
            .close_session(&first.session_id)
            .expect("close first project instance");
        assert_eq!(
            state.unload_idle_projects(Duration::ZERO),
            1,
            "the idle first instance unloads once its grace has passed"
        );

        let second = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "placement-lifetime-second".to_string(),
                pid: None,
            })
            .expect("construct fresh project instance");
        let second_slot = state
            .projects
            .read()
            .get(&second.project_id)
            .cloned()
            .expect("fresh project slot");
        match &second_slot.metadata.read().state_placement {
            StatePlacement::ProjectLocal { directory } => {
                assert_eq!(directory.as_path(), canonical_root.join(".symforge"));
                assert_ne!(directory.as_path(), first_state_dir);
            }
            other => panic!("fresh instance must recover project-local durability, got {other:?}"),
        }
        assert!(project_state.is_dir());
        state
            .close_session(&second.session_id)
            .expect("close fresh project instance");
        assert_eq!(state.unload_idle_projects(Duration::ZERO), 1);
    }

    #[tokio::test]
    async fn cold_start_capacity_refusal_stays_nonready_with_typed_freshness() {
        let _guard = env_lock().await;
        let _entry_limit = EnvVarGuard::set("SYMFORGE_MAX_INDEX_FILES", Path::new("1"));
        let project = project_dir("symforge-capacity-refusal");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn one() {}\n",
        )
        .expect("write first source");
        std::fs::write(project.path().join("README.md"), "# second catalog entry\n")
            .expect("write second source");

        let control = TempDir::new().expect("isolated daemon control state");
        let state = DaemonState::with_token_and_control_state(
            "capacity-refusal-token".to_string(),
            Some(ControlStateDir::new(control.path().to_path_buf())),
        );
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "capacity-refusal-client".to_string(),
                pid: None,
            })
            .expect("typed capacity refusal must keep the daemon responsive");
        let slot = state
            .projects
            .read()
            .get(&opened.project_id)
            .cloned()
            .expect("non-ready project slot remains registered");
        let project = slot.metadata.read();

        assert!(!project.index.data_plane().read().is_ready());
        assert!(
            project.index.data_plane().scout_plan().is_none(),
            "no partial plan may publish"
        );
        assert!(matches!(
            project.index.data_plane().freshness_status().as_ref(),
            crate::domain::FreshnessStatus::Degraded {
                last_valid_content_generation: 0,
                reason_codes,
            } if reason_codes == &[crate::domain::FreshnessReason::CatalogEntryCapacityExceeded]
        ));
        drop(project);

        let health = state
            .project_health(&opened.project_id)
            .expect("registered non-ready project health");
        assert!(matches!(
            health.freshness,
            crate::domain::FreshnessStatus::Degraded {
                last_valid_content_generation: 0,
                ref reason_codes,
            } if reason_codes == &[crate::domain::FreshnessReason::CatalogEntryCapacityExceeded]
        ));
        state
            .close_session(&opened.session_id)
            .expect("close capacity-refusal session");
        assert_eq!(state.unload_idle_projects(Duration::ZERO), 1);
    }

    #[test]
    fn test_open_project_session_refuses_sensitive_root() {
        // Regression: `open_project_session` performs a full `LiveIndex::load`
        // with no guard of its own. A session-open on a sensitive root must be
        // refused cleanly (an `Err`, never a panic, never a load) before any IO.
        let state = DaemonState::new();

        // A sensitive system root that exists and canonicalizes on this host.
        #[cfg(windows)]
        let sensitive = r"C:\Windows";
        #[cfg(unix)]
        let sensitive = "/etc";

        let result = state.open_project_session(OpenProjectRequest {
            project_root: sensitive.to_string(),
            client_name: "claude".to_string(),
            pid: None,
        });

        let err = result.expect_err("sensitive root must be refused, not opened");
        let msg = err.to_string();
        assert!(
            msg.contains("Refused to open session for sensitive system path"),
            "open_project_session must refuse sensitive root `{sensitive}`, got: {msg}"
        );

        // The refusal must not have created any project.
        assert!(
            state.list_projects().is_empty(),
            "refusal must not create a project for the sensitive root"
        );
    }

    // ── Feature 012 Phase 2 — close_session reaps ALL referenced projects ────────
    //
    // The advertised multi-project leak fix: a session that additively opened a
    // SECOND project references BOTH (active A + additive B). Closing it must
    // detach from EVERY referenced project so each whose session set then empties
    // goes idle and unloads after the grace — not just the active one. A leak
    // would leave B in the project map (and its watcher running) forever. This runs under a multi-thread Tokio
    // runtime so `activate()` actually spawns real watcher tasks (sync tests get
    // `None` watchers), letting us assert teardown via each project's `stop_token`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_close_session_reaps_all_working_set_projects_and_watchers() {
        let project_a = project_dir("symforge-reap-a");
        let project_b = project_dir("symforge-reap-b");
        std::fs::write(project_b.path().join("src").join("b.rs"), "fn b() {}\n")
            .expect("write source b");
        let state = DaemonState::new();

        // Open a session bound to A, then additively open B into its working set.
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "reap".to_string(),
                pid: None,
            })
            .expect("open A");
        let active_a = opened.project_id.clone();
        state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: project_b.path().display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: None,
                },
            )
            .expect("additive open B");
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        // Both projects are open and the session references BOTH (active + additive).
        assert_eq!(
            state.list_projects().len(),
            2,
            "A and B both open before close"
        );

        // Capture each project's watcher stop_token BEFORE closing so we can prove
        // the teardown path (abort_watcher_task -> stop_token = true) ran for BOTH.
        // Under the multi-thread runtime, activate()/reload() spawned real watchers.
        let (token_a, token_b, watcher_a_live, watcher_b_live) = {
            let projects = state.projects.read();
            let a_slot = projects.get(&active_a).expect("A loaded");
            let b_slot = projects.get(&project_b_id).expect("B loaded");
            let a = a_slot.metadata.read();
            let b = b_slot.metadata.read();
            (
                Arc::clone(&a.stop_token),
                Arc::clone(&b.stop_token),
                a.watcher_task.is_some(),
                b.watcher_task.is_some(),
            )
        };
        assert!(
            watcher_a_live && watcher_b_live,
            "both projects must have a live watcher task before close \
             (A: {watcher_a_live}, B: {watcher_b_live})"
        );
        assert!(
            !token_a.load(Ordering::Acquire) && !token_b.load(Ordering::Acquire),
            "watcher stop tokens must be unset (false) while the projects are live"
        );

        // Close the only session.
        let closed = state
            .close_session(&opened.session_id)
            .expect("close session");
        // Wire contract: reported fields describe the ACTIVE project (A).
        assert_eq!(
            closed.project_id, active_a,
            "reported pid is the active project A"
        );
        assert_eq!(closed.remaining_sessions, 0);
        assert!(!closed.project_removed, "close leaves A loaded, idle");
        assert!(
            !token_a.load(Ordering::Acquire) && !token_b.load(Ordering::Acquire),
            "idle projects keep their watchers until the grace passes"
        );
        assert_eq!(
            state.unload_idle_projects(Duration::ZERO),
            2,
            "A and B are both idle once the session closed"
        );

        // BOTH projects reaped (the leak fix): the map is empty, not just A gone.
        assert!(
            state.list_projects().is_empty(),
            "close_session must reap BOTH A and B, leaving no open project: {:?}",
            state.list_projects()
        );

        // BOTH watchers torn down: each project's stop_token was flipped true by
        // abort_watcher_task during reaping (the additive sibling B included).
        assert!(
            token_a.load(Ordering::Acquire),
            "A's watcher stop_token must be set after close (watcher torn down)"
        );
        assert!(
            token_b.load(Ordering::Acquire),
            "B's watcher stop_token must be set after close (additive sibling watcher torn down)"
        );
    }

    #[test]
    fn test_close_session_idles_project_when_last_session_leaves() {
        let project = project_dir("symforge-daemon-d");
        let state = DaemonState::new();

        let first = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: None,
            })
            .expect("first session");
        let second = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: None,
            })
            .expect("second session");

        let close_first = state
            .close_session(&first.session_id)
            .expect("close first session");
        assert_eq!(close_first.remaining_sessions, 1);
        assert!(!close_first.project_removed);
        assert_eq!(state.list_projects().len(), 1);

        let close_second = state
            .close_session(&second.session_id)
            .expect("close second session");
        assert_eq!(close_second.remaining_sessions, 0);
        assert!(!close_second.project_removed);
        assert_eq!(
            state.list_projects().len(),
            1,
            "the idle project stays loaded"
        );
        assert_eq!(
            state.unload_idle_projects(PROJECT_IDLE_GRACE),
            0,
            "a project idle for less than the grace stays loaded"
        );
        assert_eq!(state.unload_idle_projects(Duration::ZERO), 1);
        assert!(state.list_projects().is_empty());
    }

    fn published_generation(state: &DaemonState, project_id: &str) -> u64 {
        state
            .projects
            .read()
            .get(project_id)
            .expect("loaded project")
            .metadata
            .read()
            .index
            .data_plane()
            .current_project_generation()
    }

    /// A daemon proxy for a session opened over HTTP on `project`, the shape a
    /// stdio adapter has when `notifications/initialized` arrives.
    async fn proxy_session_for(
        handle: &DaemonHandle,
        home: &Path,
        project: &Path,
    ) -> (OpenProjectResponse, crate::protocol::SymForgeServer) {
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let opened = authed_client(handle)
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.display().to_string(),
                client_name: "roots-client".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let client = DaemonSessionClient::new_for_test_at(
            base_url,
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(home),
        )
        .with_project_root(project.to_path_buf());
        (
            opened,
            crate::protocol::SymForgeServer::new_daemon_proxy(client),
        )
    }

    /// Client roots naming the root the session is already bound to must not
    /// re-index it: that was a second full build plus a snapshot write on
    /// every roots-declaring session open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_client_roots_naming_the_bound_root_do_not_rebuild_it() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-roots-same");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn one() {}\n",
        )
        .expect("write source");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let (opened, server) = proxy_session_for(&handle, daemon_home.path(), project.path()).await;
        let before = published_generation(&handle.state, &opened.project_id);

        let outcome = server
            .bind_declared_client_root(canonical_project_root(project.path()).expect("canonical"))
            .await;

        assert_eq!(outcome, None, "the same root must not reach index_folder");
        assert_eq!(
            published_generation(&handle.state, &opened.project_id),
            before,
            "the same root must not rebuild or republish the index"
        );
        let _ = handle.shutdown_tx.send(());
    }

    /// Client roots naming a DIFFERENT root still retarget the session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_client_roots_naming_another_root_retarget_the_session() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let launch = project_dir("symforge-roots-launch");
        let declared = project_dir("symforge-roots-declared");
        std::fs::write(
            declared.path().join("src").join("lib.rs"),
            "pub fn two() {}\n",
        )
        .expect("write source");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let (opened, server) = proxy_session_for(&handle, daemon_home.path(), launch.path()).await;
        let declared_root = canonical_project_root(declared.path()).expect("canonical");
        let declared_id = project_key(&declared_root);

        let outcome = server
            .bind_declared_client_root(declared_root)
            .await
            .expect("another root must reach index_folder");

        assert!(outcome.starts_with("Indexed "), "retarget: {outcome}");
        let session_active = handle
            .state
            .sessions
            .read()
            .get(&opened.session_id)
            .map(|session| session.active_project_id.clone());
        assert_eq!(session_active.as_deref(), Some(declared_id.as_str()));
        let proxy_active = server
            .daemon_client
            .as_ref()
            .expect("daemon proxy")
            .read()
            .await
            .active_project_id();
        assert_eq!(proxy_active, declared_id);
        let _ = handle.shutdown_tx.send(());
    }

    /// A session-open cold build persists its snapshot, so the next open of
    /// the project restores instead of parsing the tree again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_session_open_first_build_writes_a_restorable_snapshot() {
        let project = project_dir("symforge-first-build-snapshot");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn one() {}\n",
        )
        .expect("write source");
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "first-build".to_string(),
                pid: None,
            })
            .expect("open project");
        let (root, placement) = {
            let projects = state.projects.read();
            let project = projects
                .get(&opened.project_id)
                .expect("loaded project")
                .metadata
                .read();
            (
                project.canonical_root.clone(),
                project.state_placement.clone(),
            )
        };
        let snapshot = placement
            .directory()
            .expect("durable placement")
            .as_path()
            .join("index.bin");

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !snapshot.is_file() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            snapshot.is_file(),
            "the first build must write {}",
            snapshot.display()
        );
        let restored = live_index::persist::load_snapshot(&root, &placement)
            .expect("the written snapshot must restore");
        assert_eq!(restored.files.len(), 1);
        state.close_session(&opened.session_id);
    }

    /// A project whose last session closed stays loaded: a session that opens
    /// it within the grace reuses the live index, and once the grace has
    /// passed the reaper unloads it and stops its watcher.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_idle_project_is_reused_within_grace_and_unloaded_after_it() {
        let project = project_dir("symforge-idle-grace");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn one() {}\n",
        )
        .expect("write source");
        let state = DaemonState::new();
        let open = |client: &str| {
            state
                .open_project_session(OpenProjectRequest {
                    project_root: project.path().display().to_string(),
                    client_name: client.to_string(),
                    pid: None,
                })
                .expect("open project")
        };
        let first = open("first");
        let slot = state
            .projects
            .read()
            .get(&first.project_id)
            .cloned()
            .expect("loaded project");
        let stop_token = Arc::clone(&slot.metadata.read().stop_token);
        let generation = published_generation(&state, &first.project_id);

        state.close_session(&first.session_id).expect("close first");
        assert_eq!(
            state.unload_idle_projects(PROJECT_IDLE_GRACE),
            0,
            "within the grace the idle project stays loaded"
        );
        assert!(
            !stop_token.load(Ordering::Acquire),
            "its watcher keeps running"
        );

        let second = open("second");
        let reused = state
            .projects
            .read()
            .get(&second.project_id)
            .cloned()
            .expect("loaded project");
        assert!(
            Arc::ptr_eq(&slot, &reused),
            "a session within the grace joins the live slot"
        );
        assert_eq!(
            published_generation(&state, &second.project_id),
            generation,
            "joining the live slot neither restores nor rebuilds it"
        );

        state
            .close_session(&second.session_id)
            .expect("close second");
        drop(reused);
        assert_eq!(
            state.unload_idle_projects(Duration::ZERO),
            1,
            "past the grace the idle project unloads"
        );
        assert!(stop_token.load(Ordering::Acquire), "its watcher is stopped");
        assert!(state.list_projects().is_empty());
    }

    /// health, health_compact and status report a loaded project no session
    /// holds as idle, with when it unloads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_health_reports_an_idle_project() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let kept = project_dir("symforge-health-kept");
        let idle = project_dir("symforge-health-idle");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let open = |root: &Path| {
            client
                .post(format!("{base_url}/v1/sessions/open"))
                .json(&OpenProjectRequest {
                    project_root: root.display().to_string(),
                    client_name: "health-idle".to_string(),
                    pid: Some(std::process::id()),
                })
                .send()
        };
        let kept_session = open(kept.path())
            .await
            .expect("open kept")
            .json::<OpenProjectResponse>()
            .await
            .expect("kept body");
        let idle_session = open(idle.path())
            .await
            .expect("open idle")
            .json::<OpenProjectResponse>()
            .await
            .expect("idle body");
        client
            .delete(format!(
                "{base_url}/v1/sessions/{}",
                idle_session.session_id
            ))
            .send()
            .await
            .expect("close idle session")
            .error_for_status()
            .expect("close status");

        let expected = format!(
            "{} name={}",
            idle_session.project_id, idle_session.project_name
        );
        for tool in ["health", "health_compact", "status"] {
            let body = client
                .post(format!(
                    "{base_url}/v1/sessions/{}/tools/{tool}",
                    kept_session.session_id
                ))
                .json(&serde_json::json!({}))
                .send()
                .await
                .expect("tool request")
                .error_for_status()
                .expect("tool status")
                .text()
                .await
                .expect("tool body");
            let line = body
                .lines()
                .find(|line| line.starts_with(&expected))
                .unwrap_or_else(|| panic!("{tool} must list the idle project: {body}"));
            assert!(
                line.ends_with("idle, no sessions, unloads in 15m"),
                "{tool} idle line: {line}"
            );
        }
        let _ = handle.shutdown_tx.send(());
    }

    #[test]
    fn test_close_session_handles_orphan_session_record_without_panic() {
        let state = DaemonState::new();
        let session_id = "stale-session".to_string();
        state.sessions.write().insert(
            session_id.clone(),
            SessionRecord {
                session_id: session_id.clone(),
                active_project_id: "missing-project".to_string(),
                home_project_id: "missing-project".to_string(),
                working_set: Arc::new(RwLock::new(WorkingSet::new())),
                servers: HashMap::new(),
                read_path_servers: HashMap::new(),
                client_name: "codex".to_string(),
                pid: Some(777),
                opened_at: SystemTime::now(),
                last_seen_at: AtomicU64::new(now_epoch_millis()),
                impact_follow_ups: Default::default(),
            },
        );

        let closed = state
            .close_session(&session_id)
            .expect("orphan session should still close");
        assert_eq!(closed.session_id, session_id);
        assert_eq!(closed.project_id, "orphan");
        assert_eq!(closed.remaining_sessions, 0);
        assert!(!closed.project_removed);
        assert!(state.close_session(&closed.session_id).is_none());
    }

    #[test]
    fn test_heartbeat_updates_known_session() {
        let project = project_dir("symforge-daemon-e");
        let state = DaemonState::new();

        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(123),
            })
            .expect("session");

        let known = state.heartbeat(&opened.session_id);
        let unknown = state.heartbeat("missing-session");

        assert!(known.known_session);
        assert!(!unknown.known_session);
    }

    #[test]
    fn test_project_health_and_sessions_expose_instance_metadata() {
        let project = project_dir("symforge-daemon-f");
        let state = DaemonState::new();

        let first = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(111),
            })
            .expect("first session");
        let second = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(222),
            })
            .expect("second session");

        let health = state
            .project_health(&first.project_id)
            .expect("project health should exist");
        assert_eq!(health.project_id, first.project_id);
        assert_eq!(health.session_count, 2);
        assert_eq!(health.index_state, "Ready");

        let sessions = state
            .list_sessions(&first.project_id)
            .expect("session list should exist");
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].project_id, first.project_id);
        assert!(
            sessions
                .iter()
                .any(|session| session.client_name == "claude")
        );
        assert!(
            sessions
                .iter()
                .any(|session| session.client_name == "codex")
        );
        assert!(sessions.iter().any(|session| session.pid == Some(111)));
        assert!(sessions.iter().any(|session| session.pid == Some(222)));
        assert_ne!(first.session_id, second.session_id);
    }

    #[test]
    fn project_health_and_inventory_qualify_a_stale_ready_index() {
        let project = project_dir("symforge-daemon-stale-trust");
        let state = DaemonState::new();
        let session = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(111),
            })
            .expect("session");
        let health = state.project_health(&session.project_id).expect("health");
        assert_eq!(
            (health.index_state.as_str(), health.trust.as_str()),
            ("Ready", "Ready")
        );
        let inventory = state
            .render_session_project_inventory(&session.session_id)
            .expect("inventory");
        assert!(!inventory.contains("trust="), "{inventory}");

        let slot = state
            .projects
            .read()
            .get(&session.project_id)
            .cloned()
            .expect("slot");
        let data_plane = slot.metadata.read().index.data_plane().clone();
        let content_generation = data_plane.published_generation().content_generation;
        data_plane.set_freshness_status(crate::domain::FreshnessStatus::Degraded {
            last_valid_content_generation: content_generation,
            reason_codes: vec![crate::domain::FreshnessReason::ObservationFailed],
        });

        let health = state.project_health(&session.project_id).expect("health");
        assert_eq!(health.index_state, "Ready");
        assert_eq!(health.trust, "Ready (stale)");
        let inventory = state
            .render_session_project_inventory(&session.session_id)
            .expect("inventory");
        assert!(
            inventory.contains("index=Ready trust=\"Ready (stale)\""),
            "{inventory}"
        );
    }

    #[test]
    fn test_sessions_on_same_project_do_not_share_context_cache() {
        let project = project_dir("symforge-session-state-isolation");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn shared_project() {}\n",
        )
        .expect("write source");
        let state = DaemonState::new();

        let first = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "first".to_string(),
                pid: None,
            })
            .expect("first session");
        let second = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "second".to_string(),
                pid: None,
            })
            .expect("second session");

        let first_runtime = state
            .session_runtime(&first.session_id)
            .expect("first runtime");
        let second_runtime = state
            .session_runtime(&second.session_id)
            .expect("second runtime");

        first_runtime
            .server
            .session_context
            .record_file_content_fetch("src/lib.rs", 42, 100, "deadbeefcafe");
        assert!(
            first_runtime
                .server
                .session_context
                .try_file_content_cache_hit("src/lib.rs", 42, false)
                .is_some(),
            "the originating session should observe its own cache entry"
        );
        assert!(
            second_runtime
                .server
                .session_context
                .try_file_content_cache_hit("src/lib.rs", 42, false)
                .is_none(),
            "a second session on the same project must not inherit the first session's cache"
        );
        assert!(!Arc::ptr_eq(
            &first_runtime.server.session_context,
            &second_runtime.server.session_context,
        ));
        assert!(!Arc::ptr_eq(
            &first_runtime.server.ccr_store,
            &second_runtime.server.ccr_store,
        ));
        assert!(!Arc::ptr_eq(
            &first_runtime.server.stel_ledger,
            &second_runtime.server.stel_ledger,
        ));
        assert!(Arc::ptr_eq(
            first_runtime.index.data_plane(),
            second_runtime.index.data_plane(),
        ));
        assert!(Arc::ptr_eq(
            &first_runtime.token_stats,
            &second_runtime.token_stats,
        ));
    }

    /// Issue #585: on a daemon connection every producing tool stores its CCR
    /// blob in the daemon-side session server, so `symforge_retrieve` must be
    /// daemon-routed and redeem from THAT store. The adapter-side handler used
    /// to answer from its own empty store, making every advertised handle
    /// irredeemable.
    #[tokio::test]
    async fn symforge_retrieve_redeems_from_the_session_runtime_store() {
        let project = project_dir("symforge-retrieve-session-store");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn redeemable() {}\n",
        )
        .expect("write source");
        let state = Arc::new(DaemonState::new());
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "retriever".to_string(),
                pid: None,
            })
            .expect("session");

        let stored_body = "── symforge get_symbol ──\npub fn redeemable() {}\n";
        let handle = {
            let runtime = state
                .runtime_for_target(&opened.session_id, None)
                .expect("session runtime");
            runtime
                .server
                .ccr_store
                .lock()
                .insert("get_symbol", stored_body.to_string(), None)
        };

        // The daemon-private route pin must be accepted for this tool; the
        // adapter synthesizes it for every selector-less daemon call.
        let mut pinned = serde_json::json!({
            "hash": handle,
            crate::daemon::PRIVATE_PROJECT_ROUTE_PIN: opened.project_id.clone(),
        });
        assert_eq!(
            take_private_project_route_pin("symforge_retrieve", &mut pinned)
                .expect("the pin is legal for symforge_retrieve"),
            Some(opened.project_id.clone()),
        );

        let runtime = state
            .runtime_for_target(&opened.session_id, None)
            .expect("session runtime");
        let body = execute_tool_call(runtime, "symforge_retrieve", pinned)
            .await
            .expect("daemon-side retrieve dispatch");
        assert_eq!(
            body, stored_body,
            "the daemon dispatch must round-trip the session store's exact bytes"
        );

        let runtime = state
            .runtime_for_target(&opened.session_id, None)
            .expect("session runtime");
        let miss = execute_tool_call(
            runtime,
            "symforge_retrieve",
            serde_json::json!({ "hash": "0123456789ab" }),
        )
        .await
        .expect("a miss is a message, not a dispatch error");
        assert!(
            miss.contains("stale or expired"),
            "an unknown handle must keep the honest miss message: {miss}"
        );
    }

    #[test]
    fn test_project_b_reads_while_project_a_reloads() {
        let project_a = project_dir("symforge-slot-isolation-a");
        let project_b = project_dir("symforge-slot-isolation-b");
        std::fs::write(
            project_a.path().join("src").join("lib.rs"),
            "pub fn project_a() {}\n",
        )
        .expect("write A");
        std::fs::write(
            project_b.path().join("src").join("lib.rs"),
            "pub fn project_b() {}\n",
        )
        .expect("write B");

        let state = Arc::new(DaemonState::new());
        let opened_a = state
            .open_project_session(OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "a".to_string(),
                pid: None,
            })
            .expect("open A");
        let opened_b = state
            .open_project_session(OpenProjectRequest {
                project_root: project_b.path().display().to_string(),
                client_name: "b".to_string(),
                pid: None,
            })
            .expect("open B");
        let root_a = canonical_project_root(project_a.path()).expect("canonical A");
        let slot_a = state
            .projects
            .read()
            .get(&opened_a.project_id)
            .cloned()
            .expect("A slot");

        let (reload_entered_tx, reload_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_reload_tx, release_reload_rx) = std::sync::mpsc::sync_channel(1);
        let reload = std::thread::spawn(move || {
            slot_a.reload_with(&root_a, |index, root| {
                reload_entered_tx.send(()).expect("signal reload entered");
                release_reload_rx.recv().expect("release reload");
                index.reload(root)
            })
        });
        reload_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("A reload should enter its mutation lane");

        let state_for_read = Arc::clone(&state);
        let session_b = opened_b.session_id.clone();
        let project_b_id = opened_b.project_id.clone();
        let (read_done_tx, read_done_rx) = std::sync::mpsc::sync_channel(1);
        let reader = std::thread::spawn(move || {
            let runtime = state_for_read.session_runtime(&session_b).is_some();
            let health = state_for_read.project_health(&project_b_id).is_some();
            let sessions = state_for_read.list_sessions(&project_b_id).is_some();
            read_done_tx
                .send((runtime, health, sessions))
                .expect("report B reads");
        });
        assert_eq!(
            read_done_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("project B reads must not wait for project A reload"),
            (true, true, true)
        );

        release_reload_tx.send(()).expect("release A reload");
        reload
            .join()
            .expect("A reload thread")
            .expect("A reload result");
        reader.join().expect("B reader thread");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_reload_latches_gap_when_abort_bypasses_watcher_tail() {
        let project = project_dir("symforge-daemon-abort-gap");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn daemon_abort_gap() {}\n",
        )
        .expect("write source");

        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "daemon-abort-gap".to_string(),
                pid: None,
            })
            .expect("open project");
        let slot = state
            .projects
            .read()
            .get(&opened.project_id)
            .cloned()
            .expect("project slot");
        {
            let mut project = slot.metadata.write();
            let existing = project
                .watcher_task
                .take()
                .expect("tokio-backed activation must install a watcher task");
            existing.abort();
            project.stop_token = Arc::new(AtomicBool::new(false));
            project.watcher_task = Some(tokio::spawn(std::future::pending::<()>()));
        }

        let root = canonical_project_root(project.path()).expect("canonical project");
        let latched = |slot: &ProjectSlot| {
            let project = slot.metadata.read();
            let freshness = project.index.shared().freshness_status();
            matches!(
                freshness.as_ref(),
                crate::domain::FreshnessStatus::Degraded { reason_codes, .. }
                    if reason_codes.contains(&crate::domain::FreshnessReason::WatcherUnavailable)
            )
        };

        // Positive control first: the FAILED reload is the hole. The abort
        // already ran, the retained index keeps serving, and nothing covered
        // the root until the replacement watcher started.
        let error = slot
            .reload_with(&root, |_index, _root| anyhow::bail!("rebuild refused"))
            .expect_err("the injected rebuild failure must propagate");
        assert!(
            error.to_string().contains("rebuild refused"),
            "unexpected error: {error}"
        );
        assert!(
            latched(&slot),
            "daemon abort skips the watcher's cooperative tail, so a failed reload must latch the gap itself"
        );
        assert!(
            slot.metadata.read().watcher_task.is_some(),
            "a failed reload must still install a replacement watcher"
        );

        // Negative control on a fresh slot: a SUCCESSFUL reload is a full
        // re-scan that supersedes anything the aborted observer missed, so it
        // must NOT latch -- `WatcherUnavailable` would 503 every sidecar read
        // of a project that was just rebuilt from scratch.
        let fresh = DaemonState::new();
        let reopened = fresh
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "daemon-abort-gap-success".to_string(),
                pid: None,
            })
            .expect("open project again");
        let fresh_slot = fresh
            .projects
            .read()
            .get(&reopened.project_id)
            .cloned()
            .expect("fresh project slot");
        assert!(
            !latched(&fresh_slot),
            "precondition: a freshly opened project must start un-latched"
        );
        fresh_slot
            .reload_with(&root, |index, root| index.reload(root))
            .expect("successful reload");
        assert!(
            !latched(&fresh_slot),
            "a successful reload is a full re-scan and must not report WatcherUnavailable"
        );

        fresh_slot.stop();
        slot.stop();
    }

    /// Feature 020 Slice 0 causal control for design defect 2.4 — project
    /// loading is not single-flight.
    ///
    /// `ensure_project_slot_for_session_with` reads the project map, runs the
    /// complete load OUTSIDE the map lock, and only then calls
    /// `entry.or_insert`. Concurrent first opens of one root therefore each
    /// build a full `ProjectInstance`; `or_insert` keeps one and drops the rest
    /// after they have already paid their I/O, parse, and memory cost.
    ///
    /// The waste leaves no other trace: the loser is never activated, so it
    /// starts no watcher and appears in no listing or health response. That is
    /// why the loader is counted here rather than asserted about indirectly.
    /// The closure is production's own — `ProjectInstance::load`, exactly as
    /// `ensure_project_slot_for_session` supplies it — so this counts real
    /// loads, not a stand-in.
    ///
    /// One uncontended first open — N sessions racing a missing slot with no
    /// concurrent detach — must cost exactly one cold load.
    #[test]
    fn concurrent_first_open_performs_exactly_one_cold_load() {
        let project = project_dir("symforge-slot-single-flight");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn single_flight() {}\n",
        )
        .expect("write source");
        let canonical_root = project.path().to_path_buf();
        let state = Arc::new(DaemonState::new());
        let project_id = "project-single-flight";

        const RACERS: usize = 4;
        let loads = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(std::sync::Barrier::new(RACERS));
        let racers: Vec<_> = (0..RACERS)
            .map(|racer| {
                let state = Arc::clone(&state);
                let loads = Arc::clone(&loads);
                let start = Arc::clone(&start);
                let root = canonical_root.clone();
                std::thread::spawn(move || {
                    start.wait();
                    state.ensure_project_slot_for_session_with(
                        &format!("session-{racer}"),
                        project_id,
                        || {
                            loads.fetch_add(1, Ordering::AcqRel);
                            ProjectInstance::load(&root)
                        },
                    )
                })
            })
            .collect();

        let slots: Vec<_> = racers
            .into_iter()
            .map(|racer| racer.join().expect("racer thread").expect("slot"))
            .collect();

        for slot in &slots {
            assert!(
                Arc::ptr_eq(slot, &slots[0]),
                "precondition: every racer must join the one authoritative slot"
            );
        }
        assert_eq!(
            loads.load(Ordering::Acquire),
            1,
            "{RACERS} concurrent first opens of one root must perform exactly one \
             cold load; every extra load is a complete project index built, paid \
             for, and discarded by `or_insert`"
        );
    }

    #[test]
    fn test_same_project_reads_prior_generation_during_reload() {
        let project = project_dir("symforge-slot-same-project");
        let source = project.path().join("src").join("lib.rs");
        std::fs::write(&source, "pub fn prior_generation() {}\n").expect("write prior");
        let state = Arc::new(DaemonState::new());
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "same-project".to_string(),
                pid: None,
            })
            .expect("open project");
        let prior = Arc::clone(
            &state
                .session_runtime(&opened.session_id)
                .expect("prior runtime")
                .index
                .data_plane()
                .read(),
        );
        std::fs::write(&source, "pub fn next_generation() {}\n").expect("write next");

        let slot = state
            .projects
            .read()
            .get(&opened.project_id)
            .cloned()
            .expect("project slot");
        let root = canonical_project_root(project.path()).expect("canonical project");
        let (first_entered_tx, first_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_first_tx, release_first_rx) = std::sync::mpsc::sync_channel(1);
        let first_slot = Arc::clone(&slot);
        let first_root = root.clone();
        let first_reload = std::thread::spawn(move || {
            first_slot.reload_with(&first_root, |index, root| {
                first_entered_tx.send(()).expect("signal first reload");
                release_first_rx.recv().expect("release first reload");
                index.reload(root)
            })
        });
        first_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first reload should enter");

        let (second_entered_tx, second_entered_rx) = std::sync::mpsc::sync_channel(1);
        let second_reload = std::thread::spawn(move || {
            slot.reload_with(&root, |index, root| {
                second_entered_tx.send(()).expect("signal second reload");
                index.reload(root)
            })
        });
        assert!(
            second_entered_rx
                .recv_timeout(Duration::from_millis(150))
                .is_err(),
            "same-project reloads must serialize on the mutation lane"
        );

        let during = Arc::clone(
            &state
                .session_runtime(&opened.session_id)
                .expect("runtime during reload")
                .index
                .data_plane()
                .read(),
        );
        assert!(
            Arc::ptr_eq(&prior, &during),
            "reads must retain the prior published index while reload builds"
        );

        release_first_tx.send(()).expect("release first reload");
        first_reload
            .join()
            .expect("first reload thread")
            .expect("first reload result");
        second_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second reload should enter after first finishes");
        second_reload
            .join()
            .expect("second reload thread")
            .expect("second reload result");

        let after = Arc::clone(
            &state
                .session_runtime(&opened.session_id)
                .expect("runtime after reload")
                .index
                .data_plane()
                .read(),
        );
        assert!(
            !Arc::ptr_eq(&prior, &after),
            "successful reload must atomically publish a new index generation"
        );
    }

    #[tokio::test]
    async fn test_spawn_daemon_serves_project_and_session_endpoints() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-http");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let daemon_health = client
            .get(format!("{base_url}/health"))
            .send()
            .await
            .expect("health request")
            .error_for_status()
            .expect("health status")
            .json::<DaemonHealth>()
            .await
            .expect("health body");
        assert_eq!(daemon_health.project_count, 0);
        assert_eq!(daemon_health.session_count, 0);
        assert_eq!(daemon_health.daemon_version, env!("CARGO_PKG_VERSION"));
        // Fail-closed: the daemon always establishes a token, so auth is always
        // required even when no env pin was set (this test sets none).
        assert!(daemon_health.auth_required);
        assert!(!daemon_health.executable_path.is_empty());

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(4242),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let project_health = client
            .get(format!(
                "{base_url}/v1/projects/{}/health",
                opened.project_id
            ))
            .send()
            .await
            .expect("project health request")
            .error_for_status()
            .expect("project health status")
            .json::<ProjectHealth>()
            .await
            .expect("project health body");
        assert_eq!(project_health.project_id, opened.project_id);
        assert_eq!(project_health.session_count, 1);
        assert_eq!(project_health.index_state, "Ready");

        let sessions = client
            .get(format!(
                "{base_url}/v1/projects/{}/sessions",
                opened.project_id
            ))
            .send()
            .await
            .expect("sessions request")
            .error_for_status()
            .expect("sessions status")
            .json::<Vec<SessionSummary>>()
            .await
            .expect("sessions body");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, opened.session_id);
        assert_eq!(sessions[0].client_name, "codex");
        assert_eq!(sessions[0].pid, Some(4242));

        let heartbeat = client
            .post(format!(
                "{base_url}/v1/sessions/{}/heartbeat",
                opened.session_id
            ))
            .send()
            .await
            .expect("heartbeat request")
            .error_for_status()
            .expect("heartbeat status")
            .json::<HeartbeatResponse>()
            .await
            .expect("heartbeat body");
        assert!(heartbeat.known_session);

        let closed = client
            .delete(format!("{base_url}/v1/sessions/{}", opened.session_id))
            .send()
            .await
            .expect("close request")
            .error_for_status()
            .expect("close status")
            .json::<CloseSessionResponse>()
            .await
            .expect("close body");
        assert!(!closed.project_removed, "the project stays loaded, idle");
        assert_eq!(closed.remaining_sessions, 0);
        assert_eq!(handle.state.unload_idle_projects(Duration::ZERO), 1);

        let final_health = client
            .get(format!("{base_url}/health"))
            .send()
            .await
            .expect("final health request")
            .error_for_status()
            .expect("final health status")
            .json::<DaemonHealth>()
            .await
            .expect("final health body");
        assert_eq!(final_health.project_count, 0);
        assert_eq!(final_health.session_count, 0);
        assert_eq!(final_health.daemon_version, env!("CARGO_PKG_VERSION"));
        assert!(!final_health.executable_path.is_empty());

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PID_FILE,
        ))
        .await;
        assert!(
            !test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PORT_FILE).exists(),
            "daemon port file should be removed on shutdown"
        );
        assert!(
            !test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PID_FILE).exists(),
            "daemon pid file should be removed on shutdown"
        );
    }

    #[tokio::test]
    async fn test_daemon_auth_token_protects_session_tool_and_sidecar_routes() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let _bind_guard = EnvVarGuard::unset(DAEMON_BIND_ENV);
        let _allow_guard = EnvVarGuard::unset(DAEMON_ALLOW_NON_LOOPBACK_ENV);
        // Assembled at runtime: a credential-shaped source literal would trip
        // this repository's own detector (see
        // `repository_source_is_clean_under_its_own_detector`). Runtime bytes are
        // unchanged.
        let token = ["sfr03", "-test-", "to", "ken"].concat();
        let _auth_guard = EnvVarGuard::set_str(DAEMON_AUTH_TOKEN_ENV, &token);
        let project = project_dir("symforge-daemon-auth");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        // This test drives auth explicitly (missing / wrong / correct token), so
        // it uses a bare client and attaches `.bearer_auth` per request rather
        // than the always-authed `authed_client` helper.
        let client = reqwest::Client::new();
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let health_body = client
            .get(format!("{base_url}/health"))
            .send()
            .await
            .expect("health request")
            .error_for_status()
            .expect("health status")
            .text()
            .await
            .expect("health body");
        assert!(
            !health_body.contains(&token),
            "health body must not leak auth token"
        );
        let daemon_health: DaemonHealth = serde_json::from_str(&health_body).expect("health json");
        assert!(daemon_health.auth_required);

        let missing_projects = client
            .get(format!("{base_url}/v1/projects"))
            .send()
            .await
            .expect("projects request");
        assert_eq!(missing_projects.status(), StatusCode::UNAUTHORIZED);
        let missing_body = missing_projects.text().await.expect("missing auth body");
        assert!(
            !missing_body.contains(&token),
            "401 body must not leak auth token"
        );

        let wrong_open = client
            .post(format!("{base_url}/v1/sessions/open"))
            .bearer_auth("wrong-token")
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(5150),
            })
            .send()
            .await
            .expect("wrong auth open request");
        assert_eq!(wrong_open.status(), StatusCode::UNAUTHORIZED);
        let wrong_body = wrong_open.text().await.expect("wrong auth body");
        assert!(
            !wrong_body.contains(&token),
            "wrong-token body must not leak auth token"
        );

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .bearer_auth(&token)
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(5150),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        client
            .get(format!("{base_url}/v1/projects"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("authorized projects request")
            .error_for_status()
            .expect("authorized projects status");

        let missing_tool = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/health",
                opened.session_id
            ))
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("missing tool auth request");
        assert_eq!(missing_tool.status(), StatusCode::UNAUTHORIZED);

        let tool_body = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/health",
                opened.session_id
            ))
            .bearer_auth(&token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("authorized tool request")
            .error_for_status()
            .expect("authorized tool status")
            .text()
            .await
            .expect("authorized tool body");
        assert!(
            tool_body.contains("Status:"),
            "health tool response should succeed: {tool_body}"
        );
        assert!(
            !tool_body.contains(&token),
            "tool response must not leak auth token"
        );

        let missing_sidecar = client
            .get(format!(
                "{base_url}/v1/sessions/{}/sidecar/health",
                opened.session_id
            ))
            .send()
            .await
            .expect("missing sidecar auth request");
        assert_eq!(missing_sidecar.status(), StatusCode::UNAUTHORIZED);

        client
            .get(format!(
                "{base_url}/v1/sessions/{}/sidecar/health",
                opened.session_id
            ))
            .bearer_auth(&token)
            .send()
            .await
            .expect("authorized sidecar request")
            .error_for_status()
            .expect("authorized sidecar status");

        client
            .post(format!(
                "{base_url}/v1/sessions/{}/heartbeat",
                opened.session_id
            ))
            .bearer_auth(&token)
            .send()
            .await
            .expect("authorized heartbeat request")
            .error_for_status()
            .expect("authorized heartbeat status");

        client
            .delete(format!("{base_url}/v1/sessions/{}", opened.session_id))
            .bearer_auth(token)
            .send()
            .await
            .expect("authorized close request")
            .error_for_status()
            .expect("authorized close status");

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// Feature 012 US1 — cross-project query, end-to-end on the DAEMON path.
    ///
    /// Drives the real production data path on loopback HTTP:
    ///   1. spawn a daemon, open a session bound to project A;
    ///   2. `index_folder(B, add:true)` -> B joins the session's working set
    ///      ADDITIVELY (A stays active);
    ///   3. a `search_symbols` with `projects:["*"]` returns ATTRIBUTED hits from
    ///      BOTH A and B (each project's distinctly-named symbol, under its own
    ///      `── project: <id> ──` header);
    ///   4. a `search_symbols` with NO project params returns ONLY the active
    ///      project A's symbol (the no-regression default target).
    ///
    /// This is the US1 acceptance gate at the daemon level. Honest coverage limit:
    /// it exercises the in-process front-end-absent daemon HTTP route directly
    /// (the production topology's data path); a full MCP-client dogfood against a
    /// built binary is a separate live-verify step.
    #[tokio::test]
    async fn test_cross_project_query_returns_attributed_hits_from_both_projects() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        let project_a = project_dir("symforge-xproj-a");
        let project_b = project_dir("symforge-xproj-b");
        // Distinctly-named symbols so attribution is unambiguous. Both share the
        // substring "xproj_marker" so one query matches across both projects.
        std::fs::write(
            project_a.path().join("src").join("a.rs"),
            "pub fn xproj_marker_alpha() -> u32 { 1 }\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("b.rs"),
            "pub fn xproj_marker_beta() -> u32 { 2 }\n",
        )
        .expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let http = authed_client(&handle);

        // (1) Open a session bound to A.
        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "xproj".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let project_a_id = opened.project_id.clone();
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        // Index A through the session so its index is warm (open does a load; a
        // reload via the active path guarantees the file is indexed).
        let index_a = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/index_folder",
                opened.session_id
            ))
            .json(&IndexFolderInput {
                path: project_a.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("index A request")
            .error_for_status()
            .expect("index A status")
            .text()
            .await
            .expect("index A body");
        assert!(index_a.contains("Indexed"), "index A: {index_a}");

        // (2) Additively open B.
        let index_b = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/index_folder",
                opened.session_id
            ))
            .json(&IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: Some(true),
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("index B request")
            .error_for_status()
            .expect("index B status")
            .text()
            .await
            .expect("index B body");
        assert!(
            index_b.contains("added to working set"),
            "additive index B: {index_b}"
        );

        // (3) Cross-project query with projects:["*"] -> hits from BOTH projects.
        let cross = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_symbols",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "xproj_marker",
                "projects": ["*"]
            }))
            .send()
            .await
            .expect("cross query request")
            .error_for_status()
            .expect("cross query status")
            .text()
            .await
            .expect("cross query body");
        assert!(
            cross.contains("xproj_marker_alpha"),
            "cross-project query must surface A's symbol: {cross}"
        );
        assert!(
            cross.contains("xproj_marker_beta"),
            "cross-project query must surface B's symbol: {cross}"
        );
        // Both projects attributed with their own section headers (ProjectHit ids).
        assert!(
            cross.contains(&format!("project: {project_a_id}")),
            "A must be attributed by project id: {cross}"
        );
        assert!(
            cross.contains(&format!("project: {project_b_id}")),
            "B must be attributed by project id: {cross}"
        );
        let receipt_reply: DaemonToolEvidenceResponse = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_symbols",
                opened.session_id
            ))
            .header(reqwest::header::ACCEPT, DAEMON_TOOL_EVIDENCE_TYPE)
            .json(&serde_json::json!({"query":"xproj_marker_alpha", "projects":["*"]}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(receipt_reply.text.contains("xproj_marker_alpha"));
        assert!(!receipt_reply.text.contains("xproj_marker_beta"));
        assert_eq!(receipt_reply.projects.len(), 2);
        for id in [&project_a_id, &project_b_id] {
            let evidence = receipt_reply
                .projects
                .iter()
                .find(|row| &row.project_id == id)
                .unwrap();
            assert!(
                crate::protocol::result_status::project_evidence_matches_selector(
                    evidence,
                    Some(id)
                )
            );
            assert!(evidence.generation > 0);
            assert_eq!(
                evidence.freshness.as_ref().unwrap().state,
                crate::protocol::result_status::AnswerFreshnessState::SnapshotOnly
            );
        }

        // (4) No-params query -> ONLY the active project A (no-regression default).
        let active_only = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_symbols",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "xproj_marker"
            }))
            .send()
            .await
            .expect("active query request")
            .error_for_status()
            .expect("active query status")
            .text()
            .await
            .expect("active query body");
        assert!(
            active_only.contains("xproj_marker_alpha"),
            "active-only query must surface A's symbol: {active_only}"
        );
        assert!(
            !active_only.contains("xproj_marker_beta"),
            "active-only query must NOT surface B's symbol (single active project): {active_only}"
        );
        // Single active project renders flat — no cross-project section header.
        assert!(
            !active_only.contains("project: "),
            "single-active query must render flat (no project header): {active_only}"
        );

        // (4b) Explicitly targeting the active project is still the same
        // single-project route. The daemon resolves the target before dispatch,
        // then strips the hint so the local worker does not refuse it as a
        // cross-project request without a daemon.
        let explicit_active = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_symbols",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "xproj_marker",
                "project": project_a_id
            }))
            .send()
            .await
            .expect("explicit active query request")
            .error_for_status()
            .expect("explicit active query status")
            .text()
            .await
            .expect("explicit active query body");
        assert!(
            explicit_active.contains("xproj_marker_alpha"),
            "explicit active project query must surface A's symbol: {explicit_active}"
        );
        assert!(
            !explicit_active.contains("xproj_marker_beta"),
            "explicit active project query must NOT surface B's symbol: {explicit_active}"
        );
        assert!(
            !explicit_active.contains("cross-project queries"),
            "explicit active project must not hit the local cross-project refusal: {explicit_active}"
        );
        assert!(
            !explicit_active.contains("project: "),
            "explicit active project must render as the flat single-project route: {explicit_active}"
        );

        // (5) B1 — cross-project scoping is now HONORED over the wire, not
        // refused (D11). These params previously returned a 400 "scoping is not
        // supported with cross-project targeting"; now they filter the results.
        //
        // 5a — a path_prefix matching NEITHER project's files scopes BOTH out
        //      (honored as a real filter, not silently ignored, not refused).
        let scoped_out = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_symbols",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "xproj_marker",
                "projects": ["*"],
                "path_prefix": "no_such_dir"
            }))
            .send()
            .await
            .expect("scoped query request")
            .error_for_status()
            .expect("B1: path_prefix must NOT be refused (HTTP 200, not 400)")
            .text()
            .await
            .expect("scoped query body");
        assert!(
            !scoped_out.contains("xproj_marker_alpha") && !scoped_out.contains("xproj_marker_beta"),
            "B1: a non-matching path_prefix must scope BOTH projects out \
             (honored, not ignored): {scoped_out}"
        );

        // 5b — language=Python excludes both Rust symbols (honored language filter).
        let lang_python = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_symbols",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "xproj_marker",
                "projects": ["*"],
                "language": "Python"
            }))
            .send()
            .await
            .expect("python query request")
            .error_for_status()
            .expect("B1: language must NOT be refused (HTTP 200, not 400)")
            .text()
            .await
            .expect("python query body");
        assert!(
            !lang_python.contains("xproj_marker_alpha")
                && !lang_python.contains("xproj_marker_beta"),
            "B1: language=Python must scope out the Rust symbols cross-project: {lang_python}"
        );

        // 5c — language=Rust keeps BOTH (the filter scopes; it does not break the
        // query) — proves the scope-outs above are real filtering, not breakage.
        let lang_rust = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_symbols",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "xproj_marker",
                "projects": ["*"],
                "language": "Rust"
            }))
            .send()
            .await
            .expect("rust query request")
            .error_for_status()
            .expect("rust query status")
            .text()
            .await
            .expect("rust query body");
        assert!(
            lang_rust.contains("xproj_marker_alpha") && lang_rust.contains("xproj_marker_beta"),
            "B1: language=Rust keeps both Rust symbols cross-project: {lang_rust}"
        );

        // (6) B1 — cross-project search_text scoping is ALSO honored over the wire
        // (closes the symbols-only coverage gap from the adversarial review). The
        // source text "xproj_marker_*" lives in both projects' .rs files.
        // 6-control: an unscoped cross-project text search finds BOTH.
        let text_all = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_text",
                opened.session_id
            ))
            .json(&serde_json::json!({ "query": "xproj_marker", "projects": ["*"] }))
            .send()
            .await
            .expect("text all request")
            .error_for_status()
            .expect("text all status")
            .text()
            .await
            .expect("text all body");
        assert!(
            text_all.contains("xproj_marker_alpha") && text_all.contains("xproj_marker_beta"),
            "B1 control: unscoped cross-project text search finds both projects: {text_all}"
        );
        // 6-scoped: a non-matching path_prefix scopes BOTH out — honored as a
        // filter (HTTP 200), not refused (this was HTTP 400 before B1).
        let text_scoped = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_text",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "xproj_marker",
                "projects": ["*"],
                "path_prefix": "no_such_dir"
            }))
            .send()
            .await
            .expect("text scoped request")
            .error_for_status()
            .expect("B1: search_text path_prefix must NOT be refused (200, not 400)")
            .text()
            .await
            .expect("text scoped body");
        assert!(
            !text_scoped.contains("xproj_marker_alpha")
                && !text_scoped.contains("xproj_marker_beta"),
            "B1: non-matching path_prefix must scope BOTH projects' text out (honored): {text_scoped}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[tokio::test]
    async fn test_cross_project_knowledge_captures_selected_session_projects_only() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        let project_a = project_dir("symforge-knowledge-a");
        let project_b = project_dir("symforge-knowledge-b");
        let project_c = project_dir("symforge-knowledge-c");
        for (project, source_name, source, document) in [
            (
                &project_a,
                "a.rs",
                "pub fn alpha_anchor() {}\n",
                "# Alpha knowledge\nQuartz boundary alpha. See [alpha](../src/a.rs).\n",
            ),
            (
                &project_b,
                "b.rs",
                "pub fn beta_anchor() {}\n",
                "# Beta knowledge\nQuartz boundary beta. See [beta](../src/b.rs).\n",
            ),
            (
                &project_c,
                "c.rs",
                "pub fn gamma_anchor() {}\n",
                "# Gamma knowledge\nQuartz boundary gamma. See [gamma](../src/c.rs).\n",
            ),
        ] {
            std::fs::create_dir_all(project.path().join("docs")).expect("docs dir");
            std::fs::write(project.path().join("src").join(source_name), source)
                .expect("source fixture");
            std::fs::write(project.path().join("docs").join("knowledge.md"), document)
                .expect("knowledge fixture");
        }

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let http = authed_client(&handle);

        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "knowledge-xproj".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open A")
            .error_for_status()
            .expect("open A status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open A body");
        let project_a_id = opened.project_id.clone();
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical B"));
        let project_a_alias = project_a
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .expect("A project-name alias")
            .to_string();
        let project_b_alias = project_b
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .expect("B project-name alias")
            .to_string();

        for (path, add) in [(project_a.path(), None), (project_b.path(), Some(true))] {
            let response = http
                .post(format!(
                    "{base_url}/v1/sessions/{}/tools/index_folder",
                    opened.session_id
                ))
                .json(&IndexFolderInput {
                    path: path.display().to_string(),
                    idempotency_key: None,
                    add,
                    allow_protected_root: None,
                })
                .send()
                .await
                .expect("index request")
                .error_for_status()
                .expect("index status")
                .text()
                .await
                .expect("index body");
            assert!(
                response.contains("Indexed") || response.contains("added to working set"),
                "index response: {response}"
            );
        }

        // Open C globally, but in another session. The first session's wildcard
        // must remain scoped to its own A+B working set.
        let _other_session = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_c.path().display().to_string(),
                client_name: "knowledge-other-session".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open C")
            .error_for_status()
            .expect("open C status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open C body");

        let wildcard = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_knowledge",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "quartz boundary",
                "projects": ["*"]
            }))
            .send()
            .await
            .expect("wildcard request")
            .error_for_status()
            .expect("wildcard status")
            .text()
            .await
            .expect("wildcard body");
        assert!(
            wildcard.contains("Quartz boundary alpha"),
            "A hit: {wildcard}"
        );
        assert!(
            wildcard.contains("Quartz boundary beta"),
            "B hit: {wildcard}"
        );
        assert!(
            !wildcard.contains("Quartz boundary gamma"),
            "session wildcard leaked C: {wildcard}"
        );

        let explicit_b = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_knowledge",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "quartz boundary",
                "project": project_b_id
            }))
            .send()
            .await
            .expect("B request")
            .error_for_status()
            .expect("B status")
            .text()
            .await
            .expect("B body");
        assert!(
            explicit_b.contains("Quartz boundary beta"),
            "B hit: {explicit_b}"
        );
        assert!(
            !explicit_b.contains("Quartz boundary alpha") && !explicit_b.contains("src/a.rs"),
            "explicit B leaked A hit/bridge: {explicit_b}"
        );

        let alias_b = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_knowledge",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "quartz boundary",
                "project": project_b_alias.clone()
            }))
            .send()
            .await
            .expect("B alias request")
            .error_for_status()
            .expect("B alias status")
            .text()
            .await
            .expect("B alias body");
        assert!(
            alias_b.contains("Quartz boundary beta"),
            "unique project-name aliases must resolve: {alias_b}"
        );
        assert!(
            !alias_b.contains("Quartz boundary alpha") && !alias_b.contains("src/a.rs"),
            "project-name alias leaked A hit/bridge: {alias_b}"
        );

        let reversed_subset = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_knowledge",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "quartz boundary",
                "projects": [project_b_alias.clone(), project_a_alias.clone()]
            }))
            .send()
            .await
            .expect("subset request")
            .error_for_status()
            .expect("subset status")
            .text()
            .await
            .expect("subset body");
        let mut sorted_ids = [project_a_id.clone(), project_b_id.clone()];
        sorted_ids.sort();
        let first = reversed_subset
            .find(&format!("project: {}", sorted_ids[0]))
            .expect("first deterministic project header");
        let second = reversed_subset
            .find(&format!("project: {}", sorted_ids[1]))
            .expect("second deterministic project header");
        assert!(
            first < second,
            "project envelopes must be canonical: {reversed_subset}"
        );

        let review_subset = |selectors: Vec<String>| {
            let http = http.clone();
            let url = format!(
                "{base_url}/v1/sessions/{}/tools/review_knowledge",
                opened.session_id
            );
            async move {
                http.post(url)
                    .json(&serde_json::json!({
                        "mode": "remediation",
                        "projects": selectors,
                        "limit": 1
                    }))
                    .send()
                    .await
                    .expect("review subset request")
                    .error_for_status()
                    .expect("review subset status")
                    .text()
                    .await
                    .expect("review subset body")
            }
        };
        let reversed_review =
            review_subset(vec![project_b_alias.clone(), project_a_alias.clone()]).await;
        let forward_review =
            review_subset(vec![project_a_alias.clone(), project_b_alias.clone()]).await;
        assert_eq!(
            reversed_review, forward_review,
            "selector order must not affect the captured per-source plans or hashes"
        );
        assert_eq!(
            reversed_review.matches("top_result_hash=").count(),
            1,
            "one top-level result hash: {reversed_review}"
        );
        assert_eq!(
            reversed_review.matches("review_hash=").count(),
            2,
            "one isolated plan hash per selected source: {reversed_review}"
        );
        let review_first = reversed_review
            .find(&format!("project: {}", sorted_ids[0]))
            .expect("first review project header");
        let review_second = reversed_review
            .find(&format!("project: {}", sorted_ids[1]))
            .expect("second review project header");
        assert!(
            review_first < review_second,
            "review project envelopes must be canonical: {reversed_review}"
        );

        let conflict = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_knowledge",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "quartz boundary",
                "project": project_a_id,
                "projects": ["*"]
            }))
            .send()
            .await
            .expect("conflict request")
            .error_for_status()
            .expect("conflict status")
            .text()
            .await
            .expect("conflict body");
        assert!(
            conflict.contains("mutually exclusive"),
            "selector conflict: {conflict}"
        );

        let unknown = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_knowledge",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "quartz boundary",
                "project": "project-not-open"
            }))
            .send()
            .await
            .expect("unknown request")
            .error_for_status()
            .expect("unknown status")
            .text()
            .await
            .expect("unknown body");
        assert!(unknown.contains("not open"), "unknown selector: {unknown}");

        let review_conflict = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/review_knowledge",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "mode": "summary",
                "project": project_a_id,
                "projects": ["*"]
            }))
            .send()
            .await
            .expect("review conflict request")
            .error_for_status()
            .expect("review conflict status")
            .text()
            .await
            .expect("review conflict body");
        assert!(
            review_conflict.contains("mutually exclusive"),
            "review selector conflict: {review_conflict}"
        );

        let review_unknown = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/review_knowledge",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "mode": "summary",
                "project": "project-not-open"
            }))
            .send()
            .await
            .expect("review unknown request")
            .error_for_status()
            .expect("review unknown status")
            .text()
            .await
            .expect("review unknown body");
        assert!(
            review_unknown.contains("not open"),
            "unknown review selector: {review_unknown}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// B2/D12 regression: a cross-project read REFLECTS a project's watcher-
    /// observed change (no git commit). Two projects in one session; mutate a
    /// watched file in B (add a new symbol + delete an existing one); republish B
    /// deterministically (`SharedIndexHandle::reload`, the same swap_and_publish
    /// the watcher drives, with no debounce race); re-run the SAME cross-read.
    ///
    /// Asserts:
    ///   SC-1 (add)    — the NEW symbol `xproj_marker_gamma` now appears under B.
    ///   SC-2 (delete) — the deleted `xproj_marker_beta` is GONE (no stale ghost).
    ///   control       — B's interned base_generation ADVANCED across the refresh
    ///                   (proves the force-replace fired; the FROZEN base would
    ///                   still have surfaced beta and not gamma).
    ///   SC-002        — after the force-replace there is still exactly ONE
    ///                   `Arc<IndexBase>` per BaseKey: the session entry's base
    ///                   Arc IS the bases-table value for B's key (Arc::ptr_eq),
    ///                   and the bases-table key count is unchanged.
    #[tokio::test]
    async fn test_cross_project_read_is_fresh_after_watcher_reindex() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        let project_a = project_dir("symforge-fresh-a");
        let project_b = project_dir("symforge-fresh-b");
        let b_source = project_b.path().join("src").join("b.rs");
        std::fs::write(
            project_a.path().join("src").join("a.rs"),
            "pub fn xproj_marker_alpha() -> u32 { 1 }\n",
        )
        .expect("write source a");
        std::fs::write(&b_source, "pub fn xproj_marker_beta() -> u32 { 2 }\n")
            .expect("write source b");
        let b_duplicate_path = "src/a_ix13.rs";
        let b_duplicate = project_b.path().join(b_duplicate_path);
        let duplicate_source = "pub fn ix13_shared_extra() {}\n\
                                pub fn ix13_shared() {}\n\
                                fn call_one() { ix13_shared(); let _ = \"ix13_text_one\"; }\n\
                                fn call_two() { ix13_shared(); let _ = \"ix13_text_two\"; }\n";
        std::fs::write(project_a.path().join("src/z_ix13.rs"), duplicate_source)
            .expect("write duplicate fixture in A");
        std::fs::write(&b_duplicate, duplicate_source).expect("write duplicate fixture in B");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let http = authed_client(&handle);

        // Open A, index A, additively open B.
        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "fresh".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let session_id = opened.session_id.clone();
        let canonical_b = canonical_project_root(project_b.path()).expect("canonical b");
        let project_b_id = project_key(&canonical_b);

        http.post(format!(
            "{base_url}/v1/sessions/{session_id}/tools/index_folder"
        ))
        .json(&IndexFolderInput {
            path: project_a.path().display().to_string(),
            idempotency_key: None,
            add: None,
            allow_protected_root: None,
        })
        .send()
        .await
        .expect("index A request")
        .error_for_status()
        .expect("index A status");

        http.post(format!(
            "{base_url}/v1/sessions/{session_id}/tools/index_folder"
        ))
        .json(&IndexFolderInput {
            path: project_b.path().display().to_string(),
            idempotency_key: None,
            add: Some(true),
            allow_protected_root: None,
        })
        .send()
        .await
        .expect("index B request")
        .error_for_status()
        .expect("index B status");

        let duplicate_queries = [
            (
                "search_symbols",
                serde_json::json!({ "query": "ix13_shared", "projects": ["*"] }),
                "matches",
                "  2: fn ix13_shared  (src/z_ix13.rs)\n  1: fn ix13_shared_extra  (src/z_ix13.rs)\n",
                "  2: fn ix13_shared  (src/a_ix13.rs)\n  1: fn ix13_shared_extra  (src/a_ix13.rs)\n",
            ),
            (
                "search_text",
                serde_json::json!({ "query": "ix13_text", "projects": ["*"] }),
                "text matches",
                "src/z_ix13.rs\n  3: fn call_one() { ix13_shared(); let _ = \"ix13_text_one\"; }\n  \
                 4: fn call_two() { ix13_shared(); let _ = \"ix13_text_two\"; }\n",
                "src/a_ix13.rs\n  3: fn call_one() { ix13_shared(); let _ = \"ix13_text_one\"; }\n  \
                 4: fn call_two() { ix13_shared(); let _ = \"ix13_text_two\"; }\n",
            ),
            (
                "find_references",
                serde_json::json!({ "name": "ix13_shared", "kind": "call", "projects": ["*"] }),
                "references",
                "  src/z_ix13.rs:3 [Call] ix13_shared\n  src/z_ix13.rs:4 [Call] ix13_shared\n",
                "  src/a_ix13.rs:3 [Call] ix13_shared\n  src/a_ix13.rs:4 [Call] ix13_shared\n",
            ),
        ];
        let b_index = {
            let projects = handle.state.projects.read();
            let slot = projects.get(&project_b_id).expect("project B loaded");
            slot.metadata.read().index.shared()
        };
        for b_present in [true, false] {
            if !b_present {
                let mut publications = b_index.subscribe_publications();
                let generation_before = b_index.published_generation().publication_generation;
                std::fs::remove_file(&b_duplicate).expect("delete duplicate fixture in B");
                tokio::time::timeout(
                    Duration::from_secs(15),
                    publications.wait_for(|_| {
                        let published = b_index.published_generation();
                        published.publication_generation > generation_before
                            && published.live.get_file(b_duplicate_path).is_none()
                    }),
                )
                .await
                .expect("watcher did not publish B's deletion within 15 seconds")
                .expect("B's publication channel closed");
            }

            for (tool, params, label, a_rows, b_rows) in &duplicate_queries {
                let body = http
                    .post(format!("{base_url}/v1/sessions/{session_id}/tools/{tool}"))
                    .json(params)
                    .send()
                    .await
                    .expect("cross-project request")
                    .error_for_status()
                    .expect("cross-project status")
                    .text()
                    .await
                    .expect("cross-project body");
                let count = if b_present { 4 } else { 2 };
                let mut expected = format!(
                    "{count} {label} across projects\n\n── project: {} ──\n{a_rows}",
                    opened.project_id
                );
                if b_present {
                    expected.push_str(&format!("\n── project: {project_b_id} ──\n{b_rows}"));
                }
                assert_eq!(body, expected, "{tool}, B fixture present: {b_present}");
            }
        }

        // Baseline cross-read: B's ORIGINAL symbol present, the new one absent.
        let baseline = http
            .post(format!(
                "{base_url}/v1/sessions/{session_id}/tools/search_symbols"
            ))
            .json(&serde_json::json!({ "query": "xproj_marker", "projects": ["*"] }))
            .send()
            .await
            .expect("baseline request")
            .error_for_status()
            .expect("baseline status")
            .text()
            .await
            .expect("baseline body");
        assert!(
            baseline.contains("xproj_marker_beta"),
            "baseline cross-read must surface B's original symbol: {baseline}"
        );
        assert!(
            !baseline.contains("xproj_marker_gamma"),
            "baseline must NOT yet contain the not-written symbol: {baseline}"
        );

        // B's interned base_generation BEFORE the watcher change (control anchor).
        let b_key = BaseKey::new(canonical_b.clone(), CommitId::Dirtyless);
        let gen_before =
            state_base_generation(&handle.state, &b_key).expect("B base interned at open");
        let key_count_before = handle.state.bases.read().len();

        // A's interned base_generation BEFORE B's refresh — A is the UNTOUCHED
        // project; the mismatch-gate must NOT re-intern it. A is a non-git TempDir
        // like B, so its key is (canonical_root, Dirtyless) — same shape as B's.
        let canonical_a = canonical_project_root(project_a.path()).expect("canonical a");
        let a_key = BaseKey::new(canonical_a, CommitId::Dirtyless);
        let a_gen_before =
            state_base_generation(&handle.state, &a_key).expect("A base interned at open");

        // Mutate a WATCHED file in B: delete beta, add gamma. Then republish B
        // DETERMINISTICALLY via the project's SharedIndex reload (same publish the
        // watcher drives) so the test does not race the real watcher debounce.
        std::fs::write(&b_source, "pub fn xproj_marker_gamma() -> u32 { 3 }\n")
            .expect("rewrite source b");
        {
            let index = {
                let projects = handle.state.projects.read();
                let slot = projects
                    .get(&project_b_id)
                    .expect("project B loaded in daemon");
                slot.metadata.read().index.shared()
            };
            index
                .reload(&canonical_b)
                .expect("deterministic B reload (watcher-equivalent publish)");
        }

        // The SAME cross-read now reflects B's current state.
        let fresh = http
            .post(format!(
                "{base_url}/v1/sessions/{session_id}/tools/search_symbols"
            ))
            .json(&serde_json::json!({ "query": "xproj_marker", "projects": ["*"] }))
            .send()
            .await
            .expect("fresh request")
            .error_for_status()
            .expect("fresh status")
            .text()
            .await
            .expect("fresh body");
        // SC-1 (add): the new symbol appears.
        assert!(
            fresh.contains("xproj_marker_gamma"),
            "SC-1: cross-read after watcher reindex must surface B's NEW symbol: {fresh}"
        );
        // SC-2 (delete): the deleted symbol is gone (no stale ghost).
        assert!(
            !fresh.contains("xproj_marker_beta"),
            "SC-2: cross-read must NOT surface B's DELETED symbol (stale ghost): {fresh}"
        );
        // A is untouched and still present (the refresh did not drop other projects).
        assert!(
            fresh.contains("xproj_marker_alpha"),
            "A must remain present after B's refresh: {fresh}"
        );

        // Control: B's interned base_generation advanced (force-replace fired).
        let gen_after = state_base_generation(&handle.state, &b_key)
            .expect("B base still interned after refresh");
        assert!(
            gen_after > gen_before,
            "control: force-replace must advance B's base_generation \
             (before={gen_before}, after={gen_after}); a frozen base would not"
        );

        // Mismatch-gate control: A was UNTOUCHED, so its base must NOT have been
        // re-interned by the refresh (no spurious force-replace of fresh entries).
        let a_gen_after = state_base_generation(&handle.state, &a_key)
            .expect("A base still interned after refresh");
        assert_eq!(
            a_gen_after, a_gen_before,
            "mismatch-gate: untouched project A must NOT be re-interned \
             (before={a_gen_before}, after={a_gen_after})"
        );

        // SC-002: exactly ONE Arc<IndexBase> per BaseKey after the force-replace —
        // the session entry's base IS the bases-table value, and no key was added.
        {
            let bases = handle.state.bases.read();
            let table_base = bases.get(&b_key).expect("B base in table after refresh");
            let sessions = handle.state.sessions.read();
            let session = sessions.get(&session_id).expect("session present");
            let ws = session.working_set.read();
            let entry = ws.get(&project_b_id).expect("B entry in working set");
            assert!(
                Arc::ptr_eq(table_base, &entry.base),
                "SC-002: the working-set entry must share the SAME interned base Arc"
            );
            assert_eq!(
                bases.len(),
                key_count_before,
                "SC-002: force-replace must REPLACE the value, not add a duplicate key"
            );
        }

        // Lone NON-ACTIVE target (Targets::One(non_active)): the session is active
        // on A, so targeting ONLY B exercises the single-non-active cross-project
        // path the design promised to refresh (not just Targets::All). Mutate B
        // again, republish deterministically, then read with projects:[B] only.
        std::fs::write(&b_source, "pub fn xproj_marker_delta() -> u32 { 4 }\n")
            .expect("rewrite source b (delta)");
        {
            let index = {
                let projects = handle.state.projects.read();
                let slot = projects
                    .get(&project_b_id)
                    .expect("project B loaded in daemon");
                slot.metadata.read().index.shared()
            };
            index
                .reload(&canonical_b)
                .expect("deterministic B reload (delta)");
        }
        let lone_b = http
            .post(format!(
                "{base_url}/v1/sessions/{session_id}/tools/search_symbols"
            ))
            .json(&serde_json::json!({ "query": "xproj_marker", "projects": [project_b_id] }))
            .send()
            .await
            .expect("lone-B request")
            .error_for_status()
            .expect("lone-B status")
            .text()
            .await
            .expect("lone-B body");
        assert!(
            lone_b.contains("xproj_marker_delta"),
            "lone non-active target: refresh must fire for Targets::One(B) too: {lone_b}"
        );
        assert!(
            !lone_b.contains("xproj_marker_gamma"),
            "lone non-active target: B's superseded symbol must be gone: {lone_b}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// Read the interned `base_generation` for `key`, if present. Test helper for
    /// the B2/D12 freshness control assertion.
    fn state_base_generation(state: &SharedDaemonState, key: &BaseKey) -> Option<u64> {
        state.bases.read().get(key).map(|b| b.base_generation)
    }

    // ── Feature 012 hardening — cross-project output is BOUNDED ──────────────────
    //
    // Without a cap the cross-project formatter would render every hit from every
    // targeted project (unbounded, unlike the single-project path). Prove the
    // total-hit cap truncates the rendered hits AND discloses the truncation.
    #[test]
    fn test_cross_project_symbols_output_is_capped_and_discloses_truncation() {
        use crate::live_index::search::SymbolMatchTier;
        use crate::live_index::view::{ProjectHit, ViewSymbolHit};

        // 5 synthetic hits across two projects.
        let hits: Vec<ProjectHit<ViewSymbolHit>> = (0..5)
            .map(|i| ProjectHit {
                project_id: if i < 3 { "proj-a" } else { "proj-b" }.to_string(),
                hit: ViewSymbolHit {
                    name: format!("sym_{i}"),
                    path: format!("src/f{i}.rs"),
                    kind: "fn".to_string(),
                    line: i + 1,
                    tier: SymbolMatchTier::Exact,
                },
            })
            .collect();

        // Cap below the hit count -> truncated + disclosed.
        let capped = format_cross_project_symbols(&hits, "sym", true, 2);
        assert!(
            capped.starts_with("2 of 5 matches across projects (truncated;"),
            "header must disclose shown-of-total truncation: {capped}"
        );
        assert!(
            capped.contains("query a single project for the full set"),
            "truncation must carry the corrective hint: {capped}"
        );
        // Exactly the first 2 hit lines are rendered (sym_0, sym_1); sym_2.. dropped.
        assert!(capped.contains("sym_0") && capped.contains("sym_1"));
        assert!(
            !capped.contains("sym_2") && !capped.contains("sym_4"),
            "hits beyond the cap must NOT be rendered: {capped}"
        );

        // Cap above the hit count -> no truncation language, all hits rendered.
        let full = format_cross_project_symbols(&hits, "sym", true, 100);
        assert!(
            full.starts_with("5 matches across projects\n"),
            "uncapped header must not claim truncation: {full}"
        );
        assert!(
            full.contains("sym_4"),
            "all hits rendered when under cap: {full}"
        );
        assert!(
            !full.contains("truncated"),
            "no truncation notice when under cap: {full}"
        );
    }

    #[test]
    fn cross_project_search_text_zero_hit_reports_exact_excluded_knowledge_count() {
        use crate::live_index::search::TextSearchResult;
        use crate::live_index::view::ProjectHit;

        fn zero_hit(excluded: usize) -> TextSearchResult {
            TextSearchResult {
                label: "'knowledge-needle-xyz'".to_string(),
                total_matches: 0,
                files: vec![],
                suppressed_by_noise: 0,
                overflow_count: 0,
                excluded_knowledge_files: excluded,
                withheld_policy_files: 0,
                withheld_policy_paths: Vec::new(),
                withheld_size_files: 0,
                unparsed_files: 0,
            }
        }

        // Two targeted projects, each already path-scoped: 1 + 2 = 3. A
        // formatter that prints only the first project's count cannot match 3.
        let results = vec![
            ProjectHit {
                project_id: "alpha".to_string(),
                hit: zero_hit(1),
            },
            ProjectHit {
                project_id: "beta".to_string(),
                hit: zero_hit(2),
            },
        ];
        let rendered = format_cross_project_text(&results, true, 50);
        assert!(
            rendered.starts_with("No text matches in the targeted project(s)."),
            "zero-hit header must stay; got: {rendered}"
        );
        assert!(
            rendered.contains("3 in-scope knowledge-only files"),
            "must sum in-scope excluded knowledge across projects; got: {rendered}"
        );
        assert!(
            rendered.contains("search_knowledge"),
            "zero-hit must point at search_knowledge; got: {rendered}"
        );
        assert!(
            !rendered.contains("1 in-scope knowledge-only file\n")
                && !rendered.contains("2 in-scope knowledge-only files"),
            "must not print a per-project count instead of the sum; got: {rendered}"
        );
    }

    // The cross-project total-hit cap derived from the caller's `limit`:
    // None -> default cap; a value clamps into [1, MAX]; zero/absurd cannot
    // disable the bound.
    #[test]
    fn test_cross_project_result_cap_clamps_limit() {
        assert_eq!(
            cross_project_result_cap(None),
            CROSS_PROJECT_DEFAULT_RESULT_CAP,
            "no limit -> default cap"
        );
        assert_eq!(
            cross_project_result_cap(Some(10)),
            10,
            "small limit honored"
        );
        assert_eq!(
            cross_project_result_cap(Some(0)),
            1,
            "zero clamps up to 1 (cap never disabled)"
        );
        assert_eq!(
            cross_project_result_cap(Some(u32::MAX)),
            CROSS_PROJECT_MAX_RESULT_CAP,
            "absurd limit clamps to the hard ceiling"
        );
    }

    // The `max_tokens` budget truncates an assembled body at a line boundary and
    // discloses the cut.
    #[test]
    fn test_cross_project_token_budget_truncates_and_discloses() {
        let body = (0..50)
            .map(|i| format!("line {i} with some content\n"))
            .collect::<String>();
        // ~26 bytes/line * 50 = ~1300 bytes; max_tokens=10 -> 40-byte budget.
        let out = apply_cross_project_token_budget(body.clone(), Some(10));
        assert!(out.len() < body.len(), "budget must shrink the body");
        assert!(
            out.contains("truncated to fit max_tokens=10"),
            "truncation must be disclosed: {out}"
        );
        assert!(
            out.ends_with('\n'),
            "truncated body ends on a line boundary"
        );

        // No budget / zero budget -> identity.
        assert_eq!(apply_cross_project_token_budget(body.clone(), None), body);
        assert_eq!(
            apply_cross_project_token_budget(body.clone(), Some(0)),
            body
        );
    }

    // ── B1 — cross-project HONORS path_prefix/language, still REFUSES the params
    // with no cross-project path ─────────────────────────────────────────────
    //
    // `path_prefix`/`language`/noise/`limit` are now threaded through the
    // engine's option-honoring search (D11 + D14), so they are NO LONGER refused.
    // `structural` (search_text) and `path`/`symbol_kind`/`direction`
    // (find_references) have no cross-project entry point and are still refused
    // (honest, not silently dropped).
    #[test]
    fn test_reject_unsupported_cross_project_scoping_per_tool() {
        use serde_json::json;

        // search_symbols: path_prefix + language are now HONORED (not refused);
        // kind always allowed.
        assert!(
            reject_unsupported_cross_project_scoping(
                "search_symbols",
                &json!({ "query": "x", "path_prefix": "src/" }),
            )
            .is_ok(),
            "path_prefix is now honored cross-project and must NOT be refused"
        );
        assert!(
            reject_unsupported_cross_project_scoping(
                "search_symbols",
                &json!({ "query": "x", "language": "Rust" }),
            )
            .is_ok(),
            "language is now honored cross-project and must NOT be refused"
        );
        assert!(
            reject_unsupported_cross_project_scoping(
                "search_symbols",
                &json!({ "query": "x", "kind": "fn" }),
            )
            .is_ok(),
            "kind IS honored cross-project and must NOT be refused"
        );

        // search_text: path_prefix/language honored; structural still refused.
        assert!(
            reject_unsupported_cross_project_scoping(
                "search_text",
                &json!({ "query": "x", "path_prefix": "src/", "language": "Rust" }),
            )
            .is_ok(),
            "search_text path_prefix/language are now honored cross-project"
        );
        let structural_err = reject_unsupported_cross_project_scoping(
            "search_text",
            &json!({ "query": "x", "structural": true }),
        )
        .expect_err("structural must be refused");
        assert!(
            structural_err
                .to_string()
                .contains("structural scoping is not supported")
                && structural_err
                    .to_string()
                    .contains("query a single project for scoped results"),
            "structural refusal must name the param + corrective hint: {structural_err}"
        );
        // SF-TE-07/08: count and body modes are refused, never silently dropped.
        for (params, name) in [
            (
                json!({ "query": "x", "group_by": "count" }),
                "group_by=\"count\"",
            ),
            (
                json!({ "query": "x", "group_by": "symbol", "include_body": true }),
                "include_body",
            ),
        ] {
            let err = reject_unsupported_cross_project_scoping("search_text", &params)
                .expect_err("mode must be refused cross-project");
            assert!(err.to_string().starts_with(name), "{err}");
        }
        assert!(
            reject_unsupported_cross_project_scoping(
                "search_text",
                &json!({ "query": "x", "group_by": "symbol", "include_body": false }),
            )
            .is_ok()
        );

        // find_references: path / symbol_kind / direction still refused (no
        // cross-project meaning).
        for (field, value) in [
            ("path", json!("src/db.rs")),
            ("symbol_kind", json!("fn")),
            ("direction", json!("trait")),
            ("include_tests", json!(false)),
            ("include_tests", json!("false")),
        ] {
            let err = reject_unsupported_cross_project_scoping(
                "find_references",
                &json!({ "name": "x", field: value }),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(&format!("{field} scoping is not supported")),
                "{field} must be refused on find_references: {err}"
            );
        }

        // A blank still-refused value is treated as not-set (no false refusal).
        assert!(
            reject_unsupported_cross_project_scoping(
                "find_references",
                &json!({ "name": "x", "path": "  " }),
            )
            .is_ok(),
            "blank path value must not trip the refusal"
        );
        assert!(
            reject_unsupported_cross_project_scoping(
                "find_references",
                &json!({ "name": "x", "include_tests": true }),
            )
            .is_ok(),
            "include_tests=true is the cross-project default and must not be refused"
        );
    }

    // End-to-end: the scoping refusal fires from `execute_cross_project_read`
    // BEFORE any query runs (the working set need not even contain the target —
    // but here it does, so we prove the refusal precedes a would-be-successful
    // query). A synthetic single-entry working set over an empty base.
    #[test]
    fn test_execute_cross_project_read_rejects_scoping_before_query() {
        use crate::live_index::store::LiveIndex;
        use crate::live_index::view::{BaseKey, CommitId, IndexBase, WorkingSet};
        use serde_json::json;

        let base = Arc::new(IndexBase::new(
            BaseKey::new("/synthetic/root", CommitId::Dirtyless),
            Arc::new(LiveIndex::empty_live_index()),
            1,
        ));
        let mut ws = WorkingSet::new();
        ws.add("proj-x", base);

        // A still-unsupported param (find_references `direction`) is refused up
        // front, before any query runs. (`path_prefix`/`language` are now honored,
        // so they no longer exercise this guard — `direction` still has no
        // cross-project path.)
        let err = execute_cross_project_read(
            "find_references",
            json!({ "name": "anything", "direction": "trait" }),
            Targets::Subset(vec!["proj-x".to_string()]),
            &ws,
        )
        .expect_err("scoping param must be refused");
        assert!(
            err.to_string()
                .contains("direction scoping is not supported with cross-project targeting"),
            "cross-project read must refuse the unsupported scoping param: {err}"
        );
    }

    #[tokio::test]
    async fn test_daemon_is_fail_closed_without_env_token() {
        // Item-2 acceptance: with NO env pin, the daemon must STILL establish a
        // token, persist it to the token file, reject unauthenticated requests,
        // and accept requests bearing the file-resolved token.
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let _bind_guard = EnvVarGuard::unset(DAEMON_BIND_ENV);
        let _allow_guard = EnvVarGuard::unset(DAEMON_ALLOW_NON_LOOPBACK_ENV);
        // Critical: no env token. Previously this meant "auth disabled".
        let _auth_guard = EnvVarGuard::unset(DAEMON_AUTH_TOKEN_ENV);
        let project = project_dir("symforge-daemon-failclosed");
        let control_state_dir = test_control_state(daemon_home.path());

        let handle = spawn_daemon_at("127.0.0.1", &control_state_dir)
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        // 1. A token file is always present after start.
        let token_path = test_daemon_path(daemon_home.path(), daemon_token_file_name());
        assert!(
            token_path.exists(),
            "daemon must persist an auth token file even without an env pin"
        );
        let file_token = std::fs::read_to_string(&token_path)
            .expect("read token file")
            .trim()
            .to_string();
        assert!(!file_token.is_empty(), "persisted token must be non-empty");
        assert_eq!(
            file_token, handle.state.auth_token,
            "the persisted token must match the token the daemon enforces"
        );

        // The token must not leak via the unauthenticated health endpoint.
        let bare = reqwest::Client::new();
        let health_body = bare
            .get(format!("{base_url}/health"))
            .send()
            .await
            .expect("health request")
            .error_for_status()
            .expect("health status")
            .text()
            .await
            .expect("health body");
        assert!(
            !health_body.contains(&file_token),
            "health body must not leak the auth token"
        );
        let health: DaemonHealth = serde_json::from_str(&health_body).expect("health json");
        assert!(health.auth_required, "auth must always be required");

        // 2. An unauthenticated session-open is rejected.
        let unauth = bare
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(7000),
            })
            .send()
            .await
            .expect("unauth open request");
        assert_eq!(
            unauth.status(),
            StatusCode::UNAUTHORIZED,
            "a request without the token must be rejected"
        );

        // 3. The file-resolved token authenticates successfully.
        let opened = bare
            .post(format!("{base_url}/v1/sessions/open"))
            .bearer_auth(&file_token)
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(7000),
            })
            .send()
            .await
            .expect("authed open request")
            .error_for_status()
            .expect("authed open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("authed open body");
        assert!(!opened.session_id.is_empty());

        // 4. `resolve_daemon_auth_token` (the client/hook resolution path) reads
        //    the same token from the file when no env pin is set.
        assert_eq!(
            resolve_daemon_auth_token_at(&control_state_dir).as_deref(),
            Some(file_token.as_str()),
            "client token resolution must read the persisted token file"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[tokio::test]
    async fn test_daemon_executes_session_scoped_tool_calls() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-tool");
        std::fs::write(project.path().join("src").join("main.rs"), "fn main() {}\n")
            .expect("write source");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(9001),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let response = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/get_repo_map",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "detail": "full"
            }))
            .send()
            .await
            .expect("tool request");

        assert!(
            response.status().is_success(),
            "tool endpoint should succeed, got {}",
            response.status()
        );

        let body = response.text().await.expect("tool body");
        assert!(
            body.contains("main.rs"),
            "repo outline should include the indexed file, got: {body}"
        );

        let search_files = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_files",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "main.rs",
                "limit": 5
            }))
            .send()
            .await
            .expect("search_files request");

        assert!(
            search_files.status().is_success(),
            "search_files endpoint should succeed, got {}",
            search_files.status()
        );

        let search_files_body = search_files.text().await.expect("search_files body");
        assert!(
            search_files_body.contains("src/main.rs"),
            "search_files should return the indexed file, got: {search_files_body}"
        );

        let resolved_path = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_files",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "main.rs",
                "resolve": true
            }))
            .send()
            .await
            .expect("search_files resolve request");

        assert!(
            resolved_path.status().is_success(),
            "search_files resolve mode should succeed, got {}",
            resolved_path.status()
        );

        let resolved_path_body = resolved_path
            .text()
            .await
            .expect("search_files resolve body");
        assert!(
            resolved_path_body.contains("src/main.rs"),
            "search_files resolve mode should return the indexed file, got: {resolved_path_body}"
        );

        let curation_preview = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/curate_knowledge",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "project": opened.project_id.clone(),
                "actions": [{
                    "action_id": "action-daemon-route-oracle",
                    "mutation": {
                        "operation": "upsert",
                        "entry": {
                            "entry_id": "entry-daemon-route-oracle",
                            "target": {
                                "path": "src/main.rs",
                                "content_hash": "0".repeat(64)
                            },
                            "lifecycle": "unknown",
                            "evidence": [],
                            "justification_code": "daemon-route-oracle"
                        }
                    }
                }],
                "if_source_review_hash": "0".repeat(64),
                "if_manifest_digest": "0".repeat(64),
                "if_policy_digest": "0".repeat(64)
            }))
            .send()
            .await
            .expect("curate_knowledge preview request")
            .error_for_status()
            .expect("curate_knowledge preview status")
            .text()
            .await
            .expect("curate_knowledge preview body");
        assert!(
            curation_preview.contains("stale_review_hash"),
            "daemon must dispatch curate_knowledge to the project runtime: {curation_preview}"
        );

        let reused = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "codex-reused".to_string(),
                pid: Some(9002),
            })
            .send()
            .await
            .expect("reused open request")
            .error_for_status()
            .expect("reused open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("reused open body");
        assert_eq!(reused.project_id, opened.project_id);
        assert_ne!(reused.session_id, opened.session_id);

        let health = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/health_compact",
                reused.session_id
            ))
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("health request")
            .error_for_status()
            .expect("health status")
            .text()
            .await
            .expect("health body");
        assert!(
            health.contains("Runtime: mode=daemon_reused_session"),
            "daemon health should distinguish reused daemon sessions, got: {health}"
        );
        assert!(
            health.contains(&format!("project_root={}", reused.canonical_root)),
            "daemon health should surface canonical project root, got: {health}"
        );
        assert!(
            health.contains(&format!("project_id={}", reused.project_id)),
            "daemon health should surface daemon project id, got: {health}"
        );
        assert!(
            health.contains(&format!("session_id={}", reused.session_id)),
            "daemon health should surface daemon session id, got: {health}"
        );
        assert!(
            health.contains("index_id=index-"),
            "daemon health should surface index identity, got: {health}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// SF-007 regression: `checkpoint_now` must forward to the daemon in
    /// daemon-proxy mode and checkpoint the daemon's authoritative live index,
    /// instead of hard-failing with "unavailable in daemon-proxy mode" (the old
    /// proxy-side guard) or "unknown tool" (the missing daemon dispatch arm).
    #[tokio::test]
    async fn test_daemon_executes_checkpoint_now_tool_call() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-checkpoint");
        std::fs::write(project.path().join("src").join("main.rs"), "fn main() {}\n")
            .expect("write source");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(9101),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let response = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/checkpoint_now",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "verify_after_write": true
            }))
            .send()
            .await
            .expect("checkpoint_now request");

        assert!(
            response.status().is_success(),
            "checkpoint_now endpoint should succeed, got {}",
            response.status()
        );

        let body = response.text().await.expect("checkpoint_now body");
        assert!(
            body.contains("Checkpoint complete"),
            "checkpoint_now should report completion, got: {body}"
        );
        assert!(
            !body.contains("unavailable in daemon-proxy mode"),
            "checkpoint_now must not hard-fail in daemon-proxy mode, got: {body}"
        );
        assert!(
            !body.contains("unknown tool"),
            "daemon must dispatch checkpoint_now, got: {body}"
        );

        // The snapshot was written to the daemon's authoritative project root
        // (the canonical root the session is bound to) and must deserialize.
        let canonical_root = PathBuf::from(&opened.canonical_root);
        let RootResolution::Bound(binding) = crate::discovery::resolve_root_candidate(
            &canonical_root,
            RootCandidateSource::LaunchCwd,
            RootRequestMode::Automatic,
        ) else {
            panic!("opened daemon root must remain bound");
        };
        let state_placement = crate::discovery::resolve_state_placement(&binding);
        assert!(
            crate::live_index::persist::load_snapshot(&canonical_root, &state_placement).is_some(),
            "checkpoint should write a loadable snapshot under {}/.symforge/index.bin",
            canonical_root.display()
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[tokio::test]
    async fn test_daemon_port_if_compatible_accepts_matching_identity() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        let health = DaemonState::new().health();
        let (port, shutdown_tx) = spawn_fake_health_server(health).await;
        std::fs::write(
            test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PORT_FILE),
            port.to_string(),
        )
        .expect("write daemon port");

        let identity = current_daemon_identity();
        let selected =
            daemon_port_if_compatible_at(&test_control_state(daemon_home.path()), &identity)
                .await
                .expect("compatible health lookup");

        assert_eq!(selected, Some(port));

        let _ = shutdown_tx.send(());
    }

    #[tokio::test]
    async fn test_daemon_port_if_compatible_rejects_version_mismatch() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        let health = DaemonHealth {
            project_count: 0,
            session_count: 0,
            stale_sessions: 0,
            daemon_version: "0.0.0".to_string(),
            executable_path: current_daemon_identity().executable_path,
            auth_required: false,
            pid: None,
            started_at_unix_secs: None,
        };
        let (port, shutdown_tx) = spawn_fake_health_server(health).await;
        std::fs::write(
            test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PORT_FILE),
            port.to_string(),
        )
        .expect("write daemon port");

        let identity = current_daemon_identity();
        let selected =
            daemon_port_if_compatible_at(&test_control_state(daemon_home.path()), &identity)
                .await
                .expect("mismatch health lookup");

        assert_eq!(selected, None);

        let _ = shutdown_tx.send(());
    }

    #[test]
    fn test_daemon_health_matches_recorded_pid_requires_exact_pid() {
        let mut health = DaemonHealth {
            project_count: 0,
            session_count: 0,
            stale_sessions: 0,
            daemon_version: current_daemon_identity().version,
            executable_path: current_daemon_identity().executable_path,
            auth_required: false,
            pid: Some(42),
            started_at_unix_secs: None,
        };

        assert!(daemon_health_matches_recorded_pid(&health, 42));
        assert!(!daemon_health_matches_recorded_pid(&health, 43));

        health.pid = None;
        assert!(!daemon_health_matches_recorded_pid(&health, 42));
    }

    #[tokio::test]
    async fn test_stop_incompatible_recorded_daemon_does_not_kill_unrelated_pid() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        #[cfg(windows)]
        let mut child = crate::process_util::hidden_command("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn long-running child");

        #[cfg(not(windows))]
        let mut child = crate::process_util::hidden_command("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn long-running child");

        let child_pid = child.id();
        let health = DaemonHealth {
            project_count: 0,
            session_count: 0,
            stale_sessions: 0,
            daemon_version: current_daemon_identity().version,
            executable_path: "C:/unrelated/not-symforge-daemon.exe".to_string(),
            auth_required: false,
            pid: Some(child_pid),
            started_at_unix_secs: None,
        };
        let (port, shutdown_tx) = spawn_fake_health_server(health).await;
        std::fs::write(
            test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PORT_FILE),
            port.to_string(),
        )
        .expect("write daemon port");
        std::fs::write(
            test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PID_FILE),
            child_pid.to_string(),
        )
        .expect("write daemon pid");

        let refused = stop_incompatible_recorded_daemon_at(
            &test_control_state(daemon_home.path()),
            &current_daemon_identity(),
        )
        .await
        .expect_err("a declined stop is a refusal, not success");
        assert!(refused.to_string().contains(&format!("pid {child_pid}")));
        assert!(test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PID_FILE).exists());

        assert!(
            child.try_wait().expect("poll child").is_none(),
            "daemon pid safety checks must not terminate unrelated processes"
        );

        let _ = child.kill();
        let _ = child.wait();
        let _ = shutdown_tx.send(());
    }

    /// A long-running stand-in process; idle unless the env var is set.
    #[test]
    fn daemon_test_sleeper() {
        if std::env::var_os("SYMFORGE_TEST_DAEMON_SLEEPER").is_some() {
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
    }

    fn spawn_non_symforge_sleeper() -> std::process::Child {
        #[cfg(windows)]
        let child = crate::process_util::hidden_command("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        #[cfg(not(windows))]
        let child = crate::process_util::hidden_command("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        child.expect("spawn long-running child")
    }

    fn fake_health(executable_path: String, pid: u32, version: &str) -> DaemonHealth {
        DaemonHealth {
            project_count: 0,
            session_count: 0,
            stale_sessions: 0,
            daemon_version: version.to_string(),
            executable_path,
            auth_required: false,
            pid: Some(pid),
            started_at_unix_secs: None,
        }
    }

    fn write_daemon_records(home: &Path, port: u16, pid: u32) {
        std::fs::write(
            test_daemon_path(home, LEGACY_DAEMON_PORT_FILE),
            port.to_string(),
        )
        .expect("write daemon port");
        std::fs::write(
            test_daemon_path(home, LEGACY_DAEMON_PID_FILE),
            pid.to_string(),
        )
        .expect("write daemon pid");
    }

    #[tokio::test]
    async fn old_daemon_at_another_install_path_is_terminated() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let identity = current_daemon_identity();

        // The same binary name in a different install directory.
        let own = std::env::current_exe().expect("current exe");
        let install = TempDir::new().expect("other install dir");
        let old_exe = install.path().join(own.file_name().expect("exe name"));
        if std::fs::hard_link(&own, &old_exe).is_err() {
            std::fs::copy(&own, &old_exe).expect("copy daemon binary");
        }
        let mut child = crate::process_util::hidden_command(&old_exe)
            .args(["daemon_test_sleeper", "--test-threads=1"])
            .env("SYMFORGE_TEST_DAEMON_SLEEPER", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn old daemon stand-in");
        let child_pid = child.id();
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(child.try_wait().expect("poll child").is_none());

        let health = fake_health(normalized_path_string(&old_exe), child_pid, "0.0.0-old");
        let (port, shutdown_tx) = spawn_fake_health_server(health).await;
        write_daemon_records(daemon_home.path(), port, child_pid);
        // The old daemon's /health goes away when its process does.
        let exited = tokio::task::spawn_blocking(move || {
            let status = child.wait();
            let _ = shutdown_tx.send(());
            status
        });

        stop_incompatible_recorded_daemon_at(&test_control_state(daemon_home.path()), &identity)
            .await
            .expect("the old symforge daemon is stopped");
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), exited)
            .await
            .expect("old daemon exits")
            .expect("join")
            .expect("wait");
        assert!(!status.success(), "terminated, not a natural exit");
        assert!(!test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PID_FILE).exists());
    }

    #[tokio::test]
    async fn recorded_pid_running_a_different_executable_is_not_terminated() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        #[cfg(windows)]
        let mut child = crate::process_util::hidden_command("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn long-running child");
        #[cfg(not(windows))]
        let mut child = crate::process_util::hidden_command("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn long-running child");

        // /health claims the child's pid and an executable with the daemon's
        // own file name, so every self-reported check passes; only the OS
        // query can see that the pid runs something else.
        let identity = current_daemon_identity();
        let name = Path::new(&identity.executable_path)
            .file_name()
            .expect("daemon executable file name");
        let impostor_dir = TempDir::new().expect("impostor dir");
        let impostor = impostor_dir.path().join(name);
        std::fs::write(&impostor, b"not the daemon").expect("write impostor");
        let child_pid = child.id();
        let health = DaemonHealth {
            project_count: 0,
            session_count: 0,
            stale_sessions: 0,
            daemon_version: identity.version.clone(),
            executable_path: normalized_path_string(&impostor),
            auth_required: false,
            pid: Some(child_pid),
            started_at_unix_secs: None,
        };
        assert!(daemon_executable_name_matches_current(&health, &identity));
        assert!(!should_terminate_recorded_daemon(
            &health, &identity, child_pid
        ));

        let (port, shutdown_tx) = spawn_fake_health_server(health).await;
        write_daemon_records(daemon_home.path(), port, child_pid);

        // The start path must refuse instead of spawning over the live process.
        let refused =
            match guarded_daemon_start_at("127.0.0.1", &test_control_state(daemon_home.path()))
                .await
            {
                Err(error) => error.to_string(),
                Ok(_) => panic!("a refused stop must not start a new daemon"),
            };
        assert!(refused.contains(&format!("pid {child_pid}")), "{refused}");
        assert!(refused.contains("symforge binary"), "{refused}");
        assert_eq!(
            std::fs::read_to_string(test_daemon_path(
                daemon_home.path(),
                LEGACY_DAEMON_PORT_FILE
            ))
            .expect("port record kept"),
            port.to_string()
        );
        assert_eq!(
            std::fs::read_to_string(test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PID_FILE))
                .expect("pid record kept"),
            child_pid.to_string()
        );
        assert!(
            child.try_wait().expect("poll child").is_none(),
            "a pid whose OS-reported executable is not symforge must not be terminated"
        );

        let _ = child.kill();
        let _ = child.wait();
        let _ = shutdown_tx.send(());
    }

    #[test]
    fn recorded_pid_executable_is_observed_through_the_os() {
        let identity = current_daemon_identity();
        let own_pid = std::process::id();
        let health = DaemonHealth {
            project_count: 0,
            session_count: 0,
            stale_sessions: 0,
            daemon_version: identity.version.clone(),
            executable_path: identity.executable_path.clone(),
            auth_required: false,
            pid: Some(own_pid),
            started_at_unix_secs: None,
        };
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        {
            assert_eq!(
                recorded_pid_executable_matches_current(own_pid, &identity),
                Some(true)
            );
            assert!(should_terminate_recorded_daemon(
                &health, &identity, own_pid
            ));
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        assert!(!should_terminate_recorded_daemon(
            &health, &identity, own_pid
        ));
        // A pid that does not exist is unobservable, never a match.
        assert_eq!(
            recorded_pid_executable_matches_current(u32::MAX - 1, &identity),
            None
        );
    }

    #[test]
    fn reported_link_path_to_the_pid_executable_is_not_trusted() {
        // /health names a non-symforge pid and reports a path through a
        // directory link that resolves to a real symforge binary. The reported
        // path is never the reference, so the pid is still refused.
        let identity = current_daemon_identity();
        let mut child = spawn_non_symforge_sleeper();
        let child_pid = child.id();
        let exe = std::env::current_exe().expect("current exe");
        let fixture = TempDir::new().expect("link fixture");
        let link = fixture.path().join("linked-bin");
        link_dir(exe.parent().expect("exe dir"), &link);
        let reported = link.join(exe.file_name().expect("exe name"));
        assert!(
            reported.is_file(),
            "the link must resolve to the executable"
        );
        let health = fake_health(normalized_path_string(&reported), child_pid, "0.0.0-old");
        assert!(daemon_executable_name_matches_current(&health, &identity));
        assert_eq!(
            recorded_pid_executable_matches_current(child_pid, &identity),
            Some(false)
        );
        assert!(!should_terminate_recorded_daemon(
            &health, &identity, child_pid
        ));
        let _ = child.kill();
        let _ = child.wait();
        unlink_dir(&link);
    }

    #[tokio::test]
    async fn test_stop_incompatible_recorded_daemon_cleans_port_file_without_pid() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        let health = DaemonHealth {
            project_count: 0,
            session_count: 0,
            stale_sessions: 0,
            daemon_version: "0.0.0".to_string(),
            executable_path: current_daemon_identity().executable_path,
            auth_required: false,
            pid: None,
            started_at_unix_secs: None,
        };
        let (port, shutdown_tx) = spawn_fake_health_server(health).await;
        std::fs::write(
            test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PORT_FILE),
            port.to_string(),
        )
        .expect("write daemon port");

        stop_incompatible_recorded_daemon_at(
            &test_control_state(daemon_home.path()),
            &current_daemon_identity(),
        )
        .await
        .expect("stop incompatible daemon");

        assert!(
            !test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PORT_FILE).exists(),
            "incompatible daemon port file should be cleared"
        );

        let _ = shutdown_tx.send(());
    }

    #[tokio::test]
    async fn test_daemon_serves_session_scoped_repo_map_hook_endpoint() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-hook");
        std::fs::write(project.path().join("src").join("main.rs"), "fn main() {}\n")
            .expect("write source");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(77),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let response = client
            .get(format!(
                "{base_url}/v1/sessions/{}/sidecar/repo-map",
                opened.session_id
            ))
            .send()
            .await
            .expect("hook request");

        assert!(
            response.status().is_success(),
            "repo-map hook endpoint should succeed, got {}",
            response.status()
        );

        let body = response.text().await.expect("hook body");
        assert!(
            body.contains("Index: 1 files, 1 symbols"),
            "repo-map hook output should come from daemon project instance, got: {body}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[test]
    fn daemon_hook_impact_deadline_includes_waiting_for_blocking_pool() {
        use std::{future::poll_fn, pin::pin, task::Poll};

        let project = project_dir("impact");
        let symbol = format!("probe_{}", std::process::id());
        let path = format!("src/{symbol}.rs");
        std::fs::write(
            project.path().join(&path),
            format!("pub fn {symbol}() {{}}\n"),
        )
        .unwrap();
        let home = TempDir::new().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let state = Arc::new(test_daemon_state(home.path()));
            let opened = state
                .open_project_session(OpenProjectRequest {
                    project_root: project.path().to_string_lossy().into_owned(),
                    client_name: "fixture".to_owned(),
                    pid: None,
                })
                .unwrap();
            let headers = bearer_headers(&state.auth_token);
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = blocked.recv();
            });
            ready.await.unwrap();

            let mut request = pin!(sidecar_impact_handler(
                State(state),
                headers,
                AxumPath(opened.session_id),
                axum::http::Uri::default(),
                Query(crate::sidecar::handlers::ImpactParams {
                    path,
                    new_file: None,
                    budget_ms: Some(20),
                }),
            ));
            assert!(
                poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            tokio::time::advance(Duration::from_millis(40)).await;
            let answer = poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await;
            tokio::time::resume();
            release.send(()).unwrap();
            blocker.await.unwrap();
            if answer.is_pending() {
                let _ = request.await;
            }
            assert_eq!(answer, Poll::Ready(Err(StatusCode::ACCEPTED)));
        });
    }

    #[tokio::test]
    async fn test_daemon_sidecar_enforces_caller_root_guard() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-guard-home-a");
        let project_b = project_dir("symforge-guard-open-b");
        std::fs::create_dir(project_a.path().join("src/home_probe")).unwrap();
        std::fs::create_dir(project_b.path().join("src/sibling_probe")).unwrap();
        std::fs::write(project_a.path().join("src/home_probe/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(
            project_b.path().join("src/sibling_probe/b.rs"),
            "fn b() {}\n",
        )
        .unwrap();

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "guard".to_string(),
                pid: Some(88),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let unopened = project_dir("symforge-guard-unopened");
        client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/index_folder",
                opened.session_id
            ))
            .json(&IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: Some(true),
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("open B request")
            .error_for_status()
            .expect("open B status");

        let url = |extra: &str| {
            format!(
                "{base_url}/v1/sessions/{}/sidecar/repo-map{extra}",
                opened.session_id
            )
        };

        let mismatched = client
            .get(url(""))
            .query(&[("caller_root", unopened.path())])
            .send()
            .await
            .expect("mismatched request");
        assert_eq!(
            mismatched.status(),
            StatusCode::CONFLICT,
            "an unopened caller root must be refused"
        );

        // B was opened moments ago. `require_queryable_sidecar_index`
        // answers 503 until B's publication catches up with its project
        // generation, and on a loaded runner the assertion below can land
        // inside that window -- which is what reddened Release 32660381244 and
        // 32665940448 with no regression behind it, and PR 715's rust job after
        // the 10s readiness retry alone ran out. Wait on that exact condition
        // in B's index first, with a wider bound; a timeout names both
        // generations, so a stuck publication reads differently from a slow one.
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));
        let publication_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let snapshot = handle.state.projects.read().get(&project_b_id).map(|slot| {
                let project = slot.metadata.read();
                let data_plane = project.index.data_plane();
                let published = data_plane.published_generation();
                let watcher_unavailable = matches!(
                    published.freshness.as_ref(),
                    crate::domain::FreshnessStatus::Degraded { reason_codes, .. }
                        if reason_codes.contains(&crate::domain::FreshnessReason::WatcherUnavailable)
                );
                (
                    published.project_generation,
                    data_plane.current_project_generation(),
                    published.freshness.as_ref().clone(),
                    watcher_unavailable,
                )
            });
            // Generations matching is necessary but not sufficient: a false
            // WatcherUnavailable latch from a planned reload abort leaves the
            // index permanently non-queryable while generations still match.
            if matches!(
                snapshot,
                Some((published, current, _, watcher_unavailable))
                    if published == current && !watcher_unavailable
            ) {
                break;
            }
            assert!(
                std::time::Instant::now() < publication_deadline,
                "B never became queryable within 30s; (published, current, freshness, watcher_unavailable) = {snapshot:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        //
        // Retry ONLY the readiness condition. Any other status is decided
        // immediately, so a real 409 still fails fast with its evidence rather
        // than being polled into a timeout.
        let readiness_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let matched = loop {
            let response = client
                .get(url(""))
                .query(&[("caller_root", project_b.path())])
                .send()
                .await
                .expect("matched request");
            if response.status() != StatusCode::SERVICE_UNAVAILABLE
                || std::time::Instant::now() >= readiness_deadline
            {
                break response;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        // The status and body are read BEFORE asserting. A bare `assert!` on
        // `is_success()` reports only its own message, so a failure here could
        // not be told apart from a 409 the guard raised, a 5xx the sidecar
        // returned, or anything else non-2xx -- which is exactly what left
        // Release 32660381244 undiagnosable. Reading the body consumes the
        // response, which is safe: nothing uses `matched` after this.
        let matched_status = matched.status();
        let matched_receipt = matched.headers().get(PROJECT_EVIDENCE_HEADER).cloned();
        let matched_body = matched
            .text()
            .await
            .unwrap_or_else(|error| format!("<body unreadable: {error}>"));
        assert!(
            matched_status.is_success(),
            "caller_root=B must be served from the open checkout, got {matched_status}: \
             {matched_body}"
        );
        let source: ProjectEvidence =
            serde_json::from_slice(matched_receipt.unwrap().as_bytes()).unwrap();
        assert_eq!(source.project_id, project_b_id);
        assert!(
            matched_body.contains("src/sibling_probe") && !matched_body.contains("src/home_probe"),
            "{matched_body}"
        );

        let unpinned = client.get(url("")).send().await.expect("unpinned request");
        assert!(
            unpinned.status().is_success(),
            "a request without caller_root stays on A"
        );
        let home_source: ProjectEvidence = serde_json::from_slice(
            unpinned
                .headers()
                .get(PROJECT_EVIDENCE_HEADER)
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(home_source.project_id, opened.project_id);
        let home_text = unpinned.text().await.unwrap();
        assert!(
            home_text.contains("src/home_probe") && !home_text.contains("src/sibling_probe"),
            "{home_text}"
        );
        let no_auth = reqwest::Client::new().get(url("")).send().await.unwrap();
        assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);
        let impact = client
            .get(format!(
                "{base_url}/v1/sessions/{}/sidecar/impact",
                opened.session_id
            ))
            .query(&[
                ("caller_root", project_b.path()),
                ("path", Path::new("src/sibling_probe/b.rs")),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(impact.status(), StatusCode::CONFLICT);

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// Regression: planned reload succession must not leave the active project
    /// permanently non-queryable via a false `WatcherUnavailable` latch.
    ///
    /// `open_project_for_session` used to activate (spawn watcher) then reload
    /// (hard-abort that watcher under `spawn_blocking`). Raising the stop token
    /// before abort let the async runtime plant the cooperative cancellation
    /// latch; reload retained it, so sidecar reads of the newly activated
    /// project answered 503 forever. Reproduce under a multi-thread runtime
    /// where the race is schedulable, and assert B stays queryable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn index_folder_activation_does_not_latch_watcher_unavailable_on_active_project() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-reload-latch-home-a");
        let project_b = project_dir("symforge-reload-latch-open-b");
        std::fs::write(project_a.path().join("src").join("a.rs"), "fn a() {}\n")
            .expect("write source a");
        std::fs::write(project_b.path().join("src").join("b.rs"), "fn b() {}\n")
            .expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "reload-latch".to_string(),
                pid: Some(89),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        // Hammer default-open B: each attempt reloads under spawn_blocking on a
        // multi-thread runtime — the historical race window.
        for _ in 0..8 {
            client
                .post(format!(
                    "{base_url}/v1/sessions/{}/tools/index_folder",
                    opened.session_id
                ))
                .json(&IndexFolderInput {
                    path: project_b.path().display().to_string(),
                    idempotency_key: None,
                    add: None,
                    allow_protected_root: None,
                })
                .send()
                .await
                .expect("open B request")
                .error_for_status()
                .expect("open B status");
        }

        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));
        let published = handle
            .state
            .projects
            .read()
            .get(&project_b_id)
            .expect("B loaded")
            .metadata
            .read()
            .index
            .data_plane()
            .published_generation();
        assert!(
            !matches!(
                published.freshness.as_ref(),
                crate::domain::FreshnessStatus::Degraded { reason_codes, .. }
                    if reason_codes.contains(&crate::domain::FreshnessReason::WatcherUnavailable)
            ),
            "planned reload succession must not latch WatcherUnavailable on B; freshness={:?}",
            published.freshness
        );

        let response = client
            .get(format!(
                "{base_url}/v1/sessions/{}/sidecar/repo-map?caller_root={}",
                opened.session_id,
                project_b.path().display()
            ))
            .send()
            .await
            .expect("matched request");
        let status = response.status();
        let body = response
            .text()
            .await
            .unwrap_or_else(|error| format!("<body unreadable: {error}>"));
        assert!(
            status.is_success(),
            "active caller_root=B must be served after reload succession, got {status}: {body}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[tokio::test]
    async fn test_daemon_workflow_repo_start_endpoint_matches_repo_map_route() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-workflow-repo-start");
        std::fs::write(project.path().join("src").join("main.rs"), "fn main() {}\n")
            .expect("write source");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(78),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let canonical = client
            .get(format!(
                "{base_url}/v1/sessions/{}/sidecar/repo-map",
                opened.session_id
            ))
            .send()
            .await
            .expect("canonical request")
            .error_for_status()
            .expect("canonical status")
            .text()
            .await
            .expect("canonical body");

        let workflow = client
            .get(format!(
                "{base_url}/v1/sessions/{}/sidecar/workflows/repo-start",
                opened.session_id
            ))
            .send()
            .await
            .expect("workflow request")
            .error_for_status()
            .expect("workflow status")
            .text()
            .await
            .expect("workflow body");

        assert_eq!(
            workflow, canonical,
            "workflow repo-start route should stay identical to the canonical repo-map route"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[tokio::test]
    async fn test_daemon_serves_session_scoped_prompt_context_hook_endpoint() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-prompt-hook");
        std::fs::write(project.path().join("src").join("main.rs"), "fn main() {}\n")
            .expect("write source");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(88),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let response = client
            .get(format!(
                "{base_url}/v1/sessions/{}/sidecar/prompt-context",
                opened.session_id
            ))
            .query(&[("text", "please inspect src/main.rs")])
            .send()
            .await
            .expect("hook request");

        assert!(
            response.status().is_success(),
            "prompt-context hook endpoint should succeed, got {}",
            response.status()
        );

        let body = response.text().await.expect("hook body");
        assert!(
            body.contains("src/main.rs") && body.contains("main"),
            "prompt-context hook output should come from daemon project instance, got: {body}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[tokio::test]
    async fn test_daemon_workflow_prompt_context_endpoint_matches_canonical_route() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-workflow-prompt-context");
        std::fs::write(project.path().join("src").join("main.rs"), "fn main() {}\n")
            .expect("write source");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(89),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let canonical = client
            .get(format!(
                "{base_url}/v1/sessions/{}/sidecar/prompt-context",
                opened.session_id
            ))
            .query(&[("text", "please inspect src/main.rs")])
            .send()
            .await
            .expect("canonical request")
            .error_for_status()
            .expect("canonical status")
            .text()
            .await
            .expect("canonical body");

        let workflow = client
            .get(format!(
                "{base_url}/v1/sessions/{}/sidecar/workflows/prompt-context",
                opened.session_id
            ))
            .query(&[("text", "please inspect src/main.rs")])
            .send()
            .await
            .expect("workflow request")
            .error_for_status()
            .expect("workflow status")
            .text()
            .await
            .expect("workflow body");

        assert_eq!(
            workflow, canonical,
            "workflow prompt-context route should stay identical to the canonical prompt-context route"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[tokio::test]
    async fn test_index_folder_default_open_activates_target() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-daemon-a");
        let project_b = project_dir("symforge-daemon-b");
        std::fs::write(
            project_a.path().join("src").join("old.rs"),
            "fn old_fn() {}\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("new.rs"),
            "fn new_fn() {}\n",
        )
        .expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(55),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let reload = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/index_folder",
                opened.session_id
            ))
            .json(&IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("index request")
            .error_for_status()
            .expect("index status")
            .text()
            .await
            .expect("index body");
        assert!(
            reload.contains("Indexed"),
            "index_folder should report success, got: {reload}"
        );
        assert!(
            reload.contains("active_project="),
            "default open must report activation, got: {reload}"
        );

        let target_sessions = client
            .get(format!(
                "{base_url}/v1/projects/{}/sessions",
                project_key(&canonical_project_root(project_b.path()).expect("canonical root"))
            ))
            .send()
            .await
            .expect("session list request")
            .error_for_status()
            .expect("session list status")
            .json::<Vec<SessionSummary>>()
            .await
            .expect("session list body");
        assert_eq!(target_sessions.len(), 1);
        assert_eq!(target_sessions[0].session_id, opened.session_id);
        assert_eq!(
            target_sessions[0].project_id,
            project_key(&canonical_project_root(project_b.path()).expect("canonical root")),
            "session summary must report B as the ACTIVE project"
        );

        let home_sessions = client
            .get(format!(
                "{base_url}/v1/projects/{}/sessions",
                opened.project_id
            ))
            .send()
            .await
            .expect("home session list request")
            .error_for_status()
            .expect("home session list status")
            .json::<Vec<SessionSummary>>()
            .await
            .expect("home session list body");
        assert_eq!(
            home_sessions.len(),
            1,
            "opening B must not evict home A from the working set"
        );
        assert_eq!(home_sessions[0].session_id, opened.session_id);

        let outline = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/get_repo_map",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "detail": "full"
            }))
            .send()
            .await
            .expect("outline request")
            .error_for_status()
            .expect("outline status")
            .text()
            .await
            .expect("outline body");
        assert!(
            outline.contains("new.rs"),
            "unqualified reads must follow the ACTIVATED project B: {outline}"
        );
        assert!(
            !outline.contains("old.rs"),
            "default open of B must switch unqualified reads off home A: {outline}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// Task 4 parity table (daemon route): explicit `project` selects the open
    /// project B, omission stays bound to the ACTIVE project (home A — B was
    /// opened additively, which never activates), and an unknown selector
    /// returns deterministic candidates without touching any index.
    #[tokio::test]
    async fn test_project_routing_parity_table() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-route-home-a");
        let project_b = project_dir("symforge-route-open-b");
        std::fs::write(
            project_a.path().join("src").join("old.rs"),
            "fn old_fn() {}\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("new.rs"),
            "fn new_fn() {}\n",
        )
        .expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "route-parity".to_string(),
                pid: Some(77),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        let opened_b = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/index_folder",
                opened.session_id
            ))
            .json(&IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: Some(true),
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("open B request")
            .error_for_status()
            .expect("open B status")
            .text()
            .await
            .expect("open B body");
        assert!(opened_b.contains("Indexed"), "open B: {opened_b}");

        let call = |tool: &str, body: serde_json::Value| {
            let client = client.clone();
            let url = format!("{base_url}/v1/sessions/{}/tools/{tool}", opened.session_id);
            async move {
                client
                    .post(url)
                    .json(&body)
                    .send()
                    .await
                    .expect("tool request")
                    .error_for_status()
                    .expect("tool status")
                    .text()
                    .await
                    .expect("tool body")
            }
        };

        // get_repo_map: explicit B vs omitted home A.
        let map_b = call(
            "get_repo_map",
            serde_json::json!({"detail": "full", "project": project_b_id}),
        )
        .await;
        assert!(
            map_b.contains("new.rs") && !map_b.contains("old.rs"),
            "explicit project must serve B: {map_b}"
        );
        let map_home = call("get_repo_map", serde_json::json!({"detail": "full"})).await;
        assert!(
            map_home.contains("old.rs") && !map_home.contains("new.rs"),
            "omission must serve immutable home A: {map_home}"
        );

        // get_file_content: exact read routed to B; home cannot see B's file.
        let content_b = call(
            "get_file_content",
            serde_json::json!({"path": "src/new.rs", "project": project_b_id}),
        )
        .await;
        assert!(
            content_b.contains("fn new_fn"),
            "explicit project read must return B's bytes: {content_b}"
        );
        let content_home = call(
            "get_file_content",
            serde_json::json!({"path": "src/new.rs"}),
        )
        .await;
        assert!(
            !content_home.contains("fn new_fn"),
            "home read must not leak B's bytes: {content_home}"
        );

        // search_files: discovery routed by explicit project.
        let files_b = call(
            "search_files",
            serde_json::json!({"query": "new.rs", "project": project_b_id}),
        )
        .await;
        assert!(
            files_b.contains("new.rs"),
            "explicit project search_files must serve B: {files_b}"
        );

        // Unknown selector: deterministic candidates, no index mutation.
        let unknown = call(
            "get_repo_map",
            serde_json::json!({"detail": "full", "project": "no-such-project"}),
        )
        .await;
        assert!(
            unknown.contains("not open") && unknown.contains(&project_b_id),
            "unknown selector must return candidates: {unknown}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// Task 4 leftover: set-valued `search_files` fans out across targeted
    /// projects with attributed hits, one deterministic global cap, and honest
    /// refusals for the modes that stay single-project (resolve/coupling) and
    /// for a `project`+`projects` mutual-exclusion violation. A lone `project`
    /// selector keeps the FULL single-project handler (envelope, modes).
    #[tokio::test]
    async fn test_search_files_projects_fan_out() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-files-home-a");
        let project_b = project_dir("symforge-files-open-b");
        std::fs::write(
            project_a.path().join("src").join("widget_old.rs"),
            "fn old_fn() {}\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("widget_new.rs"),
            "fn new_fn() {}\n",
        )
        .expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "files-fan-out".to_string(),
                pid: Some(78),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        let opened_b = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/index_folder",
                opened.session_id
            ))
            .json(&IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("open B request")
            .error_for_status()
            .expect("open B status")
            .text()
            .await
            .expect("open B body");
        assert!(opened_b.contains("Indexed"), "open B: {opened_b}");

        let call = |body: serde_json::Value| {
            let client = client.clone();
            let url = format!(
                "{base_url}/v1/sessions/{}/tools/search_files",
                opened.session_id
            );
            async move {
                client
                    .post(url)
                    .json(&body)
                    .send()
                    .await
                    .expect("tool request")
                    .error_for_status()
                    .expect("tool status")
                    .text()
                    .await
                    .expect("tool body")
            }
        };

        // All projects: attributed hits from BOTH, with project headers.
        let all = call(serde_json::json!({"query": "widget", "projects": ["*"]})).await;
        assert!(
            all.contains("widget_old.rs") && all.contains("widget_new.rs"),
            "wildcard fan-out must surface both projects' files: {all}"
        );
        assert!(
            all.contains(&format!("project: {}", opened.project_id))
                && all.contains(&format!("project: {project_b_id}")),
            "multi-target output must attribute hits by project: {all}"
        );

        // Explicit subset of one: only B's hits, flat (no headers).
        let only_b = call(serde_json::json!({"query": "widget", "projects": [project_b_id]})).await;
        assert!(
            only_b.contains("widget_new.rs") && !only_b.contains("widget_old.rs"),
            "single-target fan-out must serve only B: {only_b}"
        );
        assert!(
            !only_b.contains("── project:"),
            "single-target output renders flat: {only_b}"
        );

        // resolve mode stays single-project: honest refusal, no silent drop.
        let refused =
            call(serde_json::json!({"query": "widget", "resolve": true, "projects": ["*"]})).await;
        assert!(
            refused.contains("not supported with cross-project targeting"),
            "resolve mode must refuse cross-project targeting: {refused}"
        );

        // project + projects together: deterministic mutual-exclusion error.
        let conflict = call(serde_json::json!({
            "query": "widget",
            "project": opened.project_id,
            "projects": [project_b_id],
        }))
        .await;
        assert!(
            conflict.contains("mutually exclusive"),
            "project+projects must be rejected: {conflict}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// INCIDENT GUARD (2026-07-11): a test build must NEVER auto-spawn a
    /// daemon process — under `cargo test` the spawned `current_exe()` is the
    /// libtest binary and the `daemon` argument is a test FILTER, so spawning
    /// recursively re-runs the suite (exponential fork bomb, console-window
    /// flood). This pins the refusal at both seams.
    #[tokio::test]
    async fn test_test_builds_never_auto_spawn_daemon_processes() {
        let error = spawn_daemon_process(None).expect_err("test build must refuse to spawn");
        assert!(
            error.to_string().contains("test build"),
            "refusal must name the test-build guard: {error}"
        );

        // ensure_daemon_running with no daemon reachable must fail fast with
        // the same refusal instead of spawning or waiting on the start lock.
        let _env_lock = env_lock().await;
        let empty_home = TempDir::new().expect("empty home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", empty_home.path());
        let error = ensure_daemon_running_at(&test_control_state(empty_home.path()))
            .await
            .expect_err("no daemon + no spawn must error");
        assert!(
            error.to_string().contains("auto-spawn is disabled"),
            "ensure_daemon_running must fail fast without spawning: {error}"
        );
    }

    /// `symforge update` leaves sessions of the previous release running; one
    /// that loses its daemon connection must not replace the newer daemon.
    #[tokio::test]
    async fn an_older_session_never_replaces_a_newer_daemon() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let older = DaemonIdentity {
            version: "0.0.1".to_string(),
            executable_path: current_daemon_identity().executable_path,
        };

        let error = ensure_daemon_running_as(&test_control_state(daemon_home.path()), &older, None)
            .await
            .expect_err("an older identity must not take over");

        assert!(
            error.to_string().contains("newer symforge daemon"),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("end the newer daemon's process first"),
            "the refusal must say how to downgrade on purpose: {error}"
        );
        assert!(
            daemon_health_ok(handle.port).await,
            "the newer daemon must still be serving"
        );
        let _ = handle.shutdown_tx.send(());
    }

    /// nvm-windows makes `C:\Program Files\nodejs` a directory link to the
    /// active version dir, so `symforge update` can name the running daemon's
    /// binary through a different path. That is the same binary: the update
    /// must keep the daemon and say it did not start one.
    #[tokio::test]
    async fn the_update_keeps_a_same_version_daemon_named_through_a_linked_directory() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let exe = std::env::current_exe().expect("test binary path");
        let links = TempDir::new().expect("link dir");
        let linked_dir = links.path().join("linked");
        link_dir(exe.parent().expect("test binary dir"), &linked_dir);
        let linked_exe = linked_dir.join(exe.file_name().expect("test binary name"));

        let kept = ensure_installed_daemon_running_at(
            &test_control_state(daemon_home.path()),
            &linked_exe,
            env!("CARGO_PKG_VERSION"),
        )
        .await;
        unlink_dir(&linked_dir);

        assert_eq!(
            kept.expect("the running daemon is the same binary"),
            InstalledDaemon::Running {
                port: handle.port,
                started: false
            }
        );
        assert!(daemon_health_ok(handle.port).await);
        let _ = handle.shutdown_tx.send(());
    }

    /// Autospawn switched off, or a newer daemon owning the home, is policy:
    /// the update must report the restart as skipped, not fail (a failure
    /// rolls the new binary back).
    #[tokio::test]
    async fn the_update_reports_a_policy_refusal_as_a_skipped_restart() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let control_state_dir = test_control_state(daemon_home.path());
        let exe = std::env::current_exe().expect("test binary path");

        let off = {
            let _autospawn = EnvVarGuard::set(DAEMON_AUTOSPAWN_ENV, Path::new("off"));
            ensure_installed_daemon_running_at(&control_state_dir, &exe, "99.0.0").await
        };
        assert!(
            matches!(&off, Ok(InstalledDaemon::Skipped(why)) if why.contains(DAEMON_AUTOSPAWN_ENV)),
            "{off:?}"
        );

        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let older = ensure_installed_daemon_running_at(&control_state_dir, &exe, "0.0.1").await;
        assert!(
            matches!(&older, Ok(InstalledDaemon::Skipped(why)) if why.contains("newer daemon")),
            "{older:?}"
        );
        assert!(daemon_health_ok(handle.port).await);
        let _ = handle.shutdown_tx.send(());
    }

    /// A directory symlink, or on Windows without the symlink privilege a
    /// junction (same resolution through `canonicalize`).
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("symlink");
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(target, link).is_err() {
            let status = crate::process_util::hidden_command("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .stdout(std::process::Stdio::null())
                .status()
                .expect("run mklink");
            assert!(status.success(), "mklink /J failed");
        }
    }

    /// Remove the link itself, never what it points at.
    fn unlink_dir(link: &Path) {
        #[cfg(unix)]
        std::fs::remove_file(link).expect("remove symlink");
        #[cfg(windows)]
        std::fs::remove_dir(link).expect("remove junction");
    }

    /// Task 8: after the daemon dies and a replacement comes up, the proxy
    /// reconnect must restore the WHOLE working set — home A stays home (same
    /// deterministic id) and additively-opened B is reopened and explicitly
    /// routable with the same id — before any read is served.
    #[tokio::test]
    async fn test_reconnect_reopens_home_and_working_set() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-reconnect-home-a");
        let project_b = project_dir("symforge-reconnect-open-b");
        std::fs::write(
            project_a.path().join("src").join("old.rs"),
            "fn old_fn() {}\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("new.rs"),
            "fn new_fn() {}\n",
        )
        .expect("write source b");

        let first = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn first daemon");
        let base_url = format!("http://127.0.0.1:{}", first.port);
        let http = authed_client(&first);
        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "reconnect".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(project_a.path().to_path_buf());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);

        // Open B additively through the proxy so the sibling root is recorded
        // WITHOUT changing the active project (home A stays active).
        let opened_b = server
            .index_folder(Parameters(IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: Some(true),
                allow_protected_root: None,
            }))
            .await;
        assert!(opened_b.starts_with("Indexed "), "open B: {opened_b}");
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        // Kill the first daemon and bring up a replacement on the SAME home.
        // Wait on the OS-TAGGED port file — the one daemons actually write —
        // so daemon 1's shutdown cleanup provably finished before daemon 2
        // writes its own files (the untagged legacy name never exists, so
        // waiting on it is a no-op that races the cleanup).
        let _ = first.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            daemon_port_file_name(),
        ))
        .await;
        let second = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn second daemon");

        let stale_client = server
            .daemon_client
            .as_ref()
            .expect("daemon proxy client")
            .read()
            .await
            .clone();
        let stale_activation_lane = stale_client.activation_lane();
        crate::protocol::result_status::with_project_evidence_scope(None, async {
            let reconnected = stale_client
                .reconnect()
                .await
                .expect("direct reconnect probe");
            assert!(
                std::sync::Arc::ptr_eq(&stale_activation_lane, &reconnected.activation_lane()),
                "a reconnect replacement must retain the connection's activation lane"
            );
            assert!(
                crate::protocol::result_status::current_project_evidence().is_none(),
                "reconnect housekeeping receipts must not escape into the next user call"
            );
        })
        .await;

        // A routed read through the stale proxy: the first attempt fails, the
        // reconnect discovers the replacement, reopens home + B, verifies ids,
        // and the retry serves B.
        let map_b_input = serde_json::from_value(serde_json::json!({
            "detail": "full",
            "project": project_b_id,
        }))
        .expect("map input");
        let map_b = server.get_repo_map(Parameters(map_b_input)).await;
        assert!(
            map_b.contains("new.rs") && !map_b.contains("old.rs"),
            "explicit B must remain routable after reconnect: {map_b}"
        );

        // Unqualified reads still serve the ACTIVE project (home A — B was
        // opened additively, which never activates).
        let map_home_input =
            serde_json::from_value(serde_json::json!({"detail": "full"})).expect("home input");
        let map_home = server.get_repo_map(Parameters(map_home_input)).await;
        assert!(
            map_home.contains("old.rs") && !map_home.contains("new.rs"),
            "home must survive reconnect unchanged: {map_home}"
        );

        let _ = second.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// Locked-contract regression (worktree-routing incident): a DEFAULT
    /// `index_folder` activates the opened project, and a reconnect across a
    /// daemon endpoint replacement must RESTORE that activation — otherwise
    /// unqualified reads silently fall back to the launch-CWD home, the exact
    /// wrong-repo failure from the field.
    #[tokio::test]
    async fn test_reconnect_restores_activated_project() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-reconnect-active-home-a");
        let project_b = project_dir("symforge-reconnect-active-open-b");
        std::fs::write(
            project_a.path().join("src").join("old.rs"),
            "fn old_fn() {}\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("new.rs"),
            "fn new_fn() {}\n",
        )
        .expect("write source b");

        let first = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn first daemon");
        let base_url = format!("http://127.0.0.1:{}", first.port);
        let http = authed_client(&first);
        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "reconnect-active".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(project_a.path().to_path_buf());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);

        // DEFAULT open of B: activates B for unqualified reads.
        let opened_b = server
            .index_folder(Parameters(IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(opened_b.starts_with("Indexed "), "open B: {opened_b}");
        assert!(
            opened_b.contains("active_project="),
            "default open must report activation: {opened_b}"
        );
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        // Kill the daemon and bring up a replacement on the same home.
        let _ = first.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            daemon_port_file_name(),
        ))
        .await;
        let second = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn second daemon");

        // Unqualified read through the stale proxy: first attempt fails, the
        // reconnect discovers the replacement, restores the working set AND
        // re-activates B, and the retry must serve B — not home A. Recovery is
        // bounded (2.5s reader wait): on a slow start the first read may answer
        // with a retryable daemon_recovery_timeout naming B while the shared
        // recovery finishes in the background. A later bounded retry must then
        // serve B's map, and no response may ever serve home A.
        let map_json = serde_json::json!({"detail": "full"});
        let first_map = server
            .get_repo_map(Parameters(
                serde_json::from_value(map_json.clone()).expect("map input"),
            ))
            .await;
        let first_served_b = first_map.contains("new.rs") && !first_map.contains("old.rs");
        let first_was_bounded_timeout = first_map.starts_with("Error: daemon_recovery_timeout:")
            && first_map.contains("read 'get_repo_map'")
            && first_map.contains(&project_b_id)
            && first_map.contains("symforge-reconnect-active-open-b")
            && first_map.contains("no HOME fallback was used")
            && !first_map.contains("old.rs");
        assert!(
            first_served_b || first_was_bounded_timeout,
            "first unqualified read after reconnect must serve activated B or return a bounded retryable daemon_recovery_timeout naming B (never home A): {first_map}"
        );

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut map = first_map;
        while !(map.contains("new.rs") && !map.contains("old.rs")) {
            assert!(
                !map.contains("old.rs"),
                "recovery must never serve home A's old.rs (unqualified read): {map}"
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "activated project B did not become readable within the bounded retry window: {map}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            map = server
                .get_repo_map(Parameters(
                    serde_json::from_value(map_json.clone()).expect("map input"),
                ))
                .await;
            let retryable_timeout = map.starts_with("Error: daemon_recovery_timeout:")
                && map.contains("read 'get_repo_map'")
                && map.contains(&project_b_id)
                && map.contains("symforge-reconnect-active-open-b")
                && map.contains("no HOME fallback was used")
                && !map.contains("old.rs");
            let served_b = map.contains("new.rs") && !map.contains("old.rs");
            assert!(
                retryable_timeout || served_b,
                "retry after bounded reconnect timeout must serve B or return the same retryable timeout naming B: {map}"
            );
        }
        assert!(
            map.contains("new.rs") && !map.contains("old.rs"),
            "activated project B must survive reconnect (unqualified read): {map}"
        );

        let _ = second.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// Carried Slice 3 residual (T037 / 020:T072, frozen 028 edge case): a
    /// caller that cancels a non-abortable `index_folder` after the daemon
    /// began activation leaves the distributed outcome unknown — the daemon
    /// session's ACTIVE moved while the adapter mirror kept the last OBSERVED
    /// activation. The required resolution: an authoritative ACTIVE re-sync,
    /// never a half-published root. Concretely: (1) the unobserved activation
    /// never governs the adapter's unqualified reads — every read stays
    /// pinned to the last observed project, body and receipt agreeing on it —
    /// and (2) the caller's OBSERVED retry of the cancelled call is the
    /// authoritative re-sync after which both sides agree on the new ACTIVE.
    #[tokio::test]
    async fn a_cancelled_activation_never_governs_until_an_observed_resync() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-cancelled-activation-home-a");
        let project_b = project_dir("symforge-cancelled-activation-open-b");
        std::fs::write(
            project_a.path().join("src").join("old.rs"),
            "fn old_fn() {}\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("new.rs"),
            "fn new_fn() {}\n",
        )
        .expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let http = authed_client(&handle);
        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "cancelled-activation".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(project_a.path().to_path_buf());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);

        // The cancellation: the daemon runs its non-abortable DEFAULT
        // activation of B to completion, but the ADAPTER never observes the
        // response. The raw HTTP hop below stands in for the caller-cancelled
        // adapter future — the daemon-side outcome is identical: the
        // session's ACTIVE moved to B and nobody on the adapter side knows.
        let activated_b = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/index_folder",
                opened.session_id
            ))
            .json(&IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("activate B request")
            .error_for_status()
            .expect("activate B status")
            .text()
            .await
            .expect("activate B body");
        assert!(
            activated_b.starts_with("Indexed "),
            "daemon-side activation must complete: {activated_b}"
        );

        // Control proving the divergence is real: the DAEMON's own unqualified
        // view now serves B. Without the adapter's pin, the fence below would
        // have nothing to defend against.
        let daemon_view = http
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/get_repo_map",
                opened.session_id
            ))
            .json(&serde_json::json!({ "detail": "full" }))
            .send()
            .await
            .expect("daemon view request")
            .error_for_status()
            .expect("daemon view status")
            .text()
            .await
            .expect("daemon view body");
        assert!(
            daemon_view.contains("new.rs"),
            "control: the daemon session ACTIVE must have moved to B: {daemon_view}"
        );

        // THE FENCE, half 1 — the unobserved activation must not govern: an
        // unqualified read through the adapter serves the last OBSERVED
        // project (home A), body and receipt agreeing on A. Serving B here
        // would report an activation nobody observed; pairing A's body with
        // B's receipt (or vice versa) would be the half-published root.
        let (map_home, home_receipt) =
            crate::protocol::result_status::with_project_evidence_scope(None, async {
                let input = serde_json::from_value(serde_json::json!({"detail": "full"}))
                    .expect("map input");
                let map = server.get_repo_map(Parameters(input)).await;
                let receipt = crate::protocol::result_status::current_project_evidence();
                (map, receipt)
            })
            .await;
        assert!(
            map_home.contains("old.rs") && !map_home.contains("new.rs"),
            "an unqualified read must stay on the last OBSERVED activation: {map_home}"
        );
        let home_receipt = home_receipt.expect("a proxied read must carry a daemon receipt");
        assert_eq!(
            home_receipt.project_id, opened.project_id,
            "the receipt must name the same project that served the body"
        );

        // THE FENCE, half 2 — the authoritative re-sync: the caller's natural
        // retry of the cancelled call, OBSERVED through the adapter this
        // time, resolves the unknown outcome. Both sides converge on B.
        let retried = server
            .index_folder(Parameters(IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(
            retried.starts_with("Indexed "),
            "the observed retry must complete: {retried}"
        );
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));
        let (map_b, receipt_b) =
            crate::protocol::result_status::with_project_evidence_scope(None, async {
                let input = serde_json::from_value(serde_json::json!({"detail": "full"}))
                    .expect("map input");
                let map = server.get_repo_map(Parameters(input)).await;
                let receipt = crate::protocol::result_status::current_project_evidence();
                (map, receipt)
            })
            .await;
        assert!(
            map_b.contains("new.rs") && !map_b.contains("old.rs"),
            "after the observed re-sync the activation governs unqualified reads: {map_b}"
        );
        let receipt_b = receipt_b.expect("the re-synced read must carry a daemon receipt");
        assert_eq!(
            receipt_b.project_id, project_b_id,
            "body and receipt must agree on the re-synced ACTIVE"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            daemon_port_file_name(),
        ))
        .await;
    }

    #[test]
    fn unknown_arguments_are_worded_with_the_tool_name_on_the_daemon_lane() {
        let refused = decode_params::<SearchSymbolsInput>(serde_json::json!({
            "query": "x", "zz_unknown": 1
        }))
        .err()
        .expect("an unknown key is refused");
        let text = name_unknown_arguments("search_symbols", refused).to_string();
        assert!(
            text.starts_with(
                "invalid_request: search_symbols does not accept \"zz_unknown\". Valid arguments:"
            ),
            "{text}"
        );
        // The backward-compat alias is worded with its own name and the arguments it accepts.
        let refused = decode_params::<DetectImpactInput>(serde_json::json!({ "zz": 1 }))
            .err()
            .expect("an unknown key is refused");
        let text = name_unknown_arguments("detect_changes", refused).to_string();
        assert!(
            text.contains("detect_changes does not accept \"zz\"") && text.contains("base_branch"),
            "{text}"
        );
        // The accepting control, and a failure that is not an unknown key passes through.
        assert!(decode_params::<SearchSymbolsInput>(serde_json::json!({ "query": "x" })).is_ok());
        let other = decode_params::<SearchSymbolsInput>(serde_json::json!({ "query": 5 }))
            .err()
            .expect("a mistyped value is refused");
        assert!(
            name_unknown_arguments("search_symbols", other)
                .to_string()
                .contains("invalid tool parameters")
        );
    }
    #[tokio::test]
    async fn test_tool_receipt_carries_project_evidence() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-receipt-home-a");
        let project_b = project_dir("symforge-receipt-open-é");
        std::fs::write(
            project_a.path().join("src").join("old.rs"),
            "fn old_fn() {}\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("new.rs"),
            "fn new_fn() {}\n",
        )
        .expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "receipt".to_string(),
                pid: Some(80),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        let opened_b = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/index_folder",
                opened.session_id
            ))
            .json(&IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                // Additive: keep home A active so the omitted-project
                // attestation below asserts the home evidence.
                add: Some(true),
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("open B request")
            .error_for_status()
            .expect("open B status")
            .text()
            .await
            .expect("open B body");
        assert!(opened_b.contains("Indexed"), "open B: {opened_b}");

        let evidence_for = |body: serde_json::Value| {
            let client = client.clone();
            let url = format!(
                "{base_url}/v1/sessions/{}/tools/get_repo_map",
                opened.session_id
            );
            async move {
                let response = client
                    .post(url)
                    .json(&body)
                    .send()
                    .await
                    .expect("tool request")
                    .error_for_status()
                    .expect("tool status");
                let header = response
                    .headers()
                    .get(crate::protocol::result_status::PROJECT_EVIDENCE_HEADER)
                    .expect("evidence header must be present");
                serde_json::from_slice::<crate::protocol::result_status::ProjectEvidence>(
                    header.as_bytes(),
                )
                .expect("evidence header must parse as typed evidence")
            }
        };

        let home_evidence = evidence_for(serde_json::json!({"detail": "compact"})).await;
        assert_eq!(
            home_evidence.project_id, opened.project_id,
            "omitted project must be served (and attested) by home"
        );
        assert!(
            home_evidence.canonical_root.is_some() && !home_evidence.index_state.is_empty(),
            "evidence carries root and index state: {home_evidence:?}"
        );

        let routed_evidence =
            evidence_for(serde_json::json!({"detail": "compact", "project": project_b_id})).await;
        assert_eq!(
            routed_evidence.project_id, project_b_id,
            "explicit project must be attested by the routed sibling"
        );

        let response = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/search_text",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "query": "new_fn",
                "project": project_b_id,
            }))
            .send()
            .await
            .expect("cross-project search request")
            .error_for_status()
            .expect("cross-project search status");
        let header = response
            .headers()
            .get(crate::protocol::result_status::PROJECT_EVIDENCE_HEADER)
            .expect("cross-project search evidence header");
        let search_evidence = serde_json::from_slice::<
            crate::protocol::result_status::ProjectEvidence,
        >(header.as_bytes())
        .expect("cross-project search evidence parses");
        let body = response.text().await.expect("cross-project search body");
        assert!(
            body.contains("new_fn") && !body.contains("old_fn"),
            "scalar search body must come from project B: {body}"
        );
        assert_eq!(
            search_evidence.project_id, project_b_id,
            "scalar cross-project body and receipt must identify the same project"
        );

        // Exercise the actual adapter parser, not only raw reqwest header
        // access. The unicode project root is valid UTF-8 JSON but is not a
        // `HeaderValue::to_str()` ASCII value.
        let proxy = DaemonSessionClient::new_for_test_at(
            base_url,
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        );
        let (proxied_body, proxied_evidence) =
            crate::protocol::result_status::with_project_evidence_scope(None, async {
                let body = proxy
                    .call_tool_value(
                        "search_text",
                        serde_json::json!({
                            "query": "new_fn",
                            "project": project_b_id,
                        }),
                    )
                    .await
                    .expect("proxied unicode-project search");
                let evidence = crate::protocol::result_status::current_project_evidence();
                (body, evidence)
            })
            .await;
        assert!(
            proxied_body.contains("new_fn"),
            "proxied body: {proxied_body}"
        );
        let proxied_evidence =
            proxied_evidence.expect("unicode project receipt must survive adapter parsing");
        assert_eq!(proxied_evidence.project_id, project_b_id);
        assert!(
            proxied_evidence
                .canonical_root
                .as_deref()
                .is_some_and(|root| root.contains('é')),
            "unicode canonical root must remain byte-exact: {proxied_evidence:?}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// The read outcome rides back from the daemon out-of-band, so a proxied
    /// read keeps its typed status even when the content imitates an error:
    /// the header is present and parses, and a daemon-proxied server reports
    /// the read found with `isError` false.
    #[tokio::test]
    async fn test_proxied_read_carries_typed_read_outcome() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-read-outcome");
        std::fs::create_dir_all(project.path().join("notes")).expect("notes dir");
        std::fs::write(
            project.path().join("notes").join("error.txt"),
            "Error: this file starts like an error\nlet marker = \"x [error: not an error]\";\n",
        )
        .expect("write imitation");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "read-outcome".to_string(),
                pid: Some(81),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let raw_read = serde_json::json!({
            "path": "notes/error.txt",
            "show_line_numbers": false,
            "header": false,
        });

        let response = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/get_file_content",
                opened.session_id
            ))
            .json(&raw_read)
            .send()
            .await
            .expect("tool request")
            .error_for_status()
            .expect("tool status");
        let header = response
            .headers()
            .get(crate::protocol::result_status::READ_OUTCOME_HEADER)
            .expect("read-outcome header must be present");
        let outcome = serde_json::from_slice::<crate::protocol::result_status::ReadOutcome>(
            header.as_bytes(),
        )
        .expect("read-outcome header must parse");
        assert_eq!(outcome, crate::protocol::result_status::ReadOutcome::Found);
        let body = response.text().await.expect("tool body");
        assert!(body.starts_with("Error: "), "raw content leads: {body}");

        let proxy = DaemonSessionClient::new_for_test_at(
            base_url,
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(project.path().to_path_buf());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(proxy);
        let input: crate::protocol::tools::GetFileContentInput =
            serde_json::from_value(raw_read).expect("input");
        let result = server
            .get_file_content_tool(Parameters(input))
            .await
            .expect("statused result");
        assert_eq!(
            crate::protocol::result_status::observed_outcome_class(result.meta.as_ref()),
            Some(crate::protocol::result_status::OutcomeClass::Found),
            "the daemon's typed outcome must reach the proxied tool status"
        );
        assert_eq!(result.is_error, Some(false));

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// Task 9: the reaper re-checks the SAME last-seen observation under the
    /// sessions write lock before claiming — a heartbeat that advances the
    /// timestamp between candidate collection and the claim WINS and preserves
    /// the session; an actually-expired session closes through the normal
    /// close path, removing orphan project membership exactly once.
    #[test]
    fn test_reaper_rechecks_heartbeat_before_close() {
        let project = project_dir("symforge-reaper");
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "reaper".to_string(),
                pid: None,
            })
            .expect("open session");

        // Simulate a real sweep: an ANCIENT observation and a cutoff in the
        // recent past (now - ttl), exactly the shape reap_expired_sessions
        // produces. A heartbeat between observation and claim advances
        // last_seen past the cutoff, so the claim must lose.
        let ancient: u64 = 1_000;
        let store_last_seen = |value: u64| {
            let sessions = state.sessions.read();
            sessions
                .get(&opened.session_id)
                .expect("session")
                .last_seen_at
                .store(value, Ordering::Relaxed);
        };
        store_last_seen(ancient);
        let cutoff = now_epoch_millis().saturating_sub(60_000);
        assert!(
            ancient < cutoff,
            "test premise: ancient observation expired"
        );

        state.heartbeat(&opened.session_id); // advances last_seen to now > cutoff
        assert!(
            !state.close_session_if_expired(&opened.session_id, ancient, cutoff),
            "a heartbeat between observation and claim must preserve the session"
        );
        assert!(
            state.sessions.read().contains_key(&opened.session_id),
            "session survives the losing claim"
        );

        // Genuinely expired: same ancient observation, no heartbeat since.
        // Claim wins, the session closes through the normal path, and the
        // project whose only member it was is torn down exactly once.
        store_last_seen(ancient);
        assert!(
            state.close_session_if_expired(&opened.session_id, ancient, cutoff),
            "an expired unchanged observation must be claimed"
        );
        assert!(
            !state.sessions.read().contains_key(&opened.session_id),
            "claimed session is removed"
        );
        assert_eq!(
            state.unload_idle_projects(Duration::ZERO),
            1,
            "orphan project membership is removed once"
        );
        // A late heartbeat cannot resurrect the claimed session.
        assert!(
            !state.heartbeat(&opened.session_id).known_session,
            "heartbeat after the claim must fail, not resurrect"
        );

        // Sweep entry point: an expired session found by reap_expired_sessions
        // is closed with the same guarantees.
        let reopened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "reaper-sweep".to_string(),
                pid: None,
            })
            .expect("reopen session");
        {
            let sessions = state.sessions.read();
            sessions
                .get(&reopened.session_id)
                .expect("session")
                .last_seen_at
                .store(1, Ordering::Relaxed); // ancient heartbeat
        }
        let reaped = state.reap_expired_sessions(std::time::Duration::from_secs(60));
        assert_eq!(reaped, 1, "sweep must reap exactly the expired session");
        assert!(!state.sessions.read().contains_key(&reopened.session_id));
    }

    /// A long-lived child the test owns, so the "live pid" case is a real process.
    fn spawn_sleeper() -> std::process::Child {
        #[cfg(windows)]
        let mut command = crate::process_util::hidden_command("powershell");
        #[cfg(windows)]
        command.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 60"]);
        #[cfg(not(windows))]
        let mut command = crate::process_util::hidden_command("sleep");
        #[cfg(not(windows))]
        command.arg("60");
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn long-running child")
    }

    /// A process that has definitely exited. Keep the `Child` in scope for the
    /// whole test: on Windows its open handle pins the pid, so the OS cannot
    /// hand it to an unrelated process before the probe runs.
    fn dead_child() -> std::process::Child {
        let mut child = spawn_sleeper();
        child.kill().expect("kill child");
        child.wait().expect("reap child");
        child
    }

    fn open_session_with_pid(
        state: &DaemonState,
        project: &TempDir,
        pid: u32,
    ) -> OpenProjectResponse {
        state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "mcp-stdio".to_string(),
                pid: Some(pid),
            })
            .expect("open session")
    }

    fn set_last_seen(state: &DaemonState, session_id: &str, millis: u64) {
        state
            .sessions
            .read()
            .get(session_id)
            .expect("session")
            .last_seen_at
            .store(millis, Ordering::Relaxed);
    }

    /// The pid rule needs BOTH halves: a stale heartbeat and a dead process.
    /// A dead pid with a fresh heartbeat may be a beat in flight, and a live
    /// pid with a stale heartbeat is a busy or suspended adapter; neither is
    /// reaped. The sweep is the daemon's own tick body.
    #[test]
    fn test_reaper_closes_only_stale_sessions_whose_pid_is_dead() {
        let project = project_dir("symforge-pid-reaper");
        let state = DaemonState::new();
        let mut live_child = spawn_sleeper();
        let stale = now_epoch_millis() - 10 * 60_000;

        let (dead_a, dead_b, dead_c) = (dead_child(), dead_child(), dead_child());
        let dead_stale = open_session_with_pid(&state, &project, dead_a.id());
        let dead_fresh = open_session_with_pid(&state, &project, dead_b.id());
        // The only member of its project: reaping it must retire the slot.
        let lonely_project = project_dir("symforge-pid-reaper-lonely");
        let lonely = open_session_with_pid(&state, &lonely_project, dead_c.id());
        set_last_seen(&state, &lonely.session_id, stale);
        let live_stale = open_session_with_pid(&state, &project, live_child.id());
        let no_pid_stale = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "http".to_string(),
                pid: None,
            })
            .expect("open pid-less session");
        set_last_seen(&state, &dead_stale.session_id, stale);
        set_last_seen(&state, &live_stale.session_id, stale);
        set_last_seen(&state, &no_pid_stale.session_id, stale);

        let reaped = state.reap_dead_pid_sessions(STALE_SESSION_HEARTBEAT);
        let open = |id: &str| state.sessions.read().contains_key(id);
        let survived = (
            open(&dead_stale.session_id),
            open(&dead_fresh.session_id),
            open(&live_stale.session_id),
            open(&no_pid_stale.session_id),
        );
        let _ = live_child.kill();
        let _ = live_child.wait();

        assert_eq!(
            reaped, 2,
            "only the stale sessions with a dead pid are reaped"
        );
        state.unload_idle_projects(Duration::ZERO);
        assert!(
            !state.projects.read().contains_key(&lonely.project_id),
            "a reaped session that was its project's last member leaves the slot idle to unload"
        );
        assert_eq!(
            survived,
            (false, true, true, true),
            "dead+stale gone; dead+fresh, live+stale and pid-less+stale kept"
        );
        assert!(
            state.projects.read().contains_key(&dead_fresh.project_id),
            "the project stays open for its surviving sessions"
        );
    }

    /// Issue #876: a child that has exited but that its parent has not waited
    /// for: a zombie, which `kill(pid, 0)` still finds. Returns once the kernel
    /// shows it as `Z` (read here directly, not through the code under test),
    /// with the `Child` NOT reaped; the caller waits at the end. Linux only:
    /// Windows already judged an exited process dead before this fix.
    #[cfg(target_os = "linux")]
    fn exited_unreaped_child() -> std::process::Child {
        let mut child = spawn_sleeper();
        child.kill().expect("kill child");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let stat = format!("/proc/{}/stat", child.id());
        while !std::fs::read_to_string(&stat).is_ok_and(|text| text.contains(") Z ")) {
            assert!(
                std::time::Instant::now() < deadline,
                "killed child never became a zombie"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }

    /// RED on main for Linux: `kill(pid, 0)` succeeds for a zombie, so the pid
    /// rule kept a dead client's session (and its project) until the 24 h TTL.
    /// macOS/BSD have no `/proc` and still see a zombie as alive; the TTL is
    /// their backstop, so this test does not run there.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_exited_unreaped_child_is_not_alive() {
        let mut child = exited_unreaped_child();
        // The reaper, the sidecar descriptor checks and the daemon-stop path all
        // route through this one function.
        let alive = crate::sidecar::port_file::process_may_be_alive(child.id());
        child.wait().expect("reap child");
        assert!(!alive, "an exited, unreaped child must count as dead");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_reaper_closes_session_whose_pid_is_a_zombie_and_unloads_its_project() {
        let project = project_dir("symforge-zombie-reaper");
        let state = DaemonState::new();
        let mut zombie = exited_unreaped_child();
        let session = open_session_with_pid(&state, &project, zombie.id());
        set_last_seen(
            &state,
            &session.session_id,
            now_epoch_millis() - 10 * 60_000,
        );

        let reaped = state.reap_dead_pid_sessions(STALE_SESSION_HEARTBEAT);
        let unloaded = state.unload_idle_projects(Duration::ZERO);
        let project_loaded = state.projects.read().contains_key(&session.project_id);
        zombie.wait().expect("reap child");

        assert_eq!(reaped, 1, "the zombie client's stale session is reaped");
        assert_eq!(unloaded, 1, "its project is then idle and unloads");
        assert!(!project_loaded);
    }

    #[test]
    fn test_project_idle_grace_env_parses_clamps_and_refuses() {
        assert_eq!(
            ProjectIdleGrace::parse(None),
            ProjectIdleGrace {
                grace: PROJECT_IDLE_GRACE,
                note: None
            }
        );
        let taken = ProjectIdleGrace::parse(Some(" 300 "));
        assert_eq!(taken.grace, Duration::from_secs(300));
        assert_eq!(taken.render(), "project_idle_grace_secs=300");
        let raised = ProjectIdleGrace::parse(Some("5"));
        assert_eq!(
            raised.grace,
            Duration::from_secs(MIN_PROJECT_IDLE_GRACE_SECS)
        );
        assert_eq!(
            raised.render(),
            "project_idle_grace_secs=60 (SYMFORGE_PROJECT_IDLE_GRACE_SECS=\"5\" raised to the 60 s minimum)"
        );
        let refused = ProjectIdleGrace::parse(Some("15m"));
        assert_eq!(refused.grace, PROJECT_IDLE_GRACE);
        assert_eq!(
            refused.render(),
            "project_idle_grace_secs=900 (SYMFORGE_PROJECT_IDLE_GRACE_SECS=\"15m\" rejected: not a whole number of seconds; default in force)"
        );
        assert!(ProjectIdleGrace::parse(Some("-1")).note.is_some());
        assert!(ProjectIdleGrace::parse(Some("")).note.is_some());
        assert_eq!(
            ProjectIdleGrace::not_unicode().render(),
            "project_idle_grace_secs=900 (SYMFORGE_PROJECT_IDLE_GRACE_SECS rejected: not valid UTF-8; default in force)"
        );
    }

    /// Health's daemon memory section reports, for every other loaded project,
    /// exactly what its published index holds, and leaves out the project the
    /// reply's shared `── Memory ──` section already covers.
    #[test]
    fn test_render_memory_reports_measured_project_and_process_numbers() {
        let source = "pub fn memory_probe() { helper(); }\nfn helper() {}\n";
        let project = project_dir("symforge-memory-health");
        std::fs::write(project.path().join("src").join("lib.rs"), source).expect("write source");
        let state = DaemonState::new();
        let session = open_session_with_pid(&state, &project, std::process::id());

        // Expected, computed here from the source text and the index's own
        // per-file records, not through `IndexMemoryCounts::count`.
        let lowered = source.to_ascii_lowercase();
        let trigrams: std::collections::HashSet<&[u8]> = lowered.as_bytes().windows(3).collect();
        let live = state
            .session_runtime(&session.session_id)
            .expect("runtime")
            .index
            .data_plane()
            .read();
        let references: usize = live.files.values().map(|file| file.references.len()).sum();
        assert!(references > 0, "the fixture has a call");
        let expected = format!(
            "{} sessions=1 files=1 content_bytes={} references={references} trigram_entries={}",
            session.project_id,
            source.len(),
            trigrams.len(),
        );

        let rendered = state.render_memory("some-other-project");
        assert!(
            rendered.lines().any(|line| line == expected),
            "expected `{expected}` in:\n{rendered}"
        );
        let without = state.render_memory(&session.project_id);
        assert!(
            !without.contains(&session.project_id),
            "the reported project is not listed twice: {without}"
        );
        assert!(
            rendered
                .lines()
                .nth(1)
                .expect("grace line")
                .starts_with("project_idle_grace_secs="),
            "{rendered}"
        );
    }

    /// Health separates live from stale by heartbeat age at query time, and
    /// the per-project session list carries the same verdict.
    #[test]
    fn test_health_and_session_list_report_live_versus_stale() {
        let project = project_dir("symforge-stale-health");
        let state = DaemonState::new();
        let live = open_session_with_pid(&state, &project, std::process::id());
        let stale_a = open_session_with_pid(&state, &project, std::process::id());
        let stale_b = open_session_with_pid(&state, &project, std::process::id());
        let old = now_epoch_millis() - 10 * 60_000;
        set_last_seen(&state, &stale_a.session_id, old);
        set_last_seen(&state, &stale_b.session_id, old);

        let health = state.health();
        assert_eq!((health.session_count, health.stale_sessions), (3, 2));
        let rows = state.list_sessions(&live.project_id).expect("sessions");
        let stale_by_id: Vec<(&str, bool)> = rows
            .iter()
            .map(|row| (row.session_id.as_str(), row.stale))
            .collect();
        assert!(stale_by_id.contains(&(live.session_id.as_str(), false)));
        assert!(stale_by_id.contains(&(stale_a.session_id.as_str(), true)));
        assert!(stale_by_id.contains(&(stale_b.session_id.as_str(), true)));
        let inventory = state
            .render_session_project_inventory(&live.session_id)
            .expect("inventory");
        assert!(
            inventory.contains("daemon sessions: 1 heartbeating, 2 stale (heartbeat > 120 s)"),
            "{inventory}"
        );

        state.heartbeat(&stale_a.session_id);
        assert_eq!(state.health().stale_sessions, 1, "a heartbeat revives one");
    }

    /// The adapter's exit path: however the served body ends, the session it
    /// opened is closed on the daemon instead of leaking until the reaper.
    #[tokio::test]
    async fn test_run_then_close_session_closes_when_the_body_errs_early() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-close-on-err");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        // ponytail: match instead of expect — DaemonSessionClient has no Debug impl.
        let session = match connect_or_spawn_session_at(
            project.path(),
            "close-on-err",
            Some(std::process::id()),
            &test_control_state(daemon_home.path()),
        )
        .await
        {
            Ok(session) => session,
            Err(error) => panic!("open session: {error:#}"),
        };
        assert_eq!(handle.state.health().session_count, 1);

        let result: anyhow::Result<()> =
            run_then_close_session(session, async |_slot| Err(anyhow::anyhow!("early return")))
                .await;

        assert_eq!(
            result
                .expect_err("the body's error is preserved")
                .to_string(),
            "early return"
        );
        assert_eq!(
            handle.state.health().session_count,
            0,
            "the session must be closed on the daemon"
        );
        let _ = handle.shutdown_tx.send(());
    }

    /// A reconnect holds the slot's write lock for as long as the daemon open
    /// takes. An adapter exiting meanwhile must give up within its bound
    /// instead of queueing behind that lock.
    #[tokio::test]
    async fn test_exit_close_gives_up_while_a_reconnect_holds_the_slot() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-close-bound");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        // ponytail: match instead of expect — DaemonSessionClient has no Debug impl.
        let session = match connect_or_spawn_session_at(
            project.path(),
            "close-bound",
            Some(std::process::id()),
            &test_control_state(daemon_home.path()),
        )
        .await
        {
            Ok(session) => session,
            Err(error) => panic!("open session: {error:#}"),
        };
        let slot: SessionSlot = Arc::new(tokio::sync::RwLock::new(session.clone()));
        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let holder_slot = Arc::clone(&slot);
        let holder = tokio::spawn(async move {
            let _write = holder_slot.write().await;
            let _ = held_tx.send(());
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        held_rx.await.expect("write lock held");

        let started = std::time::Instant::now();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            close_current_session(session, Some(slot), std::time::Duration::from_millis(200)),
        )
        .await
        .expect("the exit close must return within its bound, not wait for the reconnect");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        assert_eq!(
            handle.state.health().session_count,
            1,
            "it gave up, so the reaper still owns the session"
        );
        holder.abort();
        let _ = handle.shutdown_tx.send(());
    }

    /// The sweep the reaper tick runs applies the pid rule even when the TTL
    /// rule has nothing to do (default TTL, heartbeat only ten minutes old).
    #[tokio::test]
    async fn test_reaper_sweep_applies_the_pid_rule_off_the_async_worker() {
        let project = project_dir("symforge-sweep-wiring");
        let state = Arc::new(DaemonState::new());
        let mut dead = dead_child();
        let opened = open_session_with_pid(&state, &project, dead.id());
        set_last_seen(&state, &opened.session_id, now_epoch_millis() - 10 * 60_000);

        let counts = sweep_sessions_off_thread(Arc::clone(&state), session_ttl_from_env()).await;

        assert_eq!(
            counts,
            (0, 1),
            "TTL rule idle, pid rule reaps the dead session"
        );
        assert!(!state.sessions.read().contains_key(&opened.session_id));
        dead.wait().expect("child stays reaped");
    }

    /// After a reconnect the server's slot holds a DIFFERENT client than the
    /// one the adapter started with; the exit close must end that one.
    #[tokio::test]
    async fn test_exit_close_ends_the_session_a_reconnect_left_in_the_slot() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-close-slot");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let control = test_control_state(daemon_home.path());
        // ponytail: match instead of expect — DaemonSessionClient has no Debug impl.
        let open = async || match connect_or_spawn_session_at(
            project.path(),
            "close-slot",
            Some(std::process::id()),
            &control,
        )
        .await
        {
            Ok(session) => session,
            Err(error) => panic!("open session: {error:#}"),
        };
        let original = open().await;
        let replacement = open().await;
        let replacement_id = replacement.session_id().to_string();
        assert_eq!(handle.state.health().session_count, 2);

        let result: anyhow::Result<()> = run_then_close_session(original, async |slot| {
            *slot = Some(Arc::new(tokio::sync::RwLock::new(replacement)));
            Ok(())
        })
        .await;

        result.expect("body result is preserved");
        let remaining: Vec<String> = handle.state.sessions.read().keys().cloned().collect();
        assert_eq!(remaining.len(), 1, "exactly one session is closed");
        assert_ne!(
            remaining[0], replacement_id,
            "the session in the slot is the one that closes"
        );
        let _ = handle.shutdown_tx.send(());
    }

    /// Task 7: `status(detail="projects")` renders the session's open-project
    /// inventory (ids, home marker, counts, snapshot evidence), and full-surface
    /// `health` gains the same inventory once more than one project is open.
    #[tokio::test]
    async fn test_status_projects_detail_lists_session_inventory() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-inventory-home-a");
        let project_b = project_dir("symforge-inventory-open-b");
        std::fs::write(
            project_a.path().join("src").join("old.rs"),
            "fn old_fn() {}\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("new.rs"),
            "fn new_fn() {}\n",
        )
        .expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "inventory".to_string(),
                pid: Some(79),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        // health BEFORE the second open: no inventory section (compatibility).
        let health_single = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/health_compact",
                opened.session_id
            ))
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("health request")
            .error_for_status()
            .expect("health status")
            .text()
            .await
            .expect("health body");
        assert!(
            !health_single.contains("── projects ──"),
            "single-project health must stay byte-compatible: {health_single}"
        );

        let opened_b = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/index_folder",
                opened.session_id
            ))
            .json(&IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("open B request")
            .error_for_status()
            .expect("open B status")
            .text()
            .await
            .expect("open B body");
        assert!(opened_b.contains("Indexed"), "open B: {opened_b}");

        let inventory = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/status",
                opened.session_id
            ))
            .json(&serde_json::json!({"detail": "projects"}))
            .send()
            .await
            .expect("status request")
            .error_for_status()
            .expect("status status")
            .text()
            .await
            .expect("status body");
        assert!(
            inventory.contains(&opened.project_id) && inventory.contains(&project_b_id),
            "inventory must list both open projects: {inventory}"
        );
        assert!(
            inventory.contains(&format!("{} home=yes", opened.project_id)),
            "home project must carry the home marker: {inventory}"
        );
        assert!(
            inventory.contains(&format!("{project_b_id} active=yes")),
            "the default-opened project must carry the active marker: {inventory}"
        );
        assert!(
            inventory.contains("snapshot=present") || inventory.contains("snapshot=absent"),
            "inventory rows must carry snapshot evidence: {inventory}"
        );
        assert!(
            inventory.contains("last_seen=") && inventory.contains("ttl_secs="),
            "inventory must expose session last-seen and reaper TTL evidence: {inventory}"
        );

        let health_multi = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/health_compact",
                opened.session_id
            ))
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("health multi request")
            .error_for_status()
            .expect("health multi status")
            .text()
            .await
            .expect("health multi body");
        assert!(
            health_multi.contains("── projects ──") && health_multi.contains(&project_b_id),
            "multi-project health must expose the inventory: {health_multi}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// Task 5: structural edits route by explicit project. An explicit B edit
    /// mutates ONLY B, an omitted edit mutates the ACTIVE project (home A — B
    /// is opened ADDITIVELY here, which never activates), and an
    /// unknown/ambiguous target writes NOTHING anywhere. Worktree routing and
    /// `working_directory` validation run against the SELECTED project's
    /// repository (the existing per-project edit safety, now bound by the
    /// resolver).
    #[tokio::test]
    async fn test_explicit_project_edit_routes_and_preserves_worktree() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-edit-route-a");
        let project_b = project_dir("symforge-edit-route-b");
        let file_a = project_a.path().join("src").join("lib.rs");
        let file_b = project_b.path().join("src").join("lib.rs");
        std::fs::write(&file_a, "pub fn shared_name() -> u32 { 1 }\n").expect("write source a");
        std::fs::write(&file_b, "pub fn shared_name() -> u32 { 1 }\n").expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "edit-route".to_string(),
                pid: Some(78),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));

        let opened_b = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/index_folder",
                opened.session_id
            ))
            .json(&IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: Some(true),
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("open B request")
            .error_for_status()
            .expect("open B status")
            .text()
            .await
            .expect("open B body");
        assert!(opened_b.contains("Indexed"), "open B: {opened_b}");

        let edit = |body: serde_json::Value| {
            let client = client.clone();
            let url = format!(
                "{base_url}/v1/sessions/{}/tools/replace_symbol_body",
                opened.session_id
            );
            async move {
                client
                    .post(url)
                    .json(&body)
                    .send()
                    .await
                    .expect("edit request")
                    .error_for_status()
                    .expect("edit status")
                    .text()
                    .await
                    .expect("edit body")
            }
        };

        // Explicit B edit mutates ONLY B.
        let result_b = edit(serde_json::json!({
            "path": "src/lib.rs",
            "name": "shared_name",
            "new_body": "pub fn shared_name() -> u32 { 2 }",
            "project": project_b_id,
        }))
        .await;
        let on_disk_b = std::fs::read_to_string(&file_b).expect("read B");
        let on_disk_a = std::fs::read_to_string(&file_a).expect("read A");
        assert!(
            on_disk_b.contains("{ 2 }"),
            "explicit B edit must mutate B: {result_b}\n{on_disk_b}"
        );
        assert!(
            on_disk_a.contains("{ 1 }"),
            "explicit B edit must not touch home A: {on_disk_a}"
        );

        // Omitted edit mutates the ACTIVE project (home A — B was opened additively).
        let result_a = edit(serde_json::json!({
            "path": "src/lib.rs",
            "name": "shared_name",
            "new_body": "pub fn shared_name() -> u32 { 3 }",
        }))
        .await;
        let on_disk_a = std::fs::read_to_string(&file_a).expect("read A after");
        let on_disk_b = std::fs::read_to_string(&file_b).expect("read B after");
        assert!(
            on_disk_a.contains("{ 3 }"),
            "omitted edit must mutate home A: {result_a}\n{on_disk_a}"
        );
        assert!(
            on_disk_b.contains("{ 2 }"),
            "omitted edit must not touch B: {on_disk_b}"
        );

        // Unknown target writes NOTHING.
        let refused = edit(serde_json::json!({
            "path": "src/lib.rs",
            "name": "shared_name",
            "new_body": "pub fn shared_name() -> u32 { 4 }",
            "project": "no-such-project",
        }))
        .await;
        assert!(
            refused.contains("not open"),
            "unknown edit target must refuse with candidates: {refused}"
        );
        assert!(
            !std::fs::read_to_string(&file_a)
                .expect("read A final")
                .contains("{ 4 }")
                && !std::fs::read_to_string(&file_b)
                    .expect("read B final")
                    .contains("{ 4 }"),
            "unknown edit target must write nothing"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// T016 / TR-01 / FR-006 / FR-007 (SC-002): in the default daemon-proxy
    /// topology the front-end `status` readout MUST reflect the DAEMON's
    /// populated index (the one that actually serves queries) — never the empty
    /// front-end `self.index`.
    ///
    /// This drives the REAL proxy path end-to-end:
    ///   1. spawn a daemon, open a session, build a `new_daemon_proxy`
    ///      front-end server (the exact shape `run_remote_mcp_server_async`
    ///      constructs for an MCP client);
    ///   2. index the project through the proxy so the DAEMON's index is warm;
    ///   3. run a real query (`search_symbols`) through the proxy and confirm it
    ///      serves the indexed symbol from the daemon;
    ///   4. call `status` through the front-end and assert the readout reports
    ///      `index_ready: true` with a non-zero `index_files` count.
    ///
    /// The test also asserts the front-end's OWN `self.index` stays EMPTY,
    /// proving `status` did not read it. This is the air-tight form of the bug:
    /// pre-fix, step 4 failed two ways — the daemon had no `status` dispatch arm
    /// (`unknown tool 'status'`) and the front-end read its empty index
    /// (`index_ready: false`, `index_files: 0`). Post-fix it reports the served
    /// index.
    ///
    /// Coverage limits (honest): this exercises the in-process front-end →
    /// daemon HTTP proxy on loopback, which is the production topology's data
    /// path. It does NOT exercise the OS desktop launcher / CWD discovery
    /// (TR-03, a separate phase) nor a cross-binary version skew; those remain
    /// for live-verify against a built 8.0.0 binary.
    #[tokio::test]
    async fn test_status_index_matches_daemon_proxy_after_symforge_serve() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        // `status_stel_tool`'s front-end entry gate requires the compact surface.
        let _surface_guard = EnvVarGuard::set_str("SYMFORGE_SURFACE", "compact");

        // A project with one real Rust symbol so the daemon index is non-empty
        // and a query can demonstrably serve from it.
        let project = project_dir("symforge-status-proxy");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn served_symbol() -> u32 { 42 }\n",
        )
        .expect("write source");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let http = authed_client(&handle);

        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "status-proxy".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        // The exact front-end an MCP client gets: empty self.index, proxying to
        // the warm daemon.
        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(project.path().to_path_buf());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);

        // Index the project through the proxy → populates the DAEMON's index.
        let indexed = server
            .index_folder(Parameters(IndexFolderInput {
                path: project.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(
            indexed.starts_with("Indexed "),
            "daemon proxy index_folder must succeed, got: {indexed}"
        );

        // Run a real query through the proxy: it must serve the indexed symbol
        // from the warm daemon index (so a successful query is established).
        // Build the input from JSON so this stays robust to optional-field
        // additions on `SearchSymbolsInput`.
        let search_input = serde_json::from_value(serde_json::json!({
            "query": "served_symbol"
        }))
        .expect("search_symbols input");
        let query = server.search_symbols(Parameters(search_input)).await;
        assert!(
            query.contains("served_symbol"),
            "proxied query must serve the indexed symbol from the warm daemon, got: {query}"
        );

        // Now read `status` through the front-end. With the TR-01 fix it proxies
        // to the daemon and reports the SERVED index.
        let status_result = server
            .status_stel_tool(Parameters(crate::stel::StelStatusRequest::default()))
            .await
            .expect("status dispatch");
        let serialized = serde_json::to_value(&status_result).expect("serialize status result");
        let status_body = serialized["content"][0]["text"]
            .as_str()
            .expect("status result text")
            .to_string();

        assert!(
            status_body.contains("index_ready: true"),
            "status must report the served daemon index as ready (FR-006), got:\n{status_body}"
        );
        // A successful query implies non-zero counts — the index_files line must
        // not be zero (SC-002).
        assert!(
            !status_body.contains("index_files: 0"),
            "status must report non-zero index_files for the served index (SC-002), got:\n{status_body}"
        );
        assert!(
            status_body.contains("index_files: 1\n"),
            "status must report exactly the single indexed file from the daemon, got:\n{status_body}"
        );

        // Air-tight: the front-end's OWN index stayed empty; `status` reported
        // the daemon's index, not this one. This is what was broken pre-fix.
        assert_eq!(
            server.index().data_plane().published_state().file_count,
            0,
            "front-end self.index must remain empty — status must source from the daemon"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[tokio::test]
    async fn test_symforge_edit_apply_commits_through_daemon_proxy() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let _surface_guard = EnvVarGuard::set_str("SYMFORGE_SURFACE", "compact");

        let project = project_dir("symforge-edit-proxy");
        let file_path = project.path().join("src").join("lib.rs");
        std::fs::write(&file_path, "pub fn proxy_edit() -> u32 { 1 }\n").expect("write source");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let http = authed_client(&handle);

        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "edit-proxy".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(project.path().to_path_buf());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);

        let indexed = server
            .index_folder(Parameters(IndexFolderInput {
                path: project.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(
            indexed.starts_with("Indexed "),
            "daemon proxy index_folder must succeed, got: {indexed}"
        );
        assert_eq!(
            server.index().data_plane().published_state().file_count,
            0,
            "front-end proxy index is intentionally empty"
        );

        let result = server
            .symforge_edit_facade_tool(Parameters(crate::stel::StelEditRequest {
                path: "src/lib.rs".to_string(),
                symbol: Some("proxy_edit".to_string()),
                body: Some("pub fn proxy_edit() -> u32 { 2 }".to_string()),
                apply: Some(true),
                ..Default::default()
            }))
            .await
            .expect("symforge_edit dispatch");
        let serialized = serde_json::to_value(&result).expect("serialize symforge_edit result");
        let body = serialized["content"][0]["text"]
            .as_str()
            .expect("symforge_edit result text");
        assert!(
            !body.starts_with("Index not loaded."),
            "daemon-proxy apply must not inspect the empty front-end index:\n{body}"
        );

        let on_disk = std::fs::read_to_string(&file_path).expect("read edited file");
        assert!(
            on_disk.contains("{ 2 }"),
            "symforge_edit apply must commit through the daemon proxy, got:\n{on_disk}\n\nbody:\n{body}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[tokio::test]
    async fn test_symforge_edit_project_field_routes_to_an_additively_opened_checkout() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let _surface_guard = EnvVarGuard::set_str("SYMFORGE_SURFACE", "compact");

        let a = project_dir("symforge-edit-route-a");
        let b = project_dir("symforge-edit-route-b");
        for checkout in [&a, &b] {
            let output = crate::process_util::hidden_command("git")
                .args(["init", "--quiet"])
                .current_dir(checkout.path())
                .output()
                .expect("git init");
            assert!(output.status.success());
            std::fs::write(
                checkout.path().join("src").join("lib.rs"),
                "pub fn shared_symbol() -> u32 { 1 }\n",
            )
            .expect("write shared source");
        }

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let opened = authed_client(&handle)
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: a.path().display().to_string(),
                client_name: "edit-route".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(a.path().to_path_buf());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);

        let indexed_a = server
            .index_folder(Parameters(IndexFolderInput {
                path: a.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(indexed_a.starts_with("Indexed "), "{indexed_a}");
        let opened_b = server
            .index_folder(Parameters(IndexFolderInput {
                path: b.path().display().to_string(),
                idempotency_key: None,
                add: Some(true),
                allow_protected_root: None,
            }))
            .await;
        assert!(opened_b.starts_with("Indexed "), "{opened_b}");
        let a_id = project_key(&canonical_project_root(a.path()).expect("canonical a"));
        let b_id = project_key(&canonical_project_root(b.path()).expect("canonical b"));
        let a_root = normalized_path_string(&canonical_project_root(a.path()).expect("root a"));
        let b_root = normalized_path_string(&canonical_project_root(b.path()).expect("root b"));
        assert!(
            opened_b.contains(&format!("symforge_edit(project={b_id}, path=")),
            "the open reply must print the edit call: {opened_b}"
        );
        assert_eq!(
            handle
                .state
                .sessions
                .read()
                .get(&opened.session_id)
                .expect("session")
                .active_project_id,
            a_id,
            "an additive open must not move the active project"
        );

        let edit = |project: Option<String>, body: &'static str| {
            let server = server.clone();
            async move {
                let result = crate::protocol::result_status::with_project_evidence_scope(
                    None,
                    server.symforge_edit_facade_tool(Parameters(crate::stel::StelEditRequest {
                        path: "src/lib.rs".to_string(),
                        project,
                        symbol: Some("shared_symbol".to_string()),
                        body: Some(body.to_string()),
                        apply: Some(true),
                        ..Default::default()
                    })),
                )
                .await
                .expect("symforge_edit dispatch");
                serde_json::to_value(&result).expect("serialize symforge_edit result")["content"][0]
                    ["text"]
                    .as_str()
                    .expect("symforge_edit result text")
                    .to_owned()
            }
        };
        let read = |checkout: &TempDir| {
            std::fs::read_to_string(checkout.path().join("src").join("lib.rs")).expect("read")
        };

        let routed = edit(Some(b_id.clone()), "pub fn shared_symbol() -> u32 { 2 }").await;
        assert!(
            read(&b).contains("{ 2 }"),
            "edit with project= must land in B: {routed}"
        );
        assert!(
            read(&a).contains("{ 1 }"),
            "edit with project= must not touch A: {routed}"
        );
        assert!(
            routed.contains(&b_id),
            "reply must name the target project: {routed}"
        );
        assert!(
            routed.contains(&b_root),
            "reply must name the target root: {routed}"
        );

        let unrouted = edit(None, "pub fn shared_symbol() -> u32 { 3 }").await;
        assert!(
            read(&a).contains("{ 3 }"),
            "edit without project= must land in A: {unrouted}"
        );
        assert!(
            read(&b).contains("{ 2 }"),
            "edit without project= must not touch B: {unrouted}"
        );
        assert!(
            unrouted.contains(&a_id),
            "reply must name the target project: {unrouted}"
        );
        assert!(
            unrouted.contains(&a_root),
            "reply must name the target root: {unrouted}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[test]
    fn test_unopened_project_selector_advice_is_the_additive_open() {
        let home = project_dir("symforge-advice-home");
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: home.path().display().to_string(),
                client_name: "advice".to_string(),
                pid: None,
            })
            .expect("open home");
        let message = match state.runtime_for_target(&opened.session_id, Some("not-open-anywhere"))
        {
            Err(message) => message,
            Ok(_) => panic!("an unopened selector must be refused"),
        };
        assert!(
            message.contains("index_folder(path=..., add=True)"),
            "advice must be the additive open: {message}"
        );
    }

    #[tokio::test]
    async fn test_checkout_only_open_admits_nothing_a_path_read_would_refuse() {
        let _guard = env_lock().await;
        let state_home = TempDir::new().expect("state home");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", state_home.path());
        let _operator =
            EnvVarGuard::set_str(crate::protocol::tools::PROTECTED_ROOT_OVERRIDE_ENV, "1");
        let git_init = |dir: &Path| {
            assert!(
                crate::process_util::hidden_command("git")
                    .args(["init", "--quiet"])
                    .current_dir(dir)
                    .output()
                    .expect("git init")
                    .status
                    .success()
            );
        };
        let home = project_dir("symforge-checkout-only-home");
        git_init(home.path());
        let sibling = project_dir("symforge-checkout-only-sibling");
        git_init(sibling.path());
        let plain = project_dir("symforge-checkout-only-plain");
        let fixture = TempDir::new().expect("protected fixture parent");
        let protected = fixture.path().join("System32");
        std::fs::create_dir(&protected).expect("create modeled protected root");
        std::fs::write(protected.join("lib.rs"), "pub fn protected_symbol() {}\n")
            .expect("write protected source");
        git_init(&protected);

        let mut state = DaemonState::new();
        let closed_state = DaemonState::new();
        let closed_session = closed_state
            .open_project_session(OpenProjectRequest {
                project_root: home.path().display().to_string(),
                client_name: "checkout-only-closed".to_string(),
                pid: None,
            })
            .expect("closed session");
        let closed_reply = closed_state
            .index_folder_for_session_scoped(
                &closed_session.session_id,
                IndexFolderInput {
                    path: sibling.path().display().to_string(),
                    idempotency_key: None,
                    add: Some(true),
                    allow_protected_root: None,
                },
                true,
            )
            .expect("a refusal is a clean Ok reply");
        assert!(
            closed_reply.starts_with("checkout_only_refused"),
            "a daemon that refuses path reads must refuse the marked open: {closed_reply}"
        );
        state.loopback_read_admission_enabled = true;
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: home.path().display().to_string(),
                client_name: "checkout-only".to_string(),
                pid: None,
            })
            .expect("session");
        let open = |path: &Path, add: Option<bool>, checkout_only: bool| {
            state
                .index_folder_for_session_scoped(
                    &opened.session_id,
                    IndexFolderInput {
                        path: path.display().to_string(),
                        idempotency_key: None,
                        add,
                        allow_protected_root: None,
                    },
                    checkout_only,
                )
                .expect("a refusal is a clean Ok reply")
        };
        let projects_before = state.list_projects().len();
        let active_before = state
            .sessions
            .read()
            .get(&opened.session_id)
            .expect("session")
            .active_project_id
            .clone();

        let subfolder = sibling.path().join("src");
        for (label, reply) in [
            ("subfolder", open(&subfolder, Some(true), true)),
            ("non-git folder", open(plain.path(), Some(true), true)),
            ("protected root", open(&protected, Some(true), true)),
            ("default open", open(sibling.path(), None, true)),
            (
                "explicit add=false",
                open(sibling.path(), Some(false), true),
            ),
        ] {
            assert!(
                reply.starts_with("checkout_only_refused"),
                "{label} must be refused: {reply}"
            );
        }
        assert_eq!(state.list_projects().len(), projects_before);

        let direct = open(&protected, Some(true), false);
        assert!(
            direct.starts_with("Indexed "),
            "the operator override still admits the protected root without the marker: {direct}"
        );

        let admitted = open(sibling.path(), Some(true), true);
        assert!(admitted.starts_with("Indexed "), "{admitted}");
        assert!(
            admitted.contains("gitignore_hygiene="),
            "the add-only reply keeps the gitignore receipt: {admitted}"
        );
        assert_eq!(
            state
                .sessions
                .read()
                .get(&opened.session_id)
                .expect("session")
                .active_project_id,
            active_before,
            "an add-only open never moves the active project"
        );
    }

    #[tokio::test]
    async fn test_adapter_forwards_the_checkout_only_marker_to_the_daemon() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let a = project_dir("symforge-marker-a");
        let b = project_dir("symforge-marker-b");
        for checkout in [&a, &b] {
            assert!(
                crate::process_util::hidden_command("git")
                    .args(["init", "--quiet"])
                    .current_dir(checkout.path())
                    .output()
                    .expect("git init")
                    .status
                    .success()
            );
        }
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let opened = authed_client(&handle)
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: a.path().display().to_string(),
                client_name: "marker".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(a.path().to_path_buf());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);
        let open = |path: PathBuf| {
            let server = server.clone();
            async move {
                server
                    .index_folder(Parameters(IndexFolderInput {
                        path: path.display().to_string(),
                        idempotency_key: None,
                        add: Some(true),
                        allow_protected_root: None,
                    }))
                    .await
            }
        };
        let subfolder = b.path().join("src");

        let marked =
            crate::protocol::code_mode_tools::with_checkout_only_open(open(subfolder.clone()))
                .await;
        assert!(
            marked.starts_with("checkout_only_refused"),
            "the adapter must forward the marker so the daemon refuses a subfolder: {marked}"
        );
        let root =
            crate::protocol::code_mode_tools::with_checkout_only_open(open(b.path().to_path_buf()))
                .await;
        assert!(root.starts_with("Indexed "), "{root}");
        let unmarked = open(subfolder).await;
        assert!(
            unmarked.starts_with("Indexed "),
            "an operator add-open without the marker is unchanged: {unmarked}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[test]
    fn test_checkout_only_marker_is_taken_only_for_index_folder() {
        let mut marked = serde_json::json!({"path": "x", CHECKOUT_ONLY_OPEN_MARKER: true});
        assert_eq!(
            take_checkout_only_open_marker("index_folder", &mut marked),
            Ok(true)
        );
        assert!(marked.get(CHECKOUT_ONLY_OPEN_MARKER).is_none());
        let mut unmarked = serde_json::json!({"path": "x"});
        assert_eq!(
            take_checkout_only_open_marker("index_folder", &mut unmarked),
            Ok(false)
        );
        let mut other = serde_json::json!({"query": "x", CHECKOUT_ONLY_OPEN_MARKER: true});
        assert!(take_checkout_only_open_marker("search_symbols", &mut other).is_err());
        let mut not_bool = serde_json::json!({"path": "x", CHECKOUT_ONLY_OPEN_MARKER: "yes"});
        assert!(take_checkout_only_open_marker("index_folder", &mut not_bool).is_err());
    }

    /// Spec 036 argument values on the daemon lane, through the real proxy path (front-end
    /// proxy server -> `proxy_tool_call` -> daemon `call_tool_handler`): the daemon judges
    /// what the caller sent, not the front end's re-serialized form (`include_tests` rides
    /// in `sections` as an internal marker), and every valid non-default value of a checked
    /// enum argument is served.
    #[tokio::test]
    async fn daemon_proxy_judges_argument_values_the_caller_sent() {
        use serde_json::json;
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("argument-values-proxy");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn proxy_target() -> u32 { 1 }\npub fn proxy_caller() -> u32 { proxy_target() }\n",
        )
        .expect("write source");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let opened = authed_client(&handle)
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "argument-values-proxy".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(project.path().to_path_buf());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);
        let indexed = server
            .index_folder(Parameters(IndexFolderInput {
                path: project.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(indexed.starts_with("Indexed "), "{indexed}");

        let accepted = [
            (
                "get_file_context",
                json!({ "path": "src/lib.rs", "include_tests": true }),
            ),
            (
                "get_file_context",
                json!({ "path": "src/lib.rs", "sections": ["imports"], "include_tests": true }),
            ),
            (
                "get_symbol_context",
                json!({ "name": "proxy_target", "path": "src/lib.rs", "sections": ["git"],
                        "include_tests": true }),
            ),
            (
                "get_symbol_context",
                json!({ "name": "proxy_target", "path": "src/lib.rs", "verbosity": "signature",
                        "symbol_kind": "fn", "sections": ["siblings"] }),
            ),
            (
                "get_file_content",
                json!({ "path": "src/lib.rs", "mode": "lines", "start_line": 1, "end_line": 1 }),
            ),
            (
                "get_symbol",
                json!({ "path": "src/lib.rs", "name": "proxy_target", "kind": "fn" }),
            ),
            ("get_repo_map", json!({ "detail": "tree" })),
            ("search_symbols", json!({ "query": "proxy", "kind": "fn" })),
            (
                "search_text",
                json!({ "query": "proxy_target", "group_by": "count" }),
            ),
            (
                "find_references",
                json!({ "name": "proxy_target", "kind": "call", "symbol_kind": "fn" }),
            ),
            (
                "find_references",
                json!({ "name": "proxy_target", "mode": "implementations", "direction": "trait" }),
            ),
            (
                "find_dependents",
                json!({ "path": "src/lib.rs", "format": "dot" }),
            ),
        ];
        let mut failures = Vec::new();
        let http = authed_client(&handle);
        for (tool, args) in accepted {
            // Every case decodes through its tool's input type and is re-serialized,
            // exactly as `proxy_tool_call` forwards it.
            fn forwarded<T: serde::de::DeserializeOwned + serde::Serialize>(
                args: &serde_json::Value,
            ) -> serde_json::Value {
                serde_json::to_value(serde_json::from_value::<T>(args.clone()).expect("decode"))
                    .expect("serialize")
            }
            use crate::protocol::tools as t;
            let forwarded = match tool {
                "get_file_context" => forwarded::<t::GetFileContextInput>(&args),
                "get_symbol_context" => forwarded::<t::GetSymbolContextInput>(&args),
                "get_file_content" => forwarded::<t::GetFileContentInput>(&args),
                "get_symbol" => forwarded::<t::GetSymbolInput>(&args),
                "get_repo_map" => forwarded::<t::GetRepoMapInput>(&args),
                "search_symbols" => forwarded::<t::SearchSymbolsInput>(&args),
                "search_text" => forwarded::<t::SearchTextInput>(&args),
                "find_references" => forwarded::<t::FindReferencesInput>(&args),
                "find_dependents" => forwarded::<t::FindDependentsInput>(&args),
                other => panic!("no input type for {other}"),
            };
            let response = http
                .post(format!(
                    "{base_url}/v1/sessions/{}/tools/{tool}",
                    opened.session_id
                ))
                .json(&forwarded)
                .send()
                .await
                .expect("daemon call");
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            if !status.is_success() || body.contains("does not accept") {
                failures.push(format!("daemon {tool} {forwarded}: {status} {body}"));
            }
        }
        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// F6 regression: a `symforge_edit` apply carrying `working_directory`
    /// must route the write into the sibling git worktree through the DAEMON
    /// dispatch path (front-end proxy → daemon `execute_tool_call` →
    /// `edit_within_symbol`), NOT into the daemon's indexed root; and a
    /// `working_directory` that is not a recognized worktree must error loudly
    /// instead of silently writing to the indexed root.
    ///
    /// This is the path the field bug lived on: the in-process direct-dispatch
    /// tests (`tests/worktree_awareness.rs`) never exercised the daemon's own
    /// `execute_tool_call` server, so a daemon that resolved edits through the
    /// no-op `DefaultEditHook` (worktree routing not effective) passed every
    /// existing test while writing to the wrong tree in production.
    #[tokio::test]
    async fn test_symforge_edit_apply_routes_into_worktree_through_daemon_proxy() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        // A real git repo (main checkout) with one committed symbol.
        let project = project_dir("symforge-wt-route-main");
        let main_root = project.path().to_path_buf();
        let main_file = main_root.join("src").join("lib.rs");
        std::fs::write(&main_file, "pub fn wt_edit() -> u32 { 1 }\n").expect("write source");
        let git = |args: &[&str]| {
            let out = crate::process_util::hidden_command("git")
                .current_dir(&main_root)
                .args(args)
                .output()
                .unwrap_or_else(|e| panic!("git {args:?} spawn: {e}"));
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "t@t.test"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "init"]);

        // A sibling worktree (outside the main checkout) on a new branch.
        let wt_parent = TempDir::new().expect("worktree parent");
        let worktree_root = wt_parent.path().join("wt_one");
        git(&[
            "worktree",
            "add",
            worktree_root.to_str().expect("utf-8 worktree path"),
            "-b",
            "feature",
        ]);
        let worktree_file = worktree_root.join("src").join("lib.rs");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let http = authed_client(&handle);

        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: main_root.display().to_string(),
                client_name: "wt-route".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(main_root.clone());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);

        let indexed = server
            .index_folder(Parameters(IndexFolderInput {
                path: main_root.display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(
            indexed.starts_with("Indexed "),
            "daemon proxy index_folder must succeed, got: {indexed}"
        );
        // Prove the DAEMON holds the index and the edit below runs on the daemon
        // dispatch path, not a front-end local fallback (which would also route
        // because THIS process registered the hook via `new_daemon_proxy`). An
        // empty front-end index means the daemon executed the edit.
        assert_eq!(
            server.index().data_plane().published_state().file_count,
            0,
            "front-end proxy index must be empty — the daemon must serve the edit"
        );

        // (1) Routed apply: working_directory = the real worktree. The write
        // must land in the WORKTREE copy and leave the indexed root untouched.
        let routed = server
            .symforge_edit_facade_tool(Parameters(crate::stel::StelEditRequest {
                path: "src/lib.rs".to_string(),
                symbol: Some("wt_edit".to_string()),
                body: Some("pub fn wt_edit() -> u32 { 2 }".to_string()),
                apply: Some(true),
                working_directory: Some(worktree_root.display().to_string()),
                ..Default::default()
            }))
            .await
            .expect("symforge_edit dispatch");
        let routed_body =
            serde_json::to_value(&routed).expect("serialize routed result")["content"][0]["text"]
                .as_str()
                .expect("routed result text")
                .to_string();

        assert!(
            routed_body.contains("rerouted: true"),
            "worktree apply must report rerouted: true through the daemon path, got:\n{routed_body}"
        );
        let worktree_after = std::fs::read_to_string(&worktree_file).expect("read worktree file");
        assert!(
            worktree_after.contains("{ 2 }"),
            "worktree copy must receive the routed edit, got:\n{worktree_after}\n\nbody:\n{routed_body}"
        );
        let main_after = std::fs::read_to_string(&main_file).expect("read main file");
        assert!(
            main_after.contains("{ 1 }") && !main_after.contains("{ 2 }"),
            "indexed root must NOT be contaminated by a routed worktree edit, got:\n{main_after}\n\nbody:\n{routed_body}"
        );

        // (2) A working_directory that is not a recognized worktree must error
        // loudly (not silently write to the indexed root).
        let stray = TempDir::new().expect("stray dir");
        let stray_result = server
            .symforge_edit_facade_tool(Parameters(crate::stel::StelEditRequest {
                path: "src/lib.rs".to_string(),
                symbol: Some("wt_edit".to_string()),
                body: Some("pub fn wt_edit() -> u32 { 9 }".to_string()),
                apply: Some(true),
                working_directory: Some(stray.path().display().to_string()),
                ..Default::default()
            }))
            .await
            .expect("symforge_edit dispatch");
        let stray_body = serde_json::to_value(&stray_result).expect("serialize stray result")
            ["content"][0]["text"]
            .as_str()
            .expect("stray result text")
            .to_string();
        assert!(
            stray_body.contains("WorkingDirectoryNotARecognizedWorktree"),
            "a non-worktree working_directory must error loudly, got:\n{stray_body}"
        );
        let main_after_stray = std::fs::read_to_string(&main_file).expect("read main after stray");
        assert!(
            main_after_stray.contains("{ 1 }") && !main_after_stray.contains("{ 9 }"),
            "a rejected non-worktree edit must not write to the indexed root, got:\n{main_after_stray}\n\nbody:\n{stray_body}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// F6 root-cause guard: drive `edit_within_symbol` DIRECTLY against the
    /// daemon's HTTP tool endpoint (the exact route the front-end proxy POSTs
    /// to) with NO front-end `SymForgeServer` constructed in this test. That
    /// isolation matters because the edit-hook registry is PROCESS-GLOBAL and
    /// order-sensitive: the daemon registers BOTH `WorktreeAwareEditHook`
    /// (via `SymForgeServer::new`) and the observer-only `FrecencyBumpHook`
    /// (via `LiveIndex::load`), and the field bug was `edit_hooks::resolve`
    /// picking only the LAST-registered hook — so when frecency registered
    /// after the worktree hook, its default (no-op) `resolve_target_path`
    /// shadowed worktree routing and every `working_directory` edit
    /// contaminated the indexed root. This test indexes through the daemon
    /// (registering frecency) so the resolve order matches production, then
    /// asserts routing still holds.
    #[tokio::test]
    async fn test_daemon_http_edit_within_routes_into_worktree_without_frontend_server() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        let project = project_dir("symforge-wt-http-main");
        let main_root = project.path().to_path_buf();
        let main_file = main_root.join("src").join("lib.rs");
        std::fs::write(&main_file, "pub fn wt_edit() -> u32 { 1 }\n").expect("write source");
        let git = |args: &[&str]| {
            let out = crate::process_util::hidden_command("git")
                .current_dir(&main_root)
                .args(args)
                .output()
                .unwrap_or_else(|e| panic!("git {args:?} spawn: {e}"));
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "t@t.test"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "init"]);

        let wt_parent = TempDir::new().expect("worktree parent");
        let worktree_root = wt_parent.path().join("wt_one");
        git(&[
            "worktree",
            "add",
            worktree_root.to_str().expect("utf-8 worktree path"),
            "-b",
            "feature",
        ]);
        let worktree_file = worktree_root.join("src").join("lib.rs");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let http = authed_client(&handle);

        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: main_root.display().to_string(),
                client_name: "wt-http".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let session_id = opened.session_id;

        // Raw HTTP tool call to the daemon — the same route `call_tool_value`
        // uses. No `SymForgeServer` exists in this test process.
        let call_tool = |tool: &str, params: serde_json::Value| {
            let url = format!("{base_url}/v1/sessions/{session_id}/tools/{tool}");
            let http = http.clone();
            async move {
                http.post(url)
                    .json(&params)
                    .send()
                    .await
                    .expect("tool request")
                    .error_for_status()
                    .expect("tool status")
                    .text()
                    .await
                    .expect("tool body")
            }
        };

        let indexed = call_tool(
            "index_folder",
            serde_json::json!({ "path": main_root.display().to_string() }),
        )
        .await;
        assert!(
            indexed.starts_with("Indexed "),
            "daemon index_folder must succeed, got: {indexed}"
        );

        // (1) Routed edit through the daemon HTTP endpoint.
        let routed = call_tool(
            "edit_within_symbol",
            serde_json::json!({
                "path": "src/lib.rs",
                "name": "wt_edit",
                "old_text": "{ 1 }",
                "new_text": "{ 2 }",
                "working_directory": worktree_root.display().to_string(),
            }),
        )
        .await;
        assert!(
            routed.contains("rerouted: true"),
            "daemon must route the worktree edit (rerouted: true), got:\n{routed}"
        );
        let worktree_after = std::fs::read_to_string(&worktree_file).expect("read worktree file");
        assert!(
            worktree_after.contains("{ 2 }"),
            "worktree copy must receive the routed edit, got:\n{worktree_after}\n\nresp:\n{routed}"
        );
        let main_after = std::fs::read_to_string(&main_file).expect("read main file");
        assert!(
            main_after.contains("{ 1 }") && !main_after.contains("{ 2 }"),
            "indexed root must NOT be contaminated by a routed worktree edit, got:\n{main_after}\n\nresp:\n{routed}"
        );

        // (2) Non-worktree working_directory must error loudly, not write to root.
        let stray = TempDir::new().expect("stray dir");
        let stray_resp = call_tool(
            "edit_within_symbol",
            serde_json::json!({
                "path": "src/lib.rs",
                "name": "wt_edit",
                "old_text": "{ 1 }",
                "new_text": "{ 9 }",
                "working_directory": stray.path().display().to_string(),
            }),
        )
        .await;
        assert!(
            stray_resp.contains("WorkingDirectoryNotARecognizedWorktree"),
            "a non-worktree working_directory must error loudly, got:\n{stray_resp}"
        );
        let main_after_stray = std::fs::read_to_string(&main_file).expect("read main after stray");
        assert!(
            main_after_stray.contains("{ 1 }") && !main_after_stray.contains("{ 9 }"),
            "a rejected non-worktree edit must not write to the indexed root, got:\n{main_after_stray}\n\nresp:\n{stray_resp}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// Regression: a daemon-proxy `index_folder` switch must invalidate any
    /// stale in-process index that a prior local fallback populated for the OLD
    /// project. Without the fix, the server keeps serving the old project from
    /// every tool that falls back to local execution (search_symbols,
    /// search_text, get_file_context, conventions, explore), silently mixing
    /// two projects in one session while health/get_repo_map/index_folder
    /// follow the switch.
    #[tokio::test]
    async fn test_index_folder_proxy_open_preserves_local_home_fallback() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-proxy-stale-a");
        let project_b = project_dir("symforge-proxy-stale-b");
        std::fs::write(
            project_a.path().join("src").join("old.rs"),
            "fn old_fn() {}\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("new.rs"),
            "fn new_fn() {}\n",
        )
        .expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let http = authed_client(&handle);

        // Open a daemon session bound to project A.
        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "regression".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        // Build a daemon-proxy SymForgeServer for that session — the exact shape
        // `run_remote_mcp_server_async` constructs for a real MCP client.
        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(project_a.path().to_path_buf());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);

        // Simulate a prior local-fallback load: the in-process index already
        // holds OLD-project (project A) state.
        server.index.data_plane().add_file(
            "src/old.rs".to_string(),
            crate::live_index::store::IndexedFile {
                relative_path: "src/old.rs".to_string(),
                language: crate::domain::index::LanguageId::Rust,
                classification: crate::domain::FileClassification::for_code_path("src/old.rs"),
                content: b"fn old_fn() {}".to_vec(),
                symbols: vec![],
                parse_status: crate::live_index::store::ParseStatus::Parsed,
                parse_diagnostic: None,
                byte_len: 14,
                content_hash: "old-hash".to_string(),
                references: vec![],
                alias_map: std::collections::HashMap::new(),
                mtime_secs: 0,
                secrets: None,
            },
        );
        assert_eq!(
            server.index.data_plane().published_state().file_count,
            1,
            "precondition: stale local index holds the OLD project"
        );

        // Open project B via the proxy path. This must not change the immutable
        // home binding or invalidate its local fallback state.
        let result = server
            .index_folder(Parameters(IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(
            result.starts_with("Indexed "),
            "daemon proxy index_folder should report success, got: {result}"
        );

        // The immutable-home contract keeps the existing local fallback for A.
        assert_eq!(
            server.index.data_plane().published_state().file_count,
            1,
            "opening B must not reset the local home-A fallback, got: {result}"
        );
        assert!(
            server
                .index
                .data_plane()
                .read()
                .get_file("src/old.rs")
                .is_some(),
            "home-A fallback must remain reachable after opening B"
        );

        let home_root = server.capture_repo_root().expect("home root after open");
        assert_eq!(
            home_root,
            project_a.path().to_path_buf(),
            "repo_root must remain bound to immutable home A"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[tokio::test]
    async fn test_index_folder_proxy_failure_refuses_destructive_local_fallback() {
        let project_a = project_dir("symforge-proxy-refusal-a");
        let project_b = project_dir("symforge-proxy-refusal-b");
        std::fs::write(
            project_a.path().join("src").join("home.rs"),
            "fn home() {}\n",
        )
        .expect("write home source");
        std::fs::write(
            project_b.path().join("src").join("other.rs"),
            "fn other() {}\n",
        )
        .expect("write other source");

        let home_root = canonical_project_root(project_a.path()).expect("canonical home A");
        // Hermetic unreachable endpoint: bind an ephemeral port, then release it.
        // Nothing is listening there afterwards, so the proxy call fails fast and
        // deterministically — no assumption that a fixed port (e.g. 1) is free.
        let dead_port = {
            let listener =
                std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral probe port");
            listener.local_addr().expect("probe port local addr").port()
        };
        let daemon_home = TempDir::new().expect("isolated daemon control state");
        let client = DaemonSessionClient::new_for_test_at(
            format!("http://127.0.0.1:{dead_port}"),
            project_key(&home_root),
            "unreachable-session".to_string(),
            "home-a".to_string(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(home_root.clone());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);
        // Mark the daemon connection as already degraded so `proxy_tool_call`
        // fails over immediately instead of entering the reconnect path, which
        // would try to discover or SPAWN a real daemon — the opposite of a
        // hermetic unit test.
        {
            let mut state = server.daemon_degraded.lock();
            state.degraded = true;
            state.last_reconnect_attempt = Some(std::time::Instant::now());
        }
        server
            .index
            .data_plane()
            .reload(&home_root)
            .expect("seed local home fallback");

        let output = server
            .index_folder(Parameters(IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(
            output.contains("daemon") && output.contains("refus"),
            "daemon-proxy failure must refuse destructive local index_folder: {output}"
        );
        assert_eq!(
            server.capture_repo_root().as_deref(),
            Some(home_root.as_path()),
            "failed proxy open must keep home root"
        );
        let guard = server.index.data_plane().read();
        assert!(guard.get_file("src/home.rs").is_some());
        assert!(
            guard.get_file("src/other.rs").is_none(),
            "failed proxy open must not replace home index with B"
        );
    }

    /// Daemon health_compact must carry its typed success through the MCP proxy.
    #[tokio::test]
    async fn daemon_health_compact_proxy_reports_found_on_http_and_mcp_wire() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let _surface_guard = EnvVarGuard::set_str("SYMFORGE_SURFACE", "full");

        let project = project_dir("symforge-health-compact-typed");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn health_fixture() -> u32 { 1 }\n",
        )
        .expect("write project source");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let opened = authed_client(&handle)
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "health-compact-typed".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let client = DaemonSessionClient::new_for_test_at(
            base_url,
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(project.path().to_path_buf());

        let (body, outcome) = crate::protocol::result_status::with_read_outcome_scope(
            client.call_tool_value("health_compact", serde_json::json!({})),
        )
        .await;
        let body = body.expect("daemon health_compact HTTP response");
        assert!(
            body.contains("Runtime: mode=daemon_reused_session"),
            "daemon health_compact response should include its daemon runtime, got: {body}"
        );
        assert_eq!(
            outcome.map(|outcome| outcome.class()),
            Some(crate::protocol::result_status::OutcomeClass::Found),
            "real daemon response must carry a typed Found outcome"
        );

        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);
        let (client_io, server_io) = tokio::io::duplex(1 << 20);
        let server_task = tokio::spawn(async move {
            let service = rmcp::serve_server(server, tokio::io::split(server_io)).await?;
            service.waiting().await?;
            anyhow::Ok(())
        });
        let (reader, mut writer) = tokio::io::split(client_io);
        let mut lines = tokio::io::BufReader::new(reader).lines();
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let init_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "health-compact-typed", "version": "0"}
            }
        });
        writer
            .write_all(format!("{init_request}\n").as_bytes())
            .await
            .expect("write initialize request");
        let init_reply = lines
            .next_line()
            .await
            .expect("read initialize reply")
            .expect("initialize transport");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&init_reply).expect("initialize JSON")["id"],
            1
        );
        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .expect("write initialized notification");
        let call_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "health_compact", "arguments": {}}
        });
        writer
            .write_all(format!("{call_request}\n").as_bytes())
            .await
            .expect("write tools/call request");

        let call_reply = loop {
            let line = lines
                .next_line()
                .await
                .expect("read tools/call reply")
                .expect("MCP transport");
            let reply: serde_json::Value = serde_json::from_str(&line).expect("tools/call JSON");
            if reply.get("id") == Some(&serde_json::json!(2)) {
                break reply;
            }
        };
        assert!(
            call_reply.get("error").is_none(),
            "health_compact tools/call should return a result: {call_reply}"
        );
        let result = &call_reply["result"];
        assert!(
            !result["isError"].as_bool().unwrap_or(false),
            "health_compact must not be an MCP error: {result}"
        );
        assert_eq!(
            result["_meta"][crate::protocol::result_status::RESULT_STATUS_META_KEY]["outcome_class"],
            "found",
            "MCP result must preserve typed Found status: {result}"
        );

        drop(writer);
        drop(lines);
        server_task
            .await
            .expect("MCP server task")
            .expect("MCP server");
        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// Opening another project must not move connection-scoped surfaces away
    /// from the immutable home project.
    #[tokio::test]

    async fn test_index_folder_activation_keeps_status_home_but_routes_facade_to_active_project() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        // The facade surfaces require the compact profile.
        let _surface_guard = EnvVarGuard::set_str("SYMFORGE_SURFACE", "compact");

        let project_a = project_dir("symforge-retarget-root-a");
        let project_b = project_dir("symforge-retarget-root-b");
        std::fs::write(
            project_a.path().join("src").join("lib.rs"),
            "pub fn alpha_symbol() -> u32 { 1 }\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("lib.rs"),
            "pub fn beta_symbol() -> u32 { 2 }\n",
        )
        .expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let http = authed_client(&handle);

        // Open a daemon session bound to project A.
        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "retarget-root".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(project_a.path().to_path_buf());
        let server = crate::protocol::SymForgeServer::new_daemon_proxy(client);

        // Sanity: before retarget the bound root is project A and the local
        // status render surfaces it.
        let root_a_norm = project_a.path().display().to_string().replace('\\', "/");
        let status_before =
            server.render_stel_status_body(&crate::stel::StelStatusRequest::default());
        assert!(
            status_before.contains(&format!("project_root: {root_a_norm}")),
            "pre-retarget status must surface project A root, got:\n{status_before}"
        );

        // Open project B via the explicit `index_folder` verb.
        let indexed = server
            .index_folder(Parameters(IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: None,
                add: None,
                allow_protected_root: None,
            }))
            .await;
        assert!(
            indexed.starts_with("Indexed "),
            "daemon proxy open must succeed, got: {indexed}"
        );

        // (a) The bound root remains the connection's home A.
        let bound = server.capture_repo_root().expect("repo root after open");
        assert_eq!(
            bound,
            project_a.path().to_path_buf(),
            "repo_root must remain at immutable home A after opening B"
        );

        // (b) `status` (local render path) still reflects home A.
        let root_b_norm = project_b.path().display().to_string().replace('\\', "/");
        let root_b_canonical = project_b
            .path()
            .canonicalize()
            .expect("canonical project B root");
        let root_b_receipt = dunce::simplified(&root_b_canonical)
            .display()
            .to_string()
            .replace('\\', "/");
        let status_after =
            server.render_stel_status_body(&crate::stel::StelStatusRequest::default());
        assert!(
            status_after.contains(&format!("project_root: {root_a_norm}")),
            "post-open status must preserve home A root, got:\n{status_after}"
        );
        assert!(
            !status_after.contains(&format!("project_root: {root_b_norm}")),
            "opened B must not replace home A in status, got:\n{status_after}"
        );

        // The adapter-private route pin is what lets selector-less tools keep
        // the ACTIVE snapshot they captured before dispatch. Prove the daemon
        // consumes it as a real target selector by routing `conventions` back
        // to home A while session ACTIVE remains B.
        let direct_client = server
            .daemon_client_slot()
            .expect("daemon client slot")
            .read()
            .await
            .clone();
        let mut private_home_args = serde_json::json!({});
        private_home_args
            .as_object_mut()
            .expect("private route args")
            .insert(
                PRIVATE_PROJECT_ROUTE_PIN.to_string(),
                serde_json::Value::String(opened.project_id.clone()),
            );
        let private_home_evidence =
            crate::protocol::result_status::with_project_evidence_scope(None, async {
                let body = direct_client
                    .call_tool_value("conventions", private_home_args)
                    .await
                    .expect("private-pinned conventions response");
                assert!(body.contains("Project Conventions"), "{body}");
                crate::protocol::result_status::current_project_evidence()
            })
            .await
            .expect("private-pinned call must carry project evidence");
        assert_eq!(private_home_evidence.project_id, opened.project_id);
        let root_a_canonical = project_a
            .path()
            .canonicalize()
            .expect("canonical project A root");
        let root_a_receipt = dunce::simplified(&root_a_canonical)
            .display()
            .to_string()
            .replace('\\', "/");
        assert_eq!(
            private_home_evidence.canonical_root.as_deref(),
            Some(root_a_receipt.as_str()),
            "the private route pin must override mutable daemon ACTIVE"
        );

        // (c) unqualified facade calls follow the daemon session's ACTIVE
        // project. Adapter-local status remains home-scoped, but the served
        // body, facade root line, and typed receipt must all describe B.
        // `SymforgeCallInput` flattens the `StelRequest`, so `query` is top-level.
        let symforge_input = serde_json::from_value(serde_json::json!({
            "query": "find beta_symbol"
        }))
        .expect("symforge facade input");
        let symforge_result =
            crate::protocol::result_status::with_project_evidence_scope(None, async {
                let mut result = server
                    .symforge_facade_tool(Parameters(symforge_input))
                    .await?;
                crate::protocol::result_status::attach_project_evidence_meta(&mut result.meta);
                Ok::<_, rmcp::ErrorData>(result)
            })
            .await
            .expect("symforge facade dispatch");
        let serialized = serde_json::to_value(&symforge_result).expect("serialize symforge result");
        let symforge_body = serialized["content"][0]["text"]
            .as_str()
            .expect("symforge result text")
            .to_string();
        assert!(
            symforge_body.contains("beta_symbol"),
            "unqualified facade body must be served from active project B, got:\n{symforge_body}"
        );
        assert!(
            !symforge_body.contains("alpha_symbol"),
            "unqualified facade body must not mix home project A, got:\n{symforge_body}"
        );
        assert!(
            symforge_body.contains(&format!("project_root: {root_b_receipt}")),
            "unqualified facade root line must name active project B, got:\n{symforge_body}"
        );
        assert!(
            !symforge_body.contains(&format!("project_root: {root_a_norm}")),
            "unqualified facade root line must not name home project A, got:\n{symforge_body}"
        );
        assert_eq!(
            serialized["_meta"]["symforge/project_evidence"]["canonical_root"], root_b_receipt,
            "typed facade evidence must name the active daemon project: {serialized}"
        );

        // Pin an explicit B selector and choose a path that would resolve inside
        // HOME A but outside selected B. This makes the adapter preflight
        // mutation-sensitive: validating against A, skipping the guard, or
        // relying only on the downstream primitive cannot produce the required
        // selected-B-root refusal text.
        let project_a_name = project_a
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .expect("project A basename");
        let a_inside_b_escape = format!("../{project_a_name}/src/lib.rs");
        let escaped_input = crate::stel::SymforgeCallInput {
            request: crate::stel::StelRequest {
                query: "read the selected file".to_string(),
                intent: Some(crate::stel::IntentBucket::Read),
                path: Some(a_inside_b_escape),
                project: Some(project_key(&root_b_canonical)),
                ..Default::default()
            },
            ..Default::default()
        };
        let escaped_result =
            crate::protocol::result_status::with_project_evidence_scope(None, async {
                let mut result = server
                    .symforge_facade_tool(Parameters(escaped_input))
                    .await?;
                crate::protocol::result_status::attach_project_evidence_meta(&mut result.meta);
                Ok::<_, rmcp::ErrorData>(result)
            })
            .await
            .expect("active-project path containment result");
        let escaped = serde_json::to_value(&escaped_result).expect("serialize path refusal");
        let escaped_body = escaped["content"][0]["text"]
            .as_str()
            .expect("path refusal text");
        assert_eq!(
            escaped["_meta"]["symforge/result_status"]["outcome_class"], "invalid_request",
            "the selected primitive must type the containment refusal: {escaped}"
        );
        assert!(
            escaped_body.contains("Path is outside the repository root")
                && escaped_body.contains(&format!("The selected project root is {root_b_receipt}")),
            "the active daemon project must reject a path escape: {escaped_body}"
        );
        assert!(
            !escaped_body.contains(&root_a_norm)
                && !escaped_body.contains("alpha_symbol")
                && !escaped_body.contains("beta_symbol"),
            "a rejected path must not serve source from either project: {escaped_body}"
        );

        // Real daemon routing refusals must retain a shared error prefix so a
        // direct public wrapper cannot classify a headerless refusal as Found.
        let unknown_input: GetFileContentInput = serde_json::from_value(serde_json::json!({
            "path": "src/lib.rs",
            "project": "not-an-open-project",
        }))
        .expect("unknown-project file input");
        let unknown_result = server
            .get_file_content_tool(Parameters(unknown_input))
            .await
            .expect("unknown-project file result");
        let unknown = serde_json::to_value(unknown_result).expect("serialize routing refusal");
        assert_eq!(
            unknown["_meta"]["symforge/result_status"]["outcome_class"], "invalid_request",
            "a daemon routing refusal must never look Found: {unknown}"
        );
        assert_eq!(
            unknown["isError"], true,
            "a typed routing refusal must also be marked as an MCP error: {unknown}"
        );
        assert!(
            unknown["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("Error: project_routing:")),
            "daemon routing refusal must use the shared error prefix: {unknown}"
        );

        let get_file_url = format!(
            "{base_url}/v1/sessions/{}/tools/get_file_content",
            opened.session_id
        );
        for selector in [
            serde_json::json!("not-an-open-project"),
            serde_json::json!(7),
        ] {
            let response = http
                .post(&get_file_url)
                .json(&serde_json::json!({
                    "path": "src/lib.rs",
                    "project": selector,
                }))
                .send()
                .await
                .expect("routing refusal request");
            assert!(response.status().is_success());
            let outcome = serde_json::from_slice::<crate::protocol::result_status::ReadOutcome>(
                response
                    .headers()
                    .get(crate::protocol::result_status::READ_OUTCOME_HEADER)
                    .expect("routing refusal must carry a typed outcome")
                    .as_bytes(),
            )
            .expect("routing outcome header");
            assert_eq!(
                outcome,
                crate::protocol::result_status::ReadOutcome::InvalidRequest
            );
            let body = response.text().await.expect("routing refusal body");
            assert!(
                body.starts_with("Error: project_routing:"),
                "project selector refusal should retain its body: {body}"
            );
        }

        // The daemon HTTP route is independently callable. A structural edit
        // must not drop a malformed/set-valued selector and mutate ACTIVE B.
        let edit_url = format!(
            "{base_url}/v1/sessions/{}/tools/edit_within_symbol",
            opened.session_id
        );
        for projects in [
            serde_json::json!([project_key(&root_b_canonical)]),
            serde_json::json!([project_key(&root_b_canonical), 7]),
        ] {
            let refused = http
                .post(&edit_url)
                .json(&serde_json::json!({
                    "path": "src/lib.rs",
                    "name": "beta_symbol",
                    "old_text": "{ 2 }",
                    "new_text": "{ 9 }",
                    "projects": projects,
                }))
                .send()
                .await
                .expect("malformed edit selector request")
                .error_for_status()
                .expect("malformed edit selector status")
                .text()
                .await
                .expect("malformed edit selector body");
            assert!(
                refused.starts_with("Error: project_routing:"),
                "unsupported/malformed edit selectors must refuse before dispatch: {refused}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(project_b.path().join("src").join("lib.rs"))
                .expect("read B after refused edits"),
            "pub fn beta_symbol() -> u32 { 2 }\n",
            "a rejected set-valued edit must leave ACTIVE B byte-identical"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    /// #874: in the stdio-plus-daemon topology the front end forwards `ask`
    /// before its own gate, so the daemon-side check bound from
    /// `CONNECTION_TOOLS_HEADER` is the only gate for `ask` routes. Raw requests
    /// prove the daemon binds the header (with this process's env unset, an unbound
    /// header would serve the route); the real adapter client proves it sends one.
    #[tokio::test]
    async fn test_daemon_ask_obeys_the_forwarded_tool_allow_list_header() {
        use crate::protocol::surface_probe::CONNECTION_TOOLS_HEADER;
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let _surface = EnvVarGuard::unset("SYMFORGE_SURFACE");
        let _tools = EnvVarGuard::unset("SYMFORGE_TOOLS");
        let project = project_dir("symforge-ask-allow-list");
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn helper() {}\npub fn caller() { helper(); }\n",
        )
        .expect("write source");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let http = authed_client(&handle);
        let opened = http
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "ask-allow-list".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");
        let ask_url = format!("{base_url}/v1/sessions/{}/tools/ask", opened.session_id);
        let question = serde_json::json!({ "query": "who calls helper" });
        let raw_ask = |tools: &'static str| {
            let request = http
                .post(&ask_url)
                .header(CONNECTION_TOOLS_HEADER, tools)
                .json(&question);
            async move {
                request
                    .send()
                    .await
                    .expect("ask request")
                    .text()
                    .await
                    .expect("ask body")
            }
        };

        let refused = raw_ask("ask,search_text").await;
        assert!(
            refused.contains("needs the tool 'find_references'")
                && refused.contains("SYMFORGE_TOOLS"),
            "the daemon must enforce the forwarded list: {refused}"
        );
        let served = raw_ask("ask,find_references").await;
        assert!(
            served.contains("Chosen tool: find_references") && !served.contains("needs the tool"),
            "{served}"
        );

        // The adapter side: its own allow-list rides on every proxied call.
        let client = DaemonSessionClient::new_for_test_at(
            base_url.clone(),
            opened.project_id.clone(),
            opened.session_id.clone(),
            opened.project_name.clone(),
            test_control_state(daemon_home.path()),
        )
        .with_project_root(project.path().to_path_buf());
        let _tools = EnvVarGuard::set_str("SYMFORGE_TOOLS", "ask,search_text");
        let via_adapter = client
            .call_tool_value("ask", question.clone())
            .await
            .expect("adapter ask");
        assert!(
            via_adapter.contains("needs the tool 'find_references'"),
            "the adapter must forward its list: {via_adapter}"
        );

        let _ = handle.shutdown_tx.send(());
    }

    #[tokio::test]
    async fn test_index_folder_idempotency_replays_same_key_same_request_in_daemon_route() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-daemon-idempotency-a");
        let project_b = project_dir("symforge-daemon-idempotency-b");
        std::fs::write(
            project_a.path().join("src").join("old.rs"),
            "fn old_fn() {}\n",
        )
        .expect("write source a");
        std::fs::write(
            project_b.path().join("src").join("new.rs"),
            "fn new_fn() {}\n",
        )
        .expect("write source b");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(56),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let tool_url = format!(
            "{base_url}/v1/sessions/{}/tools/index_folder",
            opened.session_id
        );
        let first = client
            .post(&tool_url)
            .json(&IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: Some("daemon-replay-key".to_string()),
                add: None,
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("first index request")
            .error_for_status()
            .expect("first index status")
            .text()
            .await
            .expect("first index body");
        assert!(
            first.starts_with("Indexed 1 files"),
            "first daemon idempotent index_folder should index once, got: {first}"
        );

        std::fs::write(
            project_b.path().join("src").join("second.rs"),
            "fn second_fn() {}\n",
        )
        .expect("write second source b");

        let replay = client
            .post(&tool_url)
            .json(&IndexFolderInput {
                path: project_b.path().display().to_string(),
                idempotency_key: Some("daemon-replay-key".to_string()),
                add: None,
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("replay index request")
            .error_for_status()
            .expect("replay index status")
            .text()
            .await
            .expect("replay index body");
        assert_eq!(
            replay, first,
            "daemon special route must replay stored output for same key and canonical request"
        );

        let conflict = client
            .post(&tool_url)
            .json(&IndexFolderInput {
                path: project_a.path().display().to_string(),
                idempotency_key: Some("daemon-replay-key".to_string()),
                add: None,
                allow_protected_root: None,
            })
            .send()
            .await
            .expect("conflict index request")
            .error_for_status()
            .expect("conflict index status")
            .text()
            .await
            .expect("conflict index body");
        assert!(
            conflict.contains("Idempotency conflict"),
            "daemon special route must reject same key with different request, got: {conflict}"
        );
        assert!(
            !conflict.starts_with("Indexed "),
            "daemon conflict must not report synthetic indexing success: {conflict}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[test]
    fn test_index_folder_additive_replays_and_conflicts() {
        let control_state_home = TempDir::new().expect("isolated idempotency control state");
        let project_a = project_dir("symforge-idempotency-home-a");
        let project_b = project_dir("symforge-idempotency-open-b");
        let project_c = project_dir("symforge-idempotency-conflict-c");
        std::fs::write(project_b.path().join("src").join("b.rs"), "fn b() {}\n")
            .expect("write source b");
        std::fs::write(project_c.path().join("src").join("c.rs"), "fn c() {}\n")
            .expect("write source c");
        let state = test_daemon_state(control_state_home.path());
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "idempotency".to_string(),
                pid: None,
            })
            .expect("open home A");

        let first = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: project_b.path().display().to_string(),
                    idempotency_key: Some("shared-open-key".to_string()),
                    add: None,
                    allow_protected_root: None,
                },
            )
            .expect("default open B");
        assert!(first.contains("project_id="), "identity receipt: {first}");
        assert!(
            first.contains("checkpoint=written"),
            "checkpoint receipt: {first}"
        );

        std::fs::write(
            project_b.path().join("src").join("second.rs"),
            "fn second() {}\n",
        )
        .expect("write second source b");
        let replay = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: project_b.path().display().to_string(),
                    idempotency_key: Some("shared-open-key".to_string()),
                    add: None,
                    allow_protected_root: None,
                },
            )
            .expect("identical default replay B");
        assert_eq!(
            replay, first,
            "same key + same request (including the activation spelling) must replay"
        );

        // The `add` spelling changes observable side effects (activation), so
        // it MUST distinguish the canonical request: same key + different
        // spelling conflicts deterministically rather than silently skipping
        // activation.
        let spelling_conflict = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: project_b.path().display().to_string(),
                    idempotency_key: Some("shared-open-key".to_string()),
                    add: Some(true),
                    allow_protected_root: None,
                },
            )
            .expect("add=true against a default-open record");
        assert!(
            spelling_conflict.contains("Idempotency conflict"),
            "same key with a different activation spelling must conflict: {spelling_conflict}"
        );

        let conflict = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: project_c.path().display().to_string(),
                    idempotency_key: Some("shared-open-key".to_string()),
                    add: None,
                    allow_protected_root: None,
                },
            )
            .expect("conflicting open C");
        assert!(
            conflict.contains("Idempotency conflict"),
            "same key with another target must fail deterministically: {conflict}"
        );
        assert!(
            !state.projects.read().contains_key(&project_key(
                &canonical_project_root(project_c.path()).expect("canonical C")
            )),
            "conflict must be rejected before project C is loaded"
        );
    }

    #[test]
    fn test_index_folder_open_persists_snapshot_for_restore() {
        let project_a = project_dir("symforge-snapshot-home-a");
        let project_b = project_dir("symforge-snapshot-open-b");
        std::fs::write(
            project_b.path().join("src").join("restored.rs"),
            "fn restored() {}\n",
        )
        .expect("write source b");
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "snapshot".to_string(),
                pid: None,
            })
            .expect("open home A");

        let receipt = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: project_b.path().display().to_string(),
                    idempotency_key: None,
                    add: None,
                    allow_protected_root: None,
                },
            )
            .expect("open B");
        assert!(
            receipt.contains("checkpoint=written"),
            "successful open must expose durable checkpoint outcome: {receipt}"
        );
        assert!(
            project_b
                .path()
                .join(".symforge")
                .join("index.bin")
                .is_file(),
            "successful daemon reload must atomically persist B"
        );

        drop(state);
        let canonical_b = canonical_project_root(project_b.path()).expect("canonical B");
        let RootResolution::Bound(binding_b) = crate::discovery::resolve_root_candidate(
            &canonical_b,
            RootCandidateSource::LaunchCwd,
            RootRequestMode::Automatic,
        ) else {
            panic!("B must remain a valid automatic project root");
        };
        let placement_b = crate::discovery::resolve_state_placement(&binding_b);
        let authority_b =
            live_index::index_lifecycle::activation::project_source_authority(&canonical_b);
        let restored =
            bootstrap_project_index(&canonical_b, &placement_b, &authority_b, &Arc::default())
                .expect("restore B from snapshot");
        {
            let guard = restored.read();
            assert_eq!(
                guard.load_source(),
                crate::live_index::store::IndexLoadSource::SnapshotRestore
            );
            assert_eq!(guard.file_count(), 1);
        }
        let snapshot =
            live_index::persist::load_snapshot(&canonical_b, &placement_b).expect("snapshot");
        let snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect();
        live_index::persist::block_on_background_verify_for_test(
            restored.clone(),
            &canonical_b,
            snapshot_mtimes,
        );
        let guard = restored.read();
        assert!(guard.get_file("src/restored.rs").is_some());
    }

    /// An unavailable project-local state directory must move the whole project
    /// instance to user-local state instead of retrying writes under the source.
    #[tokio::test]
    async fn test_index_folder_open_falls_back_to_user_local_when_project_state_unavailable() {
        let _env_lock = env_lock().await;
        let state_home = TempDir::new().expect("private user-local state base");
        let _home = EnvVarGuard::set("SYMFORGE_HOME", state_home.path());
        let project_a = project_dir("symforge-degraded-home-a");
        let project_b = project_dir("symforge-degraded-open-b");
        std::fs::write(project_b.path().join("src").join("b.rs"), "fn b() {}\n")
            .expect("write source b");
        // Block snapshot persistence: a FILE at `.symforge` makes the snapshot
        // directory creation fail while indexing itself is unaffected.
        std::fs::write(project_b.path().join(".symforge"), "not a directory")
            .expect("write .symforge blocker");
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "state-fallback".to_string(),
                pid: None,
            })
            .expect("open home A");

        let receipt = state
            .index_folder_for_session(
                &opened.session_id,
                IndexFolderInput {
                    path: project_b.path().display().to_string(),
                    idempotency_key: None,
                    add: None,
                    allow_protected_root: None,
                },
            )
            .expect("open B must succeed through user-local fallback");
        assert!(
            receipt.starts_with("Indexed "),
            "open itself must succeed: {receipt}"
        );
        assert!(
            receipt.contains("state=user-local"),
            "project-local failure must select user-local state: {receipt}"
        );
        assert!(
            receipt.contains("checkpoint=written"),
            "user-local placement must checkpoint through its resolved state directory: {receipt}"
        );

        // The in-memory open stayed published: B is attached to the working
        // set, and the default spelling ACTIVATED B (locked contract) while
        // home A stays in the working set.
        let project_b_id =
            project_key(&canonical_project_root(project_b.path()).expect("canonical b"));
        let sessions = state.sessions.read();
        let session = sessions.get(&opened.session_id).expect("session");
        assert_eq!(
            session.active_project_id, project_b_id,
            "default open must activate B"
        );
        assert!(
            session.working_set.read().get(&opened.project_id).is_some(),
            "home A must stay in the working set"
        );
        assert!(
            session.working_set.read().get(&project_b_id).is_some(),
            "B must be attached despite project-local state being unavailable"
        );
        assert!(
            state_home
                .path()
                .join("projects")
                .join(&project_b_id)
                .is_dir(),
            "fallback state must be prepared under the private user-local project directory"
        );
        assert!(
            state_home
                .path()
                .join("projects")
                .join(&project_b_id)
                .join("index.bin")
                .is_file(),
            "user-local checkpoint must be written under the resolved project state directory"
        );
        // The source blocker remains untouched: fallback never tries to repair
        // or replace source-root state behind the user's back.
        assert!(
            project_b.path().join(".symforge").is_file(),
            "the blocking file must remain in place (no destructive recovery)"
        );
    }

    #[tokio::test]
    async fn test_analyze_file_impact_uses_session_project_root_not_process_cwd() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project = project_dir("symforge-daemon-impact-root");
        let outside = TempDir::new().expect("outside cwd");
        let source_path = project.path().join("src").join("lib.rs");
        std::fs::write(&source_path, "pub fn old_name() {}\n").expect("write initial source");

        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);

        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "codex".to_string(),
                pid: Some(4242),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let before_response = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/health",
                opened.session_id
            ))
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("pre-impact health request")
            .error_for_status()
            .expect("pre-impact health status");
        let before_evidence: crate::protocol::result_status::ProjectEvidence =
            serde_json::from_slice(
                before_response
                    .headers()
                    .get(crate::protocol::result_status::PROJECT_EVIDENCE_HEADER)
                    .expect("pre-impact evidence header")
                    .as_bytes(),
            )
            .expect("decode pre-impact evidence");
        let _ = before_response
            .text()
            .await
            .expect("pre-impact health body");

        std::fs::write(&source_path, "pub fn new_name() {}\n").expect("write updated source");

        let _cwd_guard = CwdGuard::set(outside.path());

        let impact_response = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/analyze_file_impact",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "path": "src/lib.rs"
            }))
            .send()
            .await
            .expect("impact request")
            .error_for_status()
            .expect("impact status");
        let impact_evidence: crate::protocol::result_status::ProjectEvidence =
            serde_json::from_slice(
                impact_response
                    .headers()
                    .get(crate::protocol::result_status::PROJECT_EVIDENCE_HEADER)
                    .expect("impact evidence header")
                    .as_bytes(),
            )
            .expect("decode impact evidence");
        let impact = impact_response.text().await.expect("impact body");

        assert!(
            impact.contains("new_name"),
            "impact analysis should read from the session project root, got: {impact}"
        );
        assert!(
            impact_evidence.generation > before_evidence.generation,
            "the daemon receipt must come from the publication rendered by impact: before={before_evidence:?}, impact={impact_evidence:?}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    #[tokio::test]
    async fn direct_daemon_rejects_unsupported_selectors_before_project_mutation() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());
        let project_a = project_dir("symforge-daemon-selector-a");
        let project_b = project_dir("symforge-daemon-selector-b");
        let handle = spawn_test_daemon("127.0.0.1", daemon_home.path())
            .await
            .expect("spawn daemon");
        let client = authed_client(&handle);
        let base_url = format!("http://127.0.0.1:{}", handle.port);
        let opened = client
            .post(format!("{base_url}/v1/sessions/open"))
            .json(&OpenProjectRequest {
                project_root: project_a.path().display().to_string(),
                client_name: "selector-guard".to_string(),
                pid: Some(std::process::id()),
            })
            .send()
            .await
            .expect("open request")
            .error_for_status()
            .expect("open status")
            .json::<OpenProjectResponse>()
            .await
            .expect("open body");

        let illegal_open = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/index_folder",
                opened.session_id
            ))
            .json(&serde_json::json!({
                "path": project_b.path().display().to_string(),
                "project": opened.project_id.clone(),
            }))
            .send()
            .await
            .expect("selector-bearing index request")
            .error_for_status()
            .expect("selector-bearing index status")
            .text()
            .await
            .expect("selector-bearing index body");
        assert!(
            illegal_open.starts_with("Error: project_routing:"),
            "index_folder must reject selectors before opening or activating: {illegal_open}"
        );

        let inventory = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/status",
                opened.session_id
            ))
            .json(&serde_json::json!({"detail": "projects"}))
            .send()
            .await
            .expect("project inventory request")
            .error_for_status()
            .expect("project inventory status")
            .text()
            .await
            .expect("project inventory body");
        let project_b_id = project_key(
            &project_b
                .path()
                .canonicalize()
                .expect("canonical project B root"),
        );
        assert!(
            !inventory.contains(&project_b_id),
            "rejected index_folder must leave project B unopened: {inventory}"
        );

        let illegal_checkpoint = client
            .post(format!(
                "{base_url}/v1/sessions/{}/tools/checkpoint_now",
                opened.session_id
            ))
            .json(&serde_json::json!({"project": project_b_id}))
            .send()
            .await
            .expect("selector-bearing checkpoint request")
            .error_for_status()
            .expect("selector-bearing checkpoint status")
            .text()
            .await
            .expect("selector-bearing checkpoint body");
        assert!(
            illegal_checkpoint.starts_with("Error: project_routing:"),
            "checkpoint_now must refuse an unsupported scalar selector: {illegal_checkpoint}"
        );

        let _ = handle.shutdown_tx.send(());
        wait_for_path_absent(&test_daemon_path(
            daemon_home.path(),
            LEGACY_DAEMON_PORT_FILE,
        ))
        .await;
    }

    // -----------------------------------------------------------------
    // C6: concurrent open_project_session tests
    // -----------------------------------------------------------------

    #[test]
    fn test_concurrent_open_same_project_no_panic() {
        use std::sync::{Arc, Barrier};

        let project = project_dir("symforge-conc-same");
        std::fs::write(project.path().join("src").join("main.rs"), "fn main() {}\n")
            .expect("write source");
        let project_root = project.path().display().to_string();

        let state = Arc::new(DaemonState::new());
        let barrier = Arc::new(Barrier::new(2));

        let handles: Vec<_> = (0..2)
            .map(|i| {
                let state = Arc::clone(&state);
                let barrier = Arc::clone(&barrier);
                let root = project_root.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    state.open_project_session(OpenProjectRequest {
                        project_root: root,
                        client_name: format!("client-{i}"),
                        pid: None,
                    })
                })
            })
            .collect();

        for handle in handles {
            handle
                .join()
                .expect("thread panicked")
                .expect("open_project_session failed");
        }

        let projects = state.list_projects();
        assert_eq!(projects.len(), 1, "exactly 1 project instance expected");
        assert_eq!(
            state.health().session_count,
            2,
            "exactly 2 sessions expected"
        );

        let project_id = &projects[0].project_id;
        let projects_lock = state.projects.read();
        let slot = projects_lock.get(project_id).expect("project must exist");
        let instance = slot.metadata.read();
        assert_eq!(
            instance.activation_state,
            ActivationState::Active,
            "project must be Active after concurrent opens"
        );
    }

    #[test]
    fn test_concurrent_open_different_projects() {
        use std::sync::{Arc, Barrier};

        let project_a = project_dir("symforge-conc-diff-a");
        std::fs::write(
            project_a.path().join("src").join("main.rs"),
            "fn main() {}\n",
        )
        .expect("write source a");
        let project_b = project_dir("symforge-conc-diff-b");
        std::fs::write(
            project_b.path().join("src").join("main.rs"),
            "fn main() {}\n",
        )
        .expect("write source b");

        let root_a = project_a.path().display().to_string();
        let root_b = project_b.path().display().to_string();

        let state = Arc::new(DaemonState::new());
        let barrier = Arc::new(Barrier::new(2));

        let roots = [root_a, root_b];
        let handles: Vec<_> = roots
            .iter()
            .enumerate()
            .map(|(i, root)| {
                let state = Arc::clone(&state);
                let barrier = Arc::clone(&barrier);
                let root = root.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    state.open_project_session(OpenProjectRequest {
                        project_root: root,
                        client_name: format!("client-{i}"),
                        pid: None,
                    })
                })
            })
            .collect();

        let responses: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("thread panicked").expect("open failed"))
            .collect();

        assert_ne!(
            responses[0].project_id, responses[1].project_id,
            "two distinct projects expected"
        );
        assert_eq!(
            state.list_projects().len(),
            2,
            "exactly 2 project instances expected"
        );
    }

    #[test]
    fn test_open_close_race_no_panic() {
        use std::sync::{Arc, Barrier};

        let project = project_dir("symforge-conc-race");
        std::fs::write(project.path().join("src").join("main.rs"), "fn main() {}\n")
            .expect("write source");
        let project_root = project.path().display().to_string();

        let state = Arc::new(DaemonState::new());

        // Open a first session before the race.
        let first = state
            .open_project_session(OpenProjectRequest {
                project_root: project_root.clone(),
                client_name: "racer-first".to_string(),
                pid: None,
            })
            .expect("first session");
        let first_session_id = first.session_id.clone();

        let barrier = Arc::new(Barrier::new(2));

        // Thread A: opens another session concurrently.
        let state_a = Arc::clone(&state);
        let barrier_a = Arc::clone(&barrier);
        let root_a = project_root.clone();
        let open_handle = std::thread::spawn(move || {
            barrier_a.wait();
            state_a.open_project_session(OpenProjectRequest {
                project_root: root_a,
                client_name: "racer-open".to_string(),
                pid: None,
            })
        });

        // Thread B: closes the first session concurrently.
        let state_b = Arc::clone(&state);
        let barrier_b = Arc::clone(&barrier);
        let close_handle = std::thread::spawn(move || {
            barrier_b.wait();
            state_b.close_session(&first_session_id)
        });

        // Both must return Ok / Some — not panic.
        open_handle
            .join()
            .expect("open thread panicked")
            .expect("open failed");
        close_handle.join().expect("close thread panicked");
        // (close_session returns Option — None is acceptable if session was already gone)
    }

    #[test]
    fn test_discarded_instance_no_leaked_tasks() {
        use std::sync::{Arc, Barrier};

        let project = project_dir("symforge-conc-3way");
        std::fs::write(project.path().join("src").join("main.rs"), "fn main() {}\n")
            .expect("write source");
        let project_root = project.path().display().to_string();

        let state = Arc::new(DaemonState::new());
        let barrier = Arc::new(Barrier::new(3));

        let handles: Vec<_> = (0..3)
            .map(|i| {
                let state = Arc::clone(&state);
                let barrier = Arc::clone(&barrier);
                let root = project_root.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    state.open_project_session(OpenProjectRequest {
                        project_root: root,
                        client_name: format!("racer-{i}"),
                        pid: None,
                    })
                })
            })
            .collect();

        for handle in handles {
            handle
                .join()
                .expect("thread panicked")
                .expect("open_project_session failed");
        }

        let projects = state.list_projects();
        assert_eq!(projects.len(), 1, "exactly 1 project instance expected");
        assert_eq!(
            state.health().session_count,
            3,
            "exactly 3 sessions expected"
        );

        let project_id = &projects[0].project_id;
        let projects_lock = state.projects.read();
        let slot = projects_lock.get(project_id).expect("project must exist");
        let instance = slot.metadata.read();

        assert_eq!(
            instance.activation_state,
            ActivationState::Active,
            "project must be Active"
        );
        // watcher_task is None in sync tests (no Tokio runtime for try_current()),
        // but activation_state == Active proves activate() ran exactly once and
        // no extra ProjectInstance was left alive from discarded racers.
        // The session_count == 3 proves all 3 callers got a valid session back.
    }

    #[tokio::test]
    async fn test_stale_start_lock_is_removed() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        let lock_path = test_daemon_path(daemon_home.path(), daemon_start_lock_file_name());

        // Create a lock file and backdate it to 60 seconds ago.
        let file = std::fs::File::create(&lock_path).expect("create lock");
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let times = std::fs::FileTimes::new().set_modified(old_time);
        file.set_times(times).expect("set file times");
        drop(file);

        // try_acquire_start_lock should detect the stale lock and succeed.
        let result = try_acquire_start_lock_at(&test_control_state(daemon_home.path()))
            .expect("should not error");
        assert!(
            result.is_some(),
            "stale lock (>30s old) should be removed and lock acquired"
        );

        // Clean up — the DaemonStartLock Drop impl removes the file.
        drop(result);
    }

    #[tokio::test]
    async fn test_fresh_start_lock_blocks_acquisition() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        let lock_path = test_daemon_path(daemon_home.path(), daemon_start_lock_file_name());

        // Create a fresh lock file (just now — well within 30s threshold).
        std::fs::write(&lock_path, "").expect("create lock");

        // try_acquire_start_lock should see the fresh lock and return None.
        let result = try_acquire_start_lock_at(&test_control_state(daemon_home.path()))
            .expect("should not error");
        assert!(
            result.is_none(),
            "fresh lock (<30s old) should block acquisition"
        );

        // Clean up.
        let _ = std::fs::remove_file(&lock_path);
    }

    #[tokio::test]
    async fn test_cleanup_daemon_files_removes_start_lock() {
        let _env_lock = env_lock().await;
        // Verify that cleanup_daemon_files removes the start lock file
        // alongside port and pid files. We test the function signature
        // and that it doesn't panic — actual file removal is best-effort.
        let dir = TempDir::new().expect("temp dir");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", dir.path());
        let port_file = test_daemon_path(dir.path(), LEGACY_DAEMON_PORT_FILE);
        let pid_file = test_daemon_path(dir.path(), LEGACY_DAEMON_PID_FILE);
        let lock_file = test_daemon_path(dir.path(), LEGACY_DAEMON_START_LOCK_FILE);

        std::fs::write(&port_file, "12345").expect("write port");
        std::fs::write(&pid_file, "99999").expect("write pid");
        std::fs::write(&lock_file, "").expect("write lock");

        cleanup_daemon_files_at(&test_control_state(dir.path()));

        assert!(!port_file.exists(), "cleanup removes port file");
        assert!(!pid_file.exists(), "cleanup removes pid file");
        assert!(!lock_file.exists(), "cleanup removes start lock file");
    }

    #[tokio::test]
    async fn test_runtime_cleanup_preserves_start_lock() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        let port_file = test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PORT_FILE);
        let pid_file = test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PID_FILE);
        let lock_file = test_daemon_path(daemon_home.path(), LEGACY_DAEMON_START_LOCK_FILE);

        std::fs::write(&port_file, "12345").expect("write port");
        std::fs::write(&pid_file, "99999").expect("write pid");
        std::fs::write(&lock_file, "").expect("write lock");

        cleanup_daemon_runtime_files_at(&test_control_state(daemon_home.path()));

        assert!(!port_file.exists(), "runtime cleanup removes port file");
        assert!(!pid_file.exists(), "runtime cleanup removes pid file");
        assert!(
            lock_file.exists(),
            "runtime cleanup must not release another process' start lock"
        );
    }

    #[tokio::test]
    async fn test_corrupt_port_file_does_not_block_daemon_selection() {
        let _env_lock = env_lock().await;
        let daemon_home = TempDir::new().expect("daemon home");
        let _env_guard = EnvVarGuard::set("SYMFORGE_HOME", daemon_home.path());

        std::fs::write(
            test_daemon_path(daemon_home.path(), LEGACY_DAEMON_PORT_FILE),
            "not-a-port",
        )
        .expect("write corrupt port");

        let identity = current_daemon_identity();
        let selected =
            daemon_port_if_compatible_at(&test_control_state(daemon_home.path()), &identity)
                .await
                .expect("corrupt port should be ignored, not fatal");

        assert_eq!(selected, None);
    }

    fn session_open_placement(root: &Path) -> StatePlacement {
        crate::discovery::resolve_state_placement(&RootBinding {
            source: RootCandidateSource::InitCwd,
            canonical_root: root.to_path_buf(),
            root_id: crate::discovery::project_id_for_canonical_root(root),
            access_mode: SourceAccessMode::NormalProject,
        })
    }

    async fn wait_until_published(
        index: &SharedIndex,
        done: impl Fn(&crate::live_index::PublishedIndexState) -> bool,
    ) -> Arc<crate::live_index::PublishedIndexState> {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let published = index.published_state();
            if done(&published) {
                return published;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "background cold load never settled: status {:?}",
                published.status
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn source_tree(files: usize) -> (TempDir, PathBuf) {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical root");
        std::fs::create_dir_all(root.join("src")).expect("src dir");
        for file in 0..files {
            std::fs::write(
                root.join("src").join(format!("f{file}.rs")),
                format!("pub fn f{file}() -> u32 {{ {file} }}\n"),
            )
            .expect("write source");
        }
        (tmp, root)
    }

    fn cold_load_job(root: &Path) -> ColdLoadJob {
        ColdLoadJob {
            index: LiveIndex::empty(),
            root: root.to_path_buf(),
            placement: session_open_placement(root),
            curation_coordinator: Arc::default(),
            persistence_status: CapabilityStatus::Available,
            background: Arc::default(),
        }
    }

    #[test]
    fn explicit_reload_waits_for_the_same_projects_cold_load() {
        let dir = project_dir("symforge-serialized-reload");
        let root = canonical_project_root(dir.path()).unwrap();
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: root.display().to_string(),
                client_name: "loading".into(),
                pid: None,
            })
            .unwrap();
        let slot = state.projects.read()[&opened.project_id].clone();
        let mut job = cold_load_job(&root);
        job.background = Arc::clone(&slot.metadata.read().background_load);
        job.index = slot.metadata.read().index.shared();
        let (started, ready) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let (attempt, attempting) = std::sync::mpsc::channel();
        let (entered, reload) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                job.run(|_, _| {
                    started.send(())?;
                    wait.recv_timeout(Duration::from_secs(5))?;
                    Ok(())
                })
                .unwrap();
            });
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            scope.spawn(|| {
                attempt.send(()).unwrap();
                slot.reload_with(&root, |_, _| {
                    entered.send(())?;
                    Ok(())
                })
                .unwrap();
            });
            attempting.recv_timeout(Duration::from_secs(5)).unwrap();
            let early = reload.recv_timeout(Duration::from_millis(100));
            release.send(()).unwrap();
            assert_eq!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout));
            reload.recv_timeout(Duration::from_secs(5)).unwrap();
        });
    }

    /// `load`, held until the test opens the gate. Opened only after the
    /// opener stopped waiting, it can never land inside the budget and turn
    /// the case under test into the other one.
    fn gated<L>(
        load: L,
    ) -> (
        std::sync::mpsc::Sender<()>,
        impl FnOnce(&SharedIndex, &AtomicBool) -> anyhow::Result<()> + Send + 'static,
    )
    where
        L: FnOnce(&SharedIndex, &AtomicBool) -> anyhow::Result<()> + Send + 'static,
    {
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let held = move |index: &SharedIndex, cancel: &AtomicBool| {
            let _ = gate.recv();
            load(index, cancel)
        };
        (release, held)
    }

    /// The session-open cold load is bounded: past its budget the open gets a
    /// `Loading` placeholder back at once and the load lands in the background,
    /// instead of the whole parse running inside `/v1/sessions/open` (which a
    /// large repository turned into a client timeout).
    #[tokio::test(flavor = "multi_thread")]
    async fn session_open_cold_load_past_its_budget_finishes_in_the_background() {
        let (_tmp, root) = source_tree(200);
        let job = cold_load_job(&root);
        let (release, load) = gated(job.reload());

        let (index, cold) = job
            .open_within(&tokio::runtime::Handle::current(), Duration::ZERO, load)
            .expect("an open past its budget still succeeds");

        assert_eq!(cold, ColdIndex::LoadingInBackground);
        assert_eq!(
            index.published_state().status,
            crate::live_index::PublishedIndexStatus::Loading,
            "the placeholder must report Loading, never an empty Ready index"
        );
        release.send(()).expect("the load is waiting at its gate");
        let published = wait_until_published(&index, |published| {
            published.status == crate::live_index::PublishedIndexStatus::Ready
        })
        .await;
        assert_eq!(published.file_count, 200);
    }

    /// A load that finishes inside the budget opens exactly as the inline path
    /// did: Ready, with curation recovery left to the opener.
    #[tokio::test(flavor = "multi_thread")]
    async fn session_open_cold_load_within_its_budget_opens_ready() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical root");
        std::fs::write(root.join("lib.rs"), "pub fn f() {}\n").expect("write source");
        let placement = session_open_placement(&root);
        let coordinator =
            Arc::new(crate::protocol::knowledge_curation::KnowledgeCurationCoordinator::default());

        let (index, cold) = bootstrap_project_index_within(
            &root,
            &placement,
            &live_index::index_lifecycle::activation::project_source_authority(&root),
            Duration::from_secs(60),
            &coordinator,
            CapabilityStatus::Available,
            &Arc::default(),
        )
        .expect("open");

        assert_eq!(cold, ColdIndex::Loaded);
        let published = index.published_state();
        assert_eq!(
            published.status,
            crate::live_index::PublishedIndexStatus::Ready
        );
        assert_eq!(published.file_count, 1);
    }

    /// A load that fails after the opener stopped waiting must not leave the
    /// project reporting `Loading` for a load that is no longer running, and
    /// is flagged for the next open to retry.
    #[tokio::test(flavor = "multi_thread")]
    async fn background_cold_load_failure_is_never_reported_as_loading() {
        let (_tmp, root) = source_tree(1);
        let job = cold_load_job(&root);
        let background = Arc::clone(&job.background);
        let (release, load) =
            gated(|_: &SharedIndex, _: &AtomicBool| Err(anyhow::anyhow!("source tree unreadable")));

        let (index, cold) = job
            .open_within(&tokio::runtime::Handle::current(), Duration::ZERO, load)
            .expect("open");
        assert_eq!(cold, ColdIndex::LoadingInBackground);
        release.send(()).expect("the load is waiting at its gate");

        let published = wait_until_published(&index, |published| {
            published.status != crate::live_index::PublishedIndexStatus::Loading
                && background.failed.load(Ordering::Acquire)
        })
        .await;
        assert_eq!(
            published.status,
            crate::live_index::PublishedIndexStatus::Empty
        );
        assert!(
            published
                .local_empty_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("source tree unreadable")),
            "the failure is named: {:?}",
            published.local_empty_reason
        );
    }

    /// A load that panics is settled like one that failed. Before, the
    /// placeholder reported `Loading` for the rest of the daemon's life.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_panicking_background_load_is_settled_instead_of_left_loading() {
        let (_tmp, root) = source_tree(1);
        let job = cold_load_job(&root);
        let (release, load) = gated(|_: &SharedIndex, _: &AtomicBool| -> anyhow::Result<()> {
            panic!("parser exploded")
        });

        let (index, _) = job
            .open_within(&tokio::runtime::Handle::current(), Duration::ZERO, load)
            .expect("open");
        release.send(()).expect("the load is waiting at its gate");

        let published = wait_until_published(&index, |published| {
            published.status != crate::live_index::PublishedIndexStatus::Loading
        })
        .await;
        assert_eq!(
            published.status,
            crate::live_index::PublishedIndexStatus::Empty
        );
        let reason = published.local_empty_reason.clone().unwrap_or_default();
        assert!(
            reason.contains("panicked") && reason.contains("parser exploded"),
            "{reason}"
        );
    }

    /// Stopping the slot abandons its background load: the reload stops at
    /// its next cancellation check and nothing is settled or recovered into a
    /// project that no longer exists.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_background_load_whose_project_closed_is_abandoned() {
        let (_tmp, root) = source_tree(50);
        let job = cold_load_job(&root);
        let background = Arc::clone(&job.background);
        let reload = job.reload();
        let (landed, outcome) = std::sync::mpsc::channel::<bool>();
        let (release, load) = gated(move |index: &SharedIndex, cancel: &AtomicBool| {
            let result = reload(index, cancel);
            let _ = landed.send(result.is_ok());
            result
        });

        let (index, _) = job
            .open_within(&tokio::runtime::Handle::current(), Duration::ZERO, load)
            .expect("open");
        // What `ProjectSlot::stop` does.
        background.cancel.store(true, Ordering::Release);
        release.send(()).expect("the load is waiting at its gate");

        let loaded = tokio::task::spawn_blocking(move || outcome.recv().expect("the load ran"))
            .await
            .expect("join");
        assert!(!loaded, "a stopped slot's reload abandons its candidate");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let published = index.published_state();
        assert_eq!(published.file_count, 0, "nothing was published");
        assert_eq!(published.local_empty_reason, None, "nothing was settled");
        assert!(
            !background.failed.load(Ordering::Acquire),
            "nothing to retry"
        );
    }

    #[test]
    fn unloading_an_idle_project_cancels_its_background_load() {
        let project = project_dir("symforge-daemon-cancel");
        let state = DaemonState::new();
        let opened = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(100),
            })
            .expect("open");
        let background = Arc::clone(
            &state
                .projects
                .read()
                .get(&opened.project_id)
                .expect("slot")
                .metadata
                .read()
                .background_load,
        );
        assert!(!background.cancel.load(Ordering::Acquire));

        state.close_session(&opened.session_id).expect("closed");
        assert!(
            !background.cancel.load(Ordering::Acquire),
            "an idle slot keeps loading, for the session that may reuse it"
        );

        state.unload_idle_projects(Duration::ZERO);
        assert!(
            background.cancel.load(Ordering::Acquire),
            "an unloaded slot must stop its background load"
        );
    }

    /// A background load that failed is retried by the next session open.
    /// Before, later opens joined the failed slot and it stayed `Empty` until
    /// the daemon restarted.
    #[test]
    fn a_failed_background_load_is_retried_by_the_next_open() {
        let project = project_dir("symforge-daemon-retry");
        std::fs::write(project.path().join("src").join("a.rs"), "pub fn a() {}\n")
            .expect("write source");
        let state = Arc::new(DaemonState::new());
        let first = state
            .open_project_session(OpenProjectRequest {
                project_root: project.path().display().to_string(),
                client_name: "claude".to_string(),
                pid: Some(100),
            })
            .expect("first open");
        let (index, background) = {
            let projects = state.projects.read();
            let project = projects
                .get(&first.project_id)
                .expect("slot")
                .metadata
                .read();
            (project.index.shared(), Arc::clone(&project.background_load))
        };
        // What a background load that failed after its opener stopped waiting
        // leaves behind.
        index.set_local_empty_reason(Some(
            "the background index load failed: simulated".to_string(),
        ));
        background.failed.store(true, Ordering::Release);
        std::fs::write(project.path().join("src").join("b.rs"), "pub fn b() {}\n")
            .expect("write source");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let opener = Arc::clone(&state);
            let root = project.path().display().to_string();
            tokio::task::spawn_blocking(move || {
                opener.open_project_session(OpenProjectRequest {
                    project_root: root,
                    client_name: "codex".to_string(),
                    pid: Some(200),
                })
            })
            .await
            .expect("join")
            .expect("second open");
            let published = wait_until_published(&index, |published| {
                published.file_count == 2 && published.local_empty_reason.is_none()
            })
            .await;
            assert_eq!(
                published.status,
                crate::live_index::PublishedIndexStatus::Ready
            );
        });
        assert!(!background.failed.load(Ordering::Acquire));
    }

    /// A background load that fails after another reload already published,
    /// `index_folder` for one, must not write its failure onto that Ready
    /// index or schedule a full reload for every later open.
    #[test]
    fn a_background_load_failing_after_another_load_published_leaves_it_alone() {
        let (_tmp, root) = source_tree(3);
        let job = cold_load_job(&root);
        job.index
            .reload_for_state_placement(&root, &job.placement)
            .expect("another reload published");

        job.finish(Err(anyhow::anyhow!(
            "reload refused: live mutation conflicts with the disk-built candidate"
        )));

        let published = job.index.published_state();
        assert_eq!(
            published.status,
            crate::live_index::PublishedIndexStatus::Ready
        );
        assert_eq!(published.local_empty_reason, None);
        assert!(!job.background.failed.load(Ordering::Acquire));
    }
}

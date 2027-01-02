//! Read-only host backend trait and structured JSON projections for Code Mode.
//!
//! Supports three concrete backends with identical JSON output contracts:
//! 1. [`LocalCodeBackend`]: evaluates against an in-process [`PublishedGeneration`]
//!    (for `SYMFORGE_NO_DAEMON=1`, daemon-side `/v1/sessions/{id}/code-query`, or
//!    local MCP `SYMFORGE_SURFACE=code`).
//! 2. [`DaemonCodeBackend`]: proxies each `CodeReadOp` over an already-running
//!    authenticated local SymForge daemon without spawning a background daemon.
//! 3. Closures / mock backends for isolated sandbox containment tests.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::live_index::disambiguation::find_candidates_cascade;
use crate::live_index::query::{SymbolSelectorMatch, resolve_symbol_selector};
use crate::live_index::store::{IndexState, LiveIndex, PublishedGeneration, PublishedSourceSet};
use crate::live_index::{
    ContextBundleView, InspectMatchView, SearchFilesResolveView, SearchFilesView, SharedIndex,
};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::catalog::CodeReadOp;
use crate::index_lifecycle::activation::{ProjectSourceAuthority, project_source_authority};
use crate::index_lifecycle::guidance::freshen::{Claim, observed_publication};
use crate::index_lifecycle::guidance::withheld::WithheldMeta;
use crate::protocol::result_status::{AnswerFreshness, AnswerFreshnessState, ProjectEvidence};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReceiptReason {
    NoSourceEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum SourceReceipt {
    Project { project: Box<ProjectEvidence> },
    Unavailable { reason: UnavailableReceiptReason },
}

impl Default for SourceReceipt {
    fn default() -> Self {
        Self::Unavailable {
            reason: UnavailableReceiptReason::NoSourceEvidence,
        }
    }
}

impl SourceReceipt {
    fn for_publication(
        repo_root: Option<&Path>,
        project_name: &str,
        generation: &PublishedGeneration,
    ) -> Self {
        let Some(root) = repo_root else {
            return Self::default();
        };
        Self::Project {
            project: Box::new(crate::daemon::snapshot_project_evidence(
                root,
                project_name,
                generation,
            )),
        }
    }

    pub(crate) fn project(&self) -> Option<&ProjectEvidence> {
        match self {
            Self::Project { project } => Some(project),
            Self::Unavailable { .. } => None,
        }
    }
}

/// Error returned by a [`CodeReadBackend`] when a query is refused or invalid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeBackendError {
    pub kind: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld: Vec<WithheldMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<SourceReceipt>,
}

impl CodeBackendError {
    #[must_use]
    pub fn invalid_args(message: impl Into<String>) -> Self {
        let message: String = message.into();
        Self {
            kind: "invalid_request".to_owned(),
            message: match message.strip_prefix("invalid_request: ") {
                Some(rest) => rest.to_owned(),
                None => message,
            },
            withheld: Vec::new(),
            notes: Vec::new(),
            receipt: None,
        }
    }

    #[must_use]
    pub fn refusal(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            withheld: Vec::new(),
            notes: Vec::new(),
            receipt: None,
        }
    }
}

impl std::fmt::Display for CodeBackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for CodeBackendError {}

/// Wire payload posted to `POST /v1/sessions/{session_id}/code-query`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonCodeQueryRequest {
    pub op: CodeReadOp,
    #[serde(default)]
    pub kwargs: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_project: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub already_listed: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl DaemonCodeQueryRequest {
    pub(crate) fn project_selector(&self) -> Option<&str> {
        self.project
            .as_deref()
            .or_else(|| self.kwargs.get("project").and_then(Value::as_str))
            .filter(|value| !value.trim().is_empty())
    }
}

/// Observed omissions from one row-producing call, separate from its script value.
/// `omitted_rows` counts observed eligible rows clipped by limits, not withheld
/// files. It is only a lower bound when `omitted_rows_inexact` is true.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeReadCompleteness {
    pub omitted_rows: usize,
    pub withheld_files: usize,
    pub unparsed_files: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub omitted_rows_inexact: bool,
    /// Files whose grammar cannot express the query. Informational: they cannot
    /// hold a match, so they never count as unparsed and never raise a notice alone.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub incompatible_grammar_files: usize,
    /// Returned rows whose source was cut by a token budget.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub truncated_rows: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld_listed: Vec<WithheldFileEntry>,
}

pub use crate::live_index::search::{WithheldFileEntry, WithheldReason};

fn is_false(flag: &bool) -> bool {
    !*flag
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

impl CodeReadCompleteness {
    pub fn is_empty(&self) -> bool {
        let mut probe = self.clone();
        probe.incompatible_grammar_files = 0;
        probe == Self::default()
    }
}

#[derive(Debug, Clone)]
pub struct CodeReadResult {
    pub value: Value,
    pub completeness: CodeReadCompleteness,
    pub withheld: Vec<WithheldMeta>,
    pub notes: Vec<String>,
    pub receipt: SourceReceipt,
}

/// Wire reply returned by `POST /v1/sessions/{session_id}/code-query`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DaemonCodeQueryResponse {
    Ok {
        value: Value,
        #[serde(default, skip_serializing_if = "CodeReadCompleteness::is_empty")]
        completeness: CodeReadCompleteness,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        withheld: Vec<WithheldMeta>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        notes: Vec<String>,
        receipt: SourceReceipt,
    },
    Error {
        error: CodeBackendError,
    },
}

impl From<Result<CodeReadResult, CodeBackendError>> for DaemonCodeQueryResponse {
    fn from(result: Result<CodeReadResult, CodeBackendError>) -> Self {
        match result {
            Ok(result) => Self::Ok {
                value: result.value,
                completeness: result.completeness,
                withheld: result.withheld,
                notes: result.notes,
                receipt: result.receipt,
            },
            Err(mut error) => {
                error.receipt.get_or_insert_with(SourceReceipt::default);
                Self::Error { error }
            }
        }
    }
}

/// Transport-neutral read-only query backend for `CodeModeRunner` and `symforge q`.
pub trait CodeReadBackend: Send + Sync {
    fn execute_op(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
    ) -> Result<Value, CodeBackendError>;

    fn execute_op_with_completeness(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
        _already_listed: &BTreeSet<String>,
    ) -> Result<CodeReadResult, CodeBackendError> {
        self.execute_op(op, kwargs).map(|value| CodeReadResult {
            value,
            completeness: CodeReadCompleteness::default(),
            withheld: Vec::new(),
            notes: Vec::new(),
            receipt: SourceReceipt::default(),
        })
    }

    fn execute_op_with_deadline(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
        already_listed: &BTreeSet<String>,
        _deadline: Instant,
    ) -> Result<CodeReadResult, CodeBackendError> {
        self.execute_op_with_completeness(op, kwargs, already_listed)
    }

    fn invalidate_cached_generation(&self) {}
}

impl<F> CodeReadBackend for F
where
    F: Fn(CodeReadOp, Map<String, Value>) -> Result<Value, CodeBackendError> + Send + Sync,
{
    fn execute_op(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
    ) -> Result<Value, CodeBackendError> {
        self(op, kwargs)
    }
}

/// Revalidation handle for a cached secondary checkout wrapper. Only the
/// wrapper handed out for a cached checkout carries this, so a byte mismatch
/// detected while rendering an answer can refresh the authoritative cache.
struct SharedCheckoutRefresh {
    cache: Arc<SharedCheckoutCache>,
    root: PathBuf,
    binding: crate::domain::RootBinding,
    ephemeral: bool,
    fresh_load: AtomicBool,
}

/// In-process read-only backend backed by a `SharedIndex` and repository root.
pub struct LocalCodeBackend {
    index: SharedIndex,
    repo_root: Option<PathBuf>,
    source_authority: Option<Arc<ProjectSourceAuthority>>,
    project_name: String,
    project_state_dir: Option<crate::domain::ProjectStateDir>,
    project_binding: Option<Arc<Mutex<LocalCodeBinding>>>,
    pinned_snapshot: Mutex<Option<(Arc<PublishedGeneration>, Arc<PublishedSourceSet>)>>,
    read_admission: Option<bool>,
    read_backends: Mutex<HashMap<PathBuf, Arc<LocalCodeBackend>>>,
    shared_read_checkouts: Option<Arc<SharedCheckoutCache>>,
    checkout_open_wait: Option<Duration>,
    request_cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    shared_checkout_refresh: Option<SharedCheckoutRefresh>,
}

pub(crate) struct LocalCodeBinding {
    pub generation: u64,
    pub state_dir: Option<crate::domain::ProjectStateDir>,
}

/// Maximum distinct secondary checkouts retained by one long-lived standalone
/// stdio session. Bounded LRU eviction keeps memory predictable; active scripts
/// retain their own `Arc<SharedIndex>` until they finish.
pub(crate) const MAX_SHARED_READ_CHECKOUTS: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CheckoutGitIdentity {
    common_dir: Option<String>,
    head_name: Option<String>,
    tip: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CheckoutChangeTime(i128);

#[derive(Clone, Debug, PartialEq, Eq)]
struct CheckoutFingerprint {
    coverage: crate::domain::CoverageStatus,
    entries: Vec<crate::domain::ScoutedEntry>,
    issues: Vec<crate::domain::ScoutIssue>,
    change_times: Vec<Option<CheckoutChangeTime>>,
    git: Option<CheckoutGitIdentity>,
}

struct CachedCheckout {
    root: PathBuf,
    project_name: String,
    index: SharedIndex,
    project_state_dir: Option<crate::domain::ProjectStateDir>,
    exclusions: crate::discovery::SourceExclusions,
    root_identity: crate::index_lifecycle::physical_root::PhysicalRootIdentity,
    fingerprint: Option<CheckoutFingerprint>,
}

impl CachedCheckout {
    fn to_local_backend(
        &self,
        authority: Arc<ProjectSourceAuthority>,
        ephemeral: bool,
    ) -> LocalCodeBackend {
        LocalCodeBackend::new(
            Arc::clone(&self.index),
            Some(self.root.clone()),
            self.project_name.clone(),
            self.project_state_dir.clone(),
        )
        .with_source_authority(Some(authority))
        .with_read_admission(ephemeral)
    }
}

#[derive(Clone)]
struct CheckoutFlightOutcome {
    checkout: Arc<CachedCheckout>,
    loaded: bool,
}

struct CheckoutAcquisition {
    checkout: Arc<CachedCheckout>,
    loaded: bool,
}

const CHECKOUT_OPEN_WAIT_POLL: Duration = Duration::from_millis(10);
const MAX_CONCURRENT_CHECKOUT_OPENS: usize = 2;

struct CheckoutFlight {
    result: Mutex<Option<Result<CheckoutFlightOutcome, CodeBackendError>>>,
    ready: Condvar,
    /// Request sequence at which this flight's scan/open work began. A reader
    /// may consume this result only when this sequence is at or after the
    /// reader's own arrival sequence.
    scan_started_seq: u64,
    /// True when this flight revalidates an existing cached checkout. Fresh
    /// opens validate the tree before and after loading, so a later retry may
    /// join a background fresh-open flight without discarding its result.
    revalidates_existing: bool,
    /// Set once a waiter returns Pending for this flight; its retry may join
    /// this fresh open instead of starting another load.
    had_pending_waiter: AtomicBool,
}

enum CheckoutWaitOutcome {
    Completed(Result<CheckoutFlightOutcome, CodeBackendError>),
    Pending,
    Cancelled,
}

struct CheckoutWait<'a> {
    deadline: Option<Instant>,
    cancelled: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
}

impl CheckoutFlight {
    fn new(scan_started_seq: u64, revalidates_existing: bool) -> Self {
        Self {
            result: Mutex::new(None),
            ready: Condvar::new(),
            scan_started_seq,
            revalidates_existing,
            had_pending_waiter: AtomicBool::new(false),
        }
    }

    fn complete(&self, result: Result<CheckoutFlightOutcome, CodeBackendError>) {
        *self.result.lock() = Some(result);
        self.ready.notify_all();
    }

    /// Bounded wait for the single-flight open/refresh. The waiter never owns
    /// the open: expiry or request cancellation returns promptly while the
    /// pool worker continues and later retries join this same flight.
    fn wait_bounded(
        &self,
        deadline: Option<Instant>,
        cancelled: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> CheckoutWaitOutcome {
        let mut guard = self.result.lock();
        loop {
            if let Some(result) = guard.as_ref() {
                return CheckoutWaitOutcome::Completed(result.clone());
            }
            if cancelled.is_some_and(|is_cancelled| is_cancelled()) {
                return CheckoutWaitOutcome::Cancelled;
            }
            let now = Instant::now();
            let timeout = match deadline {
                Some(deadline) => {
                    if now >= deadline {
                        self.had_pending_waiter.store(true, Ordering::Release);
                        return CheckoutWaitOutcome::Pending;
                    }
                    (deadline - now).min(CHECKOUT_OPEN_WAIT_POLL)
                }
                None => CHECKOUT_OPEN_WAIT_POLL,
            };
            let _ = self.ready.wait_for(&mut guard, timeout);
        }
    }
}

struct CheckoutOpenJob {
    root: PathBuf,
    binding: crate::domain::RootBinding,
    ephemeral: bool,
    authority: Arc<ProjectSourceAuthority>,
    existing: Option<Arc<CachedCheckout>>,
    key: (PathBuf, bool),
    flight: Arc<CheckoutFlight>,
    state: Arc<Mutex<CheckoutCacheState>>,
    generation: u64,
    force_refresh: bool,
    scan_started_seq: u64,
    dispatch: tracing::Dispatch,
}

struct CheckoutOpenQueue {
    jobs: VecDeque<CheckoutOpenJob>,
    closed: bool,
}

/// Bounded background open/refresh workers. Waiting callers can time out or
/// cancel without abandoning an open that may still publish; queued and
/// running jobs retain their flight so retries coalesce onto them.
struct CheckoutOpenPool {
    queue: Arc<(Mutex<CheckoutOpenQueue>, Condvar)>,
    spawned: usize,
}

impl CheckoutOpenPool {
    fn new() -> Self {
        let queue = Arc::new((
            Mutex::new(CheckoutOpenQueue {
                jobs: VecDeque::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let mut spawned = 0usize;
        for index in 0..MAX_CONCURRENT_CHECKOUT_OPENS {
            let worker_queue = Arc::clone(&queue);
            match std::thread::Builder::new()
                .name(format!("symforge-checkout-open-{index}"))
                .spawn(move || checkout_open_worker(worker_queue))
            {
                Ok(_) => spawned += 1,
                Err(error) => {
                    tracing::warn!(%error, "failed to spawn checkout open worker");
                }
            }
        }
        Self { queue, spawned }
    }

    fn submit(&self, job: CheckoutOpenJob) -> bool {
        let (lock, ready) = &*self.queue;
        let mut queue = lock.lock();
        if queue.closed || self.spawned == 0 {
            return false;
        }
        queue.jobs.push_back(job);
        ready.notify_one();
        true
    }

    fn close(&self) {
        let (lock, ready) = &*self.queue;
        let jobs = {
            let mut queue = lock.lock();
            queue.closed = true;
            std::mem::take(&mut queue.jobs)
        };
        ready.notify_all();
        for job in jobs {
            job.flight.complete(Err(checkout_open_refusal()));
        }
    }
}

fn checkout_open_worker(queue: Arc<(Mutex<CheckoutOpenQueue>, Condvar)>) {
    loop {
        let job = {
            let (lock, ready) = &*queue;
            let mut queue = lock.lock();
            loop {
                if let Some(job) = queue.jobs.pop_front() {
                    break Some(job);
                }
                if queue.closed {
                    break None;
                }
                ready.wait(&mut queue);
            }
        };
        let Some(job) = job else {
            break;
        };
        run_checkout_open_job(job);
    }
}

fn run_checkout_open_job(job: CheckoutOpenJob) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tracing::dispatcher::with_default(&job.dispatch, || {
            if let Some(existing) = job.existing.as_ref() {
                if existing.root_identity == job.authority.admission_root()
                    && job.authority.verify_physical_root_anchor().is_ok()
                {
                    let observed = compute_checkout_fingerprint(&job.root, &existing.exclusions)
                        .map_err(|_| checkout_open_refusal())?;
                    if !job.force_refresh
                        && existing.fingerprint.as_ref() == Some(&observed)
                        && checkout_index_reusable(&existing.index)
                    {
                        Ok(CheckoutFlightOutcome {
                            checkout: Arc::clone(existing),
                            loaded: false,
                        })
                    } else {
                        refresh_checkout_state(existing, &job.root, &job.authority, observed).map(
                            |checkout| CheckoutFlightOutcome {
                                checkout,
                                loaded: true,
                            },
                        )
                    }
                } else {
                    open_checkout_state(&job.root, &job.binding, job.ephemeral, &job.authority).map(
                        |checkout| CheckoutFlightOutcome {
                            checkout,
                            loaded: true,
                        },
                    )
                }
            } else {
                open_checkout_state(&job.root, &job.binding, job.ephemeral, &job.authority).map(
                    |checkout| CheckoutFlightOutcome {
                        checkout,
                        loaded: true,
                    },
                )
            }
        })
    }))
    .unwrap_or_else(|_| {
        tracing::error!("checkout open worker panicked");
        Err(checkout_open_refusal())
    });

    let mut evicted = Vec::new();
    {
        let mut state = job.state.lock();
        let current = state
            .flights
            .get(&job.key)
            .is_some_and(|current| Arc::ptr_eq(current, &job.flight));
        if current {
            state.flights.remove(&job.key);
            if state.generation == job.generation && !state.closed {
                match &result {
                    Ok(outcome) => {
                        let checkout = &outcome.checkout;
                        state.clock = state.clock.wrapping_add(1);
                        let now = state.clock;
                        if state
                            .entries
                            .get(&job.key)
                            .is_some_and(|slot| Arc::ptr_eq(&slot.checkout, checkout))
                        {
                            if let Some(slot) = state.entries.get_mut(&job.key) {
                                slot.last_used = now;
                                slot.scan_started_seq = job.scan_started_seq;
                            }
                        } else {
                            state.entries.insert(
                                job.key.clone(),
                                CheckoutCacheSlot {
                                    checkout: Arc::clone(checkout),
                                    last_used: now,
                                    scan_started_seq: job.scan_started_seq,
                                },
                            );
                            while state.entries.len() > MAX_SHARED_READ_CHECKOUTS {
                                let victim = state
                                    .entries
                                    .iter()
                                    .filter(|(entry_key, _)| **entry_key != job.key)
                                    .min_by_key(|(_, slot)| slot.last_used)
                                    .map(|(entry_key, _)| entry_key.clone());
                                let Some(victim) = victim else {
                                    break;
                                };
                                if let Some(slot) = state.entries.remove(&victim) {
                                    evicted.push(slot.checkout);
                                }
                            }
                        }
                    }
                    Err(_) => {
                        state.entries.remove(&job.key);
                    }
                }
            }
        }
    }
    job.flight.complete(result);
    drop(evicted);
}

struct CheckoutCacheSlot {
    checkout: Arc<CachedCheckout>,
    last_used: u64,
    /// Arrival sequence at which the scan validating this cached checkout
    /// started. Late wakers whose request predates that scan can reuse it
    /// without starting a redundant scan.
    scan_started_seq: u64,
}

struct CheckoutCacheState {
    entries: HashMap<(PathBuf, bool), CheckoutCacheSlot>,
    flights: HashMap<(PathBuf, bool), Arc<CheckoutFlight>>,
    clock: u64,
    request_seq: u64,
    generation: u64,
    closed: bool,
}

/// Session-scoped opened secondary checkout state shared by standalone Code
/// Mode scripts. Indexes and snapshots are shared; pins, receipts and source
/// authority wrappers are created per script/request. Every lookup revalidates
/// the physical root and disk fingerprint before reuse, and concurrent opens
/// of one canonical root share a single in-flight leader.
mod shared_checkout_cache_type {
    use super::{CheckoutCacheState, CheckoutOpenPool};
    use parking_lot::Mutex;
    use std::sync::Arc;

    pub struct SharedCheckoutCache {
        pub(super) state: Arc<Mutex<CheckoutCacheState>>,
        pub(super) pool: CheckoutOpenPool,
    }
}

#[cfg(not(feature = "__test-internals"))]
pub(crate) use shared_checkout_cache_type::SharedCheckoutCache;
#[cfg(feature = "__test-internals")]
pub use shared_checkout_cache_type::SharedCheckoutCache;

impl Default for SharedCheckoutCache {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SharedCheckoutCache {
    fn drop(&mut self) {
        {
            let mut state = self.state.lock();
            state.closed = true;
            state.generation = state.generation.wrapping_add(1);
            state.flights.clear();
            state.entries.clear();
        }
        self.pool.close();
    }
}

impl SharedCheckoutCache {
    #[cfg(not(feature = "__test-internals"))]
    pub(crate) fn new() -> Self {
        Self::new_inner()
    }

    #[cfg(feature = "__test-internals")]
    pub fn new() -> Self {
        Self::new_inner()
    }

    fn new_inner() -> Self {
        Self {
            state: Arc::new(Mutex::new(CheckoutCacheState {
                entries: HashMap::new(),
                flights: HashMap::new(),
                clock: 0,
                request_seq: 0,
                generation: 0,
                closed: false,
            })),
            pool: CheckoutOpenPool::new(),
        }
    }

    /// True while any background checkout open/refresh is queued or running.
    /// Mutating nested tools are refused until pending opens finish.
    pub(crate) fn has_pending_opens(&self) -> bool {
        !self.state.lock().flights.is_empty()
    }

    /// Release every cached checkout (project switch / session teardown).
    /// In-flight workers from the old generation finish for their own callers
    /// but cannot repopulate the cache or disturb a newer flight.
    pub(crate) fn clear(&self) {
        let entries = {
            let mut state = self.state.lock();
            state.generation = state.generation.wrapping_add(1);
            state.flights.clear();
            std::mem::take(&mut state.entries)
        };
        drop(entries);
    }

    fn acquire(
        &self,
        root: &Path,
        binding: &crate::domain::RootBinding,
        ephemeral: bool,
        authority: Arc<ProjectSourceAuthority>,
        wait_deadline: Option<Instant>,
        cancelled: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<CheckoutAcquisition, CodeBackendError> {
        self.acquire_with_mode(
            root,
            binding,
            ephemeral,
            authority,
            false,
            CheckoutWait {
                deadline: wait_deadline,
                cancelled,
            },
        )
    }

    /// Reload a cached checkout after answer-byte verification proved the
    /// published bytes stale. Unlike ordinary reuse this forces the reload
    /// even if the metadata/change-time fingerprint still compares equal.
    fn refresh_after_answer_mismatch(
        &self,
        root: &Path,
        binding: &crate::domain::RootBinding,
        ephemeral: bool,
        authority: Arc<ProjectSourceAuthority>,
        wait_deadline: Option<Instant>,
        cancelled: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<Arc<CachedCheckout>, CodeBackendError> {
        self.acquire_with_mode(
            root,
            binding,
            ephemeral,
            authority,
            true,
            CheckoutWait {
                deadline: wait_deadline,
                cancelled,
            },
        )
        .map(|acquisition| acquisition.checkout)
    }

    fn mark_unverified(&self, root: &Path, ephemeral: bool) {
        let key = (root.to_path_buf(), ephemeral);
        let mut state = self.state.lock();
        if let Some(slot) = state.entries.get_mut(&key)
            && slot.checkout.fingerprint.is_some()
        {
            let old = &slot.checkout;
            slot.checkout = Arc::new(CachedCheckout {
                root: old.root.clone(),
                project_name: old.project_name.clone(),
                index: Arc::clone(&old.index),
                project_state_dir: old.project_state_dir.clone(),
                exclusions: old.exclusions.clone(),
                root_identity: old.root_identity,
                fingerprint: None,
            });
        }
    }

    fn acquire_with_mode(
        &self,
        root: &Path,
        binding: &crate::domain::RootBinding,
        ephemeral: bool,
        authority: Arc<ProjectSourceAuthority>,
        force_refresh: bool,
        wait: CheckoutWait<'_>,
    ) -> Result<CheckoutAcquisition, CodeBackendError> {
        let key = (root.to_path_buf(), ephemeral);
        let already_cancelled = wait.cancelled.is_some_and(|is_cancelled| is_cancelled());
        // Each reader captures its own arrival sequence once. A scan/flight
        // may satisfy this reader only when the scan started at or after this
        // sequence; an older flight is waited out and the reader checks again
        // (or starts the next scan). Retries keep the original arrival
        // sequence so readers waiting on one scan can all share the next one.
        let request_seq = {
            let mut state = self.state.lock();
            state.request_seq = state.request_seq.wrapping_add(1);
            state.request_seq
        };
        loop {
            let mut reusable_existing: Option<Arc<CachedCheckout>> = None;
            let (flight, is_leader, existing, generation) = {
                let mut state = self.state.lock();
                if let Some(flight) = state.flights.get(&key) {
                    (Some(Arc::clone(flight)), false, None, state.generation)
                } else if !force_refresh
                    && let Some(slot) = state.entries.get(&key)
                    && slot.checkout.fingerprint.is_some()
                    && slot.scan_started_seq >= request_seq
                    && checkout_index_reusable(&slot.checkout.index)
                {
                    reusable_existing = Some(Arc::clone(&slot.checkout));
                    (None, false, None, state.generation)
                } else if already_cancelled {
                    return Err(checkout_wait_refusal(
                        root,
                        binding,
                        CheckoutWaitDisposition::CancelledBeforeOpen,
                    ));
                } else {
                    state.request_seq = state.request_seq.wrapping_add(1);
                    let scan_started_seq = state.request_seq;
                    let existing = state
                        .entries
                        .get(&key)
                        .map(|slot| Arc::clone(&slot.checkout));
                    let revalidates_existing = existing.is_some();
                    let flight =
                        Arc::new(CheckoutFlight::new(scan_started_seq, revalidates_existing));
                    state.flights.insert(key.clone(), Arc::clone(&flight));
                    let generation = state.generation;
                    (Some(flight), true, existing, generation)
                }
            };
            if let Some(checkout) = reusable_existing {
                if checkout.root_identity != authority.admission_root()
                    || authority.verify_physical_root_anchor().is_err()
                {
                    return Err(checkout_root_changed_refusal());
                }
                return Ok(CheckoutAcquisition {
                    checkout,
                    loaded: false,
                });
            }
            let flight = flight.expect("acquire action selected a flight");
            if is_leader {
                #[cfg(feature = "__test-internals")]
                {
                    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        maybe_panic_checkout_flight_leader_for_test(root);
                    }));
                    if let Err(payload) = panic {
                        {
                            let mut state = self.state.lock();
                            let current = state
                                .flights
                                .get(&key)
                                .is_some_and(|current| Arc::ptr_eq(current, &flight));
                            if current {
                                state.flights.remove(&key);
                                if state.generation == generation {
                                    state.entries.remove(&key);
                                }
                            }
                        }
                        flight.complete(Err(checkout_open_refusal()));
                        std::panic::resume_unwind(payload);
                    }
                }
                let job = CheckoutOpenJob {
                    root: root.to_path_buf(),
                    binding: binding.clone(),
                    ephemeral,
                    authority: Arc::clone(&authority),
                    existing,
                    key: key.clone(),
                    flight: Arc::clone(&flight),
                    state: Arc::clone(&self.state),
                    generation,
                    force_refresh,
                    scan_started_seq: flight.scan_started_seq,
                    dispatch: tracing::dispatcher::get_default(|dispatch| dispatch.clone()),
                };
                if !self.pool.submit(job) {
                    {
                        let mut state = self.state.lock();
                        if state
                            .flights
                            .get(&key)
                            .is_some_and(|current| Arc::ptr_eq(current, &flight))
                        {
                            state.flights.remove(&key);
                        }
                    }
                    flight.complete(Err(checkout_open_refusal()));
                }
            }

            match flight.wait_bounded(wait.deadline, wait.cancelled) {
                CheckoutWaitOutcome::Completed(result) => {
                    let outcome = result?;
                    if flight.scan_started_seq < request_seq
                        && (flight.revalidates_existing
                            || !flight.had_pending_waiter.load(Ordering::Acquire))
                    {
                        // This scan started before our request; do not serve its
                        // result. Loop to reuse a newer completed scan or lead one.
                        continue;
                    }
                    if force_refresh && !outcome.loaded {
                        // A fingerprint-only reuse cannot satisfy a reader whose
                        // named-file bytes proved stale; wait for or lead a load.
                        continue;
                    }
                    let loaded = outcome.loaded;
                    let checkout = outcome.checkout;
                    if checkout.root_identity != authority.admission_root()
                        || authority.verify_physical_root_anchor().is_err()
                    {
                        return Err(checkout_root_changed_refusal());
                    }
                    return Ok(CheckoutAcquisition { checkout, loaded });
                }
                CheckoutWaitOutcome::Pending => {
                    let error =
                        checkout_wait_refusal(root, binding, CheckoutWaitDisposition::Pending);
                    tracing::info!(
                        project_id = %crate::daemon::project_key(root),
                        project_name = %checkout_project_name(root),
                        root = %crate::paths::normalized_path_string(root),
                        "checkout open wait bound reached; returning pending result while opening continues; retry joins existing open"
                    );
                    return Err(error);
                }
                CheckoutWaitOutcome::Cancelled => {
                    let error = checkout_wait_refusal(
                        root,
                        binding,
                        CheckoutWaitDisposition::CancelledWhileWaiting,
                    );
                    tracing::info!(
                        project_id = %crate::daemon::project_key(root),
                        project_name = %checkout_project_name(root),
                        root = %crate::paths::normalized_path_string(root),
                        "checkout open wait cancelled; returning cancelled disposition while opening continues; retry joins existing open"
                    );
                    return Err(error);
                }
            }
        }
    }
}

#[cfg(feature = "__test-internals")]
fn checkout_test_roots_match(left: &Path, right: &Path) -> bool {
    let canonical = |path: &Path| dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(left) == canonical(right)
}

#[cfg(feature = "__test-internals")]
static PANIC_NEXT_CHECKOUT_FLIGHT_LEADER: std::sync::LazyLock<Mutex<Vec<PathBuf>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));

/// Arm a one-shot panic in the next checkout-cache flight leader for `root`.
/// Test-only (`__test-internals`); the root match is canonicalized so fixture
/// paths and canonical checkout roots compare equal.
#[cfg(feature = "__test-internals")]
pub fn panic_next_checkout_flight_leader_for_test(root: &Path) {
    PANIC_NEXT_CHECKOUT_FLIGHT_LEADER
        .lock()
        .push(root.to_path_buf());
}

#[cfg(feature = "__test-internals")]
fn maybe_panic_checkout_flight_leader_for_test(root: &Path) {
    let armed = {
        let mut roots = PANIC_NEXT_CHECKOUT_FLIGHT_LEADER.lock();
        roots
            .iter()
            .position(|armed| checkout_test_roots_match(armed, root))
            .map(|index| roots.remove(index))
    };
    if let Some(armed) = armed {
        panic!(
            "panic_next_checkout_flight_leader_for_test: injected panic for leader on {}",
            armed.display()
        );
    }
}

#[cfg(feature = "__test-internals")]
#[derive(Default)]
struct CheckoutScanHoldProgress {
    reached: bool,
    released: bool,
}

#[cfg(feature = "__test-internals")]
struct CheckoutScanHoldState {
    progress: Mutex<CheckoutScanHoldProgress>,
    changed: Condvar,
}

#[cfg(feature = "__test-internals")]
impl CheckoutScanHoldState {
    fn new() -> Self {
        Self {
            progress: Mutex::new(CheckoutScanHoldProgress::default()),
            changed: Condvar::new(),
        }
    }

    fn reach_and_wait(&self) {
        let mut progress = self.progress.lock();
        progress.reached = true;
        self.changed.notify_all();
        while !progress.released {
            self.changed.wait(&mut progress);
        }
    }

    fn wait_until_scan_finished(&self, timeout: std::time::Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut progress = self.progress.lock();
        while !progress.reached {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let _ = self.changed.wait_for(&mut progress, remaining);
        }
        true
    }

    fn release(&self) {
        let mut progress = self.progress.lock();
        progress.released = true;
        self.changed.notify_all();
    }
}

#[cfg(feature = "__test-internals")]
type ArmedCheckoutScanHolds = Mutex<Vec<(PathBuf, Arc<CheckoutScanHoldState>)>>;

#[cfg(feature = "__test-internals")]
static HOLD_NEXT_CHECKOUT_SCAN: std::sync::LazyLock<ArmedCheckoutScanHolds> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));

/// Handle returned by [`arm_hold_next_checkout_scan_for_test`]. Dropping the
/// handle releases a paused leader and removes an armed-but-not-yet-reached
/// hold, so a failed test cannot strand the next scan.
#[cfg(feature = "__test-internals")]
pub struct CheckoutScanHoldHandle {
    state: Arc<CheckoutScanHoldState>,
}

#[cfg(feature = "__test-internals")]
impl CheckoutScanHoldHandle {
    /// Wait until the armed scan reaches the post-scan pause point. Returns
    /// `true` when reached, `false` on timeout (deterministic bound).
    pub fn wait_until_scan_finished(&self, timeout: std::time::Duration) -> bool {
        self.state.wait_until_scan_finished(timeout)
    }

    /// Release a paused scan leader so it can publish/compare its result.
    pub fn release(&self) {
        self.state.release();
    }
}

#[cfg(feature = "__test-internals")]
impl Drop for CheckoutScanHoldHandle {
    fn drop(&mut self) {
        self.state.release();
        let mut holds = HOLD_NEXT_CHECKOUT_SCAN.lock();
        holds.retain(|(_, state)| !Arc::ptr_eq(state, &self.state));
    }
}

/// Arm a one-shot pause in the next checkout-cache scan leader for `root`,
/// immediately after its fingerprint scan completes and before cache publish.
/// Test-only (`__test-internals`); the root match is canonicalized.
#[cfg(feature = "__test-internals")]
pub fn arm_hold_next_checkout_scan_for_test(root: &Path) -> CheckoutScanHoldHandle {
    let root = root.to_path_buf();
    let state = Arc::new(CheckoutScanHoldState::new());
    HOLD_NEXT_CHECKOUT_SCAN
        .lock()
        .push((root.clone(), Arc::clone(&state)));
    CheckoutScanHoldHandle { state }
}

#[cfg(feature = "__test-internals")]
fn maybe_hold_checkout_scan_for_test(root: &Path) {
    let state = {
        let mut holds = HOLD_NEXT_CHECKOUT_SCAN.lock();
        holds
            .iter()
            .position(|(armed, _)| checkout_test_roots_match(armed, root))
            .map(|index| holds.remove(index).1)
    };
    if let Some(state) = state {
        state.reach_and_wait();
    }
}

fn checkout_index_reusable(index: &SharedIndex) -> bool {
    let generation = index.published_generation();
    let live = &generation.live;
    match live.index_state() {
        IndexState::Ready => true,
        // Snapshot restore serves restored rows while background verification
        // is still in flight; returning the just-opened checkout keeps the
        // single warm restore instead of triggering a fresh reload.
        IndexState::Loading => matches!(
            live.snapshot_verify_state(),
            crate::live_index::store::SnapshotVerifyState::Pending
                | crate::live_index::store::SnapshotVerifyState::Running(_)
        ),
        _ => false,
    }
}

fn checkout_open_refusal() -> CodeBackendError {
    CodeBackendError::refusal(
        "project_routing",
        "The checkout could not be opened for reading",
    )
}

fn checkout_root_changed_refusal() -> CodeBackendError {
    CodeBackendError::refusal(
        "invalid_path",
        "The checkout root changed during read admission",
    )
}

#[derive(Clone, Copy)]
enum CheckoutWaitDisposition {
    Pending,
    CancelledWhileWaiting,
    CancelledBeforeOpen,
}

fn checkout_project_name(root: &Path) -> String {
    root.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("project")
        .to_owned()
}

fn checkout_pending_evidence(
    root: &Path,
    project_name: &str,
    kind: &str,
    opening_continues: bool,
) -> ProjectEvidence {
    let project_id = crate::daemon::project_key(root);
    ProjectEvidence {
        project_id: project_id.clone(),
        project_name: project_name.to_owned(),
        canonical_root: Some(crate::paths::normalized_path_string(root)),
        generation: 0,
        index_state: "Loading".to_owned(),
        trust: "Loading".to_owned(),
        load_source: "pending".to_owned(),
        index_files: 0,
        index_symbols: 0,
        stale_because: None,
        secrets_warning: None,
        pending_changes: None,
        freshness: Some(AnswerFreshness {
            state: AnswerFreshnessState::Unconfirmed,
            scope: "publication".to_owned(),
            reason: Some(format!(
                "{kind} project_name={project_name} project_id={project_id} opening_continues={opening_continues} retry_joins_existing=true"
            )),
        }),
    }
}

fn checkout_wait_refusal(
    root: &Path,
    _binding: &crate::domain::RootBinding,
    disposition: CheckoutWaitDisposition,
) -> CodeBackendError {
    let project_name = checkout_project_name(root);
    let project_id = crate::daemon::project_key(root);
    let root_text = crate::paths::normalized_path_string(root);
    let (kind, opening_continues, message) = match disposition {
        CheckoutWaitDisposition::Pending => (
            "checkout_open_pending",
            true,
            format!(
                "Pending checkout open for project '{project_name}' ({project_id}) at {root_text}. Opening continues in the background; retry the same read to join the existing in-flight open without starting a duplicate load. Mutations are refused until the open finishes."
            ),
        ),
        CheckoutWaitDisposition::CancelledWhileWaiting => (
            "checkout_open_cancelled",
            true,
            format!(
                "Request cancelled while waiting for checkout open of project '{project_name}' ({project_id}) at {root_text}. Opening continues in the background; retry the same read to join the existing in-flight open without starting a duplicate load. Mutations are refused until the open finishes."
            ),
        ),
        CheckoutWaitDisposition::CancelledBeforeOpen => (
            "checkout_open_cancelled",
            false,
            format!(
                "Request cancelled before checkout open of project '{project_name}' ({project_id}) at {root_text} started; retry in a new code_execute call. No mutations ran."
            ),
        ),
    };
    let mut error = CodeBackendError::refusal(kind, message);
    error.receipt = Some(SourceReceipt::Project {
        project: Box::new(checkout_pending_evidence(
            root,
            &project_name,
            kind,
            opening_continues,
        )),
    });
    error
}

#[cfg(debug_assertions)]
fn checkout_open_test_delay() {
    let Ok(raw) = std::env::var("SYMFORGE_TEST_CHECKOUT_OPEN_DELAY_MS") else {
        return;
    };
    let Ok(ms) = raw.trim().parse::<u64>() else {
        return;
    };
    let ms = ms.min(60_000);
    if ms == 0 {
        return;
    }
    tracing::info!(
        delay_ms = ms,
        "checkout open deterministic test delay active (SYMFORGE_TEST_CHECKOUT_OPEN_DELAY_MS)"
    );
    std::thread::sleep(Duration::from_millis(ms));
}

#[cfg(not(debug_assertions))]
fn checkout_open_test_delay() {}

fn checkout_git_identity(root: &Path) -> Option<CheckoutGitIdentity> {
    let repository = git2::Repository::open(root).ok()?;
    let common_dir = dunce::canonicalize(repository.commondir())
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let (head_name, tip) = match repository.head() {
        Ok(head) => (
            head.name().ok().map(str::to_owned),
            head.target().map(|oid| oid.to_string()),
        ),
        Err(_) => (None, None),
    };
    Some(CheckoutGitIdentity {
        common_dir,
        head_name,
        tip,
    })
}

/// OS change time (Windows ChangeTime, Unix ctime). Unlike mtime this changes
/// on content/metadata mutation even when a writer restores the original
/// timestamp and keeps the byte length unchanged.
#[cfg(windows)]
#[allow(unsafe_code)]
fn checkout_file_change_time(path: &Path) -> Option<CheckoutChangeTime> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };

    let file = std::fs::File::open(path).ok()?;
    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: `file` owns a live handle for the duration of the call, and
    // `info` is the correctly sized output buffer for `FileBasicInfo`.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileBasicInfo,
            (&raw mut info).cast::<std::ffi::c_void>(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
        .ok()?;
    }
    Some(CheckoutChangeTime(i128::from(info.ChangeTime)))
}

#[cfg(unix)]
fn checkout_file_change_time(path: &Path) -> Option<CheckoutChangeTime> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some(CheckoutChangeTime(
        i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec()),
    ))
}

#[cfg(not(any(unix, windows)))]
fn checkout_file_change_time(_path: &Path) -> Option<CheckoutChangeTime> {
    None
}

fn compute_checkout_fingerprint(
    root: &Path,
    exclusions: &crate::discovery::SourceExclusions,
) -> anyhow::Result<CheckoutFingerprint> {
    let plan = crate::discovery::scout_repository_with_exclusions(root, exclusions)?;
    let change_times = crate::live_index::store::ordered_parallel_map(&plan.entries, |entry| {
        entry
            .absolute_path
            .as_deref()
            .and_then(checkout_file_change_time)
    });
    let fingerprint = CheckoutFingerprint {
        coverage: plan.coverage,
        entries: plan.entries,
        issues: plan.issues,
        change_times,
        git: checkout_git_identity(root),
    };
    #[cfg(feature = "__test-internals")]
    maybe_hold_checkout_scan_for_test(root);
    Ok(fingerprint)
}

#[cfg(feature = "__test-internals")]
static CHECKOUT_LOAD_COUNTS: std::sync::LazyLock<Mutex<HashMap<PathBuf, u64>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(feature = "__test-internals")]
fn record_checkout_load_for_test(root: &Path) {
    let canonical = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    *CHECKOUT_LOAD_COUNTS.lock().entry(canonical).or_insert(0) += 1;
}

/// Test-only count of successful checkout loads per canonical root.
#[cfg(feature = "__test-internals")]
pub fn checkout_load_count_for_test(root: &Path) -> u64 {
    let canonical = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    CHECKOUT_LOAD_COUNTS
        .lock()
        .get(&canonical)
        .copied()
        .unwrap_or(0)
}

enum CheckoutLoadMode<'a> {
    Open { ephemeral: bool },
    Refresh { existing: &'a Arc<CachedCheckout> },
}

/// Scan before, load once, scan after. A project that changes during the load
/// still answers its readers, but is published unverified (no fingerprint) so
/// the next reader scans and loads again instead of trusting stale state.
fn load_checkout_state(
    root: &Path,
    exclusions: &crate::discovery::SourceExclusions,
    before: &CheckoutFingerprint,
    authority: &Arc<ProjectSourceAuthority>,
    mode: CheckoutLoadMode<'_>,
) -> Result<Arc<CachedCheckout>, CodeBackendError> {
    match mode {
        CheckoutLoadMode::Open { ephemeral } => {
            let opened =
                LocalCodeBackend::open(root, ephemeral).map_err(|_| checkout_open_refusal())?;
            #[cfg(feature = "__test-internals")]
            record_checkout_load_for_test(root);
            let opened_authority = opened
                .source_authority
                .clone()
                .ok_or_else(checkout_open_refusal)?;
            if opened_authority.admission_root() != authority.admission_root() {
                return Err(checkout_root_changed_refusal());
            }
            let after = compute_checkout_fingerprint(root, exclusions)
                .map_err(|_| checkout_open_refusal())?;
            if opened_authority.verify_physical_root_anchor().is_err()
                || authority.verify_physical_root_anchor().is_err()
            {
                return Err(checkout_root_changed_refusal());
            }
            Ok(Arc::new(CachedCheckout {
                root: root.to_path_buf(),
                project_name: opened.project_name,
                index: opened.index,
                project_state_dir: opened.project_state_dir,
                exclusions: exclusions.clone(),
                root_identity: authority.admission_root(),
                fingerprint: (after == *before).then_some(after),
            }))
        }
        CheckoutLoadMode::Refresh { existing } => {
            existing
                .index
                .reload_for_binding_with_exclusions(
                    root,
                    existing.project_state_dir.clone(),
                    existing.exclusions.clone(),
                )
                .map_err(|_| checkout_open_refusal())?;
            #[cfg(feature = "__test-internals")]
            record_checkout_load_for_test(root);
            let after = compute_checkout_fingerprint(root, &existing.exclusions)
                .map_err(|_| checkout_open_refusal())?;
            if authority.verify_physical_root_anchor().is_err() {
                return Err(checkout_root_changed_refusal());
            }
            Ok(Arc::new(CachedCheckout {
                root: existing.root.clone(),
                project_name: existing.project_name.clone(),
                index: Arc::clone(&existing.index),
                project_state_dir: existing.project_state_dir.clone(),
                exclusions: existing.exclusions.clone(),
                root_identity: existing.root_identity,
                fingerprint: (after == *before).then_some(after),
            }))
        }
    }
}

fn open_checkout_state(
    root: &Path,
    binding: &crate::domain::RootBinding,
    ephemeral: bool,
    authority: &Arc<ProjectSourceAuthority>,
) -> Result<Arc<CachedCheckout>, CodeBackendError> {
    checkout_open_test_delay();
    let state_placement = crate::discovery::resolve_state_placement(binding);
    let exclusions =
        crate::discovery::SourceExclusions::for_state_placement(root, &state_placement);
    let before =
        compute_checkout_fingerprint(root, &exclusions).map_err(|_| checkout_open_refusal())?;
    load_checkout_state(
        root,
        &exclusions,
        &before,
        authority,
        CheckoutLoadMode::Open { ephemeral },
    )
}

fn refresh_checkout_state(
    existing: &Arc<CachedCheckout>,
    root: &Path,
    authority: &Arc<ProjectSourceAuthority>,
    observed: CheckoutFingerprint,
) -> Result<Arc<CachedCheckout>, CodeBackendError> {
    checkout_open_test_delay();
    load_checkout_state(
        root,
        &existing.exclusions,
        &observed,
        authority,
        CheckoutLoadMode::Refresh { existing },
    )
}

impl LocalCodeBackend {
    #[must_use]
    pub fn new(
        index: SharedIndex,
        repo_root: Option<PathBuf>,
        project_name: impl Into<String>,
        project_state_dir: Option<crate::domain::ProjectStateDir>,
    ) -> Self {
        Self {
            index,
            source_authority: repo_root.as_deref().map(project_source_authority),
            repo_root,
            project_name: project_name.into(),
            project_state_dir,
            project_binding: None,
            pinned_snapshot: Mutex::new(None),
            read_admission: None,
            read_backends: Mutex::new(HashMap::new()),
            shared_read_checkouts: None,
            checkout_open_wait: None,
            request_cancelled: None,
            shared_checkout_refresh: None,
        }
    }

    #[cfg(not(feature = "__test-internals"))]
    pub(crate) fn with_shared_checkout_cache(self, cache: Arc<SharedCheckoutCache>) -> Self {
        self.with_shared_checkout_cache_inner(cache)
    }

    /// Test door (`__test-internals`) for integration tests that share one
    /// checkout cache across script-local backend wrappers.
    #[cfg(feature = "__test-internals")]
    pub fn with_shared_checkout_cache(self, cache: Arc<SharedCheckoutCache>) -> Self {
        self.with_shared_checkout_cache_inner(cache)
    }

    fn with_shared_checkout_cache_inner(mut self, cache: Arc<SharedCheckoutCache>) -> Self {
        self.shared_read_checkouts = Some(cache);
        self
    }

    pub(crate) fn with_checkout_open_wait(mut self, wait: Duration) -> Self {
        self.checkout_open_wait = Some(wait);
        self
    }

    pub(crate) fn with_request_cancelled(
        mut self,
        cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Self {
        self.request_cancelled = cancelled;
        self
    }

    pub(crate) fn with_source_authority(
        mut self,
        authority: Option<Arc<ProjectSourceAuthority>>,
    ) -> Self {
        self.source_authority = authority;
        self
    }

    pub(crate) fn for_project_binding(mut self, binding: Arc<Mutex<LocalCodeBinding>>) -> Self {
        self.project_binding = Some(binding);
        self
    }

    #[cfg(not(feature = "__test-internals"))]
    pub(crate) fn with_read_admission(self, ephemeral: bool) -> Self {
        self.with_read_admission_inner(ephemeral)
    }

    /// Test door (`__test-internals`) to configure standalone-style absolute
    /// secondary checkout admission on an in-process backend wrapper.
    #[cfg(feature = "__test-internals")]
    pub fn with_read_admission(self, ephemeral: bool) -> Self {
        self.with_read_admission_inner(ephemeral)
    }

    fn with_read_admission_inner(mut self, ephemeral: bool) -> Self {
        self.read_admission = Some(ephemeral);
        self
    }

    fn matches_project(&self, selector: &str) -> bool {
        let Some(root) = self.repo_root.as_deref() else {
            return false;
        };
        if selector.starts_with("project-v1-") {
            crate::daemon::project_key(root) == selector
        } else {
            selector == self.project_name
        }
    }

    pub(crate) fn for_explicit_project(mut self, selector: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            self.matches_project(selector),
            "The project selector does not match the local checkout"
        );
        self.read_admission = None;
        Ok(self)
    }

    fn snapshot_pair(
        &self,
    ) -> Result<(Arc<PublishedGeneration>, Arc<PublishedSourceSet>), CodeBackendError> {
        let mut slot = self.pinned_snapshot.lock();
        if let Some(pair) = slot.as_ref() {
            return Ok((Arc::clone(&pair.0), Arc::clone(&pair.1)));
        }
        let source_set = self.index.published_source_set();
        let generation = source_set.current_generation();
        if self
            .project_binding
            .as_ref()
            .is_some_and(|binding| binding.lock().generation != generation.project_generation)
        {
            return Err(CodeBackendError::refusal(
                "project_routing",
                "active project changed during code_execute; start a fresh script",
            ));
        }
        if generation.live.index_state() == IndexState::Ready {
            *slot = Some((Arc::clone(&generation), Arc::clone(&source_set)));
        }
        Ok((generation, source_set))
    }
    /// Loads a repository root in-process without spawning a daemon:
    /// restores `.symforge/index.bin` when valid, or builds in-memory read-only.
    pub fn open_read_only(root: &Path) -> anyhow::Result<Self> {
        Self::open(root, false)
    }

    pub(crate) fn open(root: &Path, ephemeral: bool) -> anyhow::Result<Self> {
        let canonical = root.canonicalize()?;
        let binding = match crate::discovery::resolve_root_candidate(
            &canonical,
            crate::domain::RootCandidateSource::LaunchCwd,
            crate::domain::RootRequestMode::Automatic,
        ) {
            crate::domain::RootResolution::Bound(b) => b,
            other => {
                anyhow::bail!(
                    "project root '{}' refused by canonical source guard: {other:?}",
                    canonical.display()
                );
            }
        };
        let state_placement = if ephemeral {
            crate::domain::StatePlacement::MemoryOnly { failures: vec![] }
        } else {
            crate::discovery::resolve_state_placement(&binding)
        };
        let project_state_dir = state_placement.directory().cloned();
        let source_authority =
            crate::index_lifecycle::activation::project_source_authority(&binding.canonical_root);

        let shared: SharedIndex = if ephemeral {
            LiveIndex::load(&binding.canonical_root)?
        } else if let Some(snapshot) = crate::live_index::persist::load_snapshot_bound(
            &binding.canonical_root,
            &state_placement,
            &source_authority,
        )
        .map_err(|r| anyhow::anyhow!("snapshot load refused: {r:?}"))?
        {
            let snapshot_mtimes: std::collections::HashMap<String, u64> = snapshot
                .files
                .iter()
                .map(|(path, file)| (path.clone(), file.mtime_secs))
                .collect();
            let (live, code_signals) =
                crate::live_index::persist::snapshot_to_live_index_with_code_signals_bound(
                    snapshot,
                    &binding.canonical_root,
                    &source_authority,
                )
                .map_err(|r| anyhow::anyhow!("snapshot restore refused: {r:?}"))?;
            let restored = crate::live_index::SharedIndexHandle::shared_restored_for_state_placement_with_code_signals(
                live,
                &binding.canonical_root,
                &state_placement,
                code_signals,
            );
            crate::live_index::persist::background_verify_bound(
                &restored,
                &binding.canonical_root,
                &snapshot_mtimes,
                &source_authority,
                || false,
            );
            restored
        } else if matches!(
            state_placement,
            crate::domain::StatePlacement::ProjectLocal { .. }
        ) {
            LiveIndex::load_for_state_placement(&binding.canonical_root, &state_placement)?
        } else {
            let exclusions = crate::discovery::SourceExclusions::for_state_placement(
                &binding.canonical_root,
                &state_placement,
            );
            let idx = LiveIndex::empty();
            idx.reload_for_binding_with_exclusions(
                &binding.canonical_root,
                project_state_dir.clone(),
                exclusions,
            )?;
            idx
        };

        let project_name = binding
            .canonical_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project")
            .to_owned();

        Ok(Self::new(
            shared,
            Some(binding.canonical_root),
            project_name,
            project_state_dir,
        )
        .with_source_authority(Some(source_authority))
        .with_read_admission(ephemeral))
    }

    fn route_local_paths(
        &self,
        op: CodeReadOp,
        args: &mut Map<String, Value>,
        deadline: Option<Instant>,
    ) -> Result<Option<Arc<Self>>, CodeBackendError> {
        use super::read_routes::{
            admit_relative_read, classify_read_path, discover_read_checkout, relative_to_checkout,
            visit_read_paths,
        };

        let selector = args
            .get("project")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned);
        if selector
            .as_deref()
            .is_some_and(|value| !self.matches_project(value))
        {
            return Err(CodeBackendError::refusal(
                "project_routing",
                "The project selector does not match the local checkout",
            ));
        }
        let admission = self.read_admission.filter(|_| selector.is_none());
        let home = self.repo_root.as_deref();
        let mut selected: Option<Arc<Self>> = None;
        let mut home_used = false;
        let conflict = || {
            CodeBackendError::refusal(
                "project_routing",
                "All paths in one read must resolve to one repository",
            )
        };
        visit_read_paths(op, args, |raw| {
            if raw.is_empty() {
                return Ok(());
            }
            let path = Path::new(raw);
            if !classify_read_path(path)? {
                home_used = true;
                if selected.is_some() {
                    return Err(conflict());
                }
                return Ok(());
            }
            if let Some((root, relative)) = home
                .and_then(|root| relative_to_checkout(path, root).map(|relative| (root, relative)))
            {
                let authority = self.source_authority.as_deref().ok_or_else(|| {
                    CodeBackendError::refusal(
                        "project_routing",
                        "The local repository root is unverified",
                    )
                })?;
                match admit_relative_read(root, authority, &relative) {
                    Ok(path) => {
                        if selected.is_some() {
                            return Err(conflict());
                        }
                        home_used = true;
                        *raw = path;
                        return Ok(());
                    }
                    Err(error) if admission.is_some() && error.kind == "nested_checkout" => {}
                    Err(error) => return Err(error),
                }
            }
            let ephemeral = admission.ok_or_else(|| {
                CodeBackendError::refusal(
                    "project_routing",
                    "The absolute path is outside the selected repository",
                )
            })?;
            if home_used {
                return Err(conflict());
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(CodeBackendError::refusal(
                    "timeout",
                    "The local read deadline expired",
                ));
            }
            let binding = discover_read_checkout(path)?;
            let root = binding.canonical_root.clone();
            if selected
                .as_ref()
                .is_some_and(|backend| backend.repo_root.as_deref() != Some(&root))
            {
                return Err(conflict());
            }
            let relative = relative_to_checkout(path, &root).ok_or_else(|| {
                CodeBackendError::refusal(
                    "invalid_path",
                    "The path does not match the admitted checkout",
                )
            })?;
            let request_authority = project_source_authority(&root);
            request_authority
                .verify_physical_root_anchor()
                .map_err(|_| checkout_root_changed_refusal())?;
            *raw = admit_relative_read(&root, &request_authority, &relative)?;
            let existing_script_backend = self.read_backends.lock().get(&root).cloned();
            let backend = if let Some(backend) = existing_script_backend {
                let authority = backend
                    .source_authority
                    .as_deref()
                    .ok_or_else(checkout_root_changed_refusal)?;
                if authority.admission_root() != request_authority.admission_root()
                    || authority.verify_physical_root_anchor().is_err()
                {
                    return Err(checkout_root_changed_refusal());
                }
                backend
            } else {
                let backend = if let Some(cache) = &self.shared_read_checkouts {
                    let wait_budget = self
                        .checkout_open_wait
                        .unwrap_or(super::DEFAULT_MAX_FEED_DURATION);
                    let budget_deadline = Instant::now() + wait_budget;
                    let wait_deadline = Some(deadline.map_or(budget_deadline, |script_deadline| {
                        script_deadline.min(budget_deadline)
                    }));
                    let acquisition = cache.acquire(
                        &root,
                        &binding,
                        ephemeral,
                        Arc::clone(&request_authority),
                        wait_deadline,
                        self.request_cancelled.as_deref(),
                    )?;
                    let loaded = acquisition.loaded;
                    let checkout = acquisition.checkout;
                    if checkout.root_identity != request_authority.admission_root()
                        || request_authority.verify_physical_root_anchor().is_err()
                    {
                        return Err(checkout_root_changed_refusal());
                    }
                    *raw = admit_relative_read(&root, &request_authority, &relative)?;
                    let mut cached =
                        checkout.to_local_backend(Arc::clone(&request_authority), ephemeral);
                    cached.shared_checkout_refresh = Some(SharedCheckoutRefresh {
                        cache: Arc::clone(cache),
                        root: root.clone(),
                        binding: binding.clone(),
                        ephemeral,
                        fresh_load: AtomicBool::new(loaded),
                    });
                    Arc::new(cached)
                } else {
                    let backend =
                        Self::open(&root, ephemeral).map_err(|_| checkout_open_refusal())?;
                    let opened_authority = backend
                        .source_authority
                        .clone()
                        .ok_or_else(checkout_open_refusal)?;
                    if opened_authority.admission_root() != request_authority.admission_root()
                        || opened_authority.verify_physical_root_anchor().is_err()
                    {
                        return Err(checkout_root_changed_refusal());
                    }
                    *raw = admit_relative_read(&root, &request_authority, &relative)?;
                    Arc::new(backend.with_source_authority(Some(request_authority)))
                };
                self.read_backends.lock().insert(root, Arc::clone(&backend));
                backend
            };
            selected = Some(backend);
            Ok(())
        })?;
        Ok(selected)
    }

    fn execute_local_read(
        &self,
        op: CodeReadOp,
        mut kwargs: Map<String, Value>,
        already_listed: &BTreeSet<String>,
        deadline: Option<Instant>,
    ) -> Result<CodeReadResult, CodeBackendError> {
        let routed = self.route_local_paths(op, &mut kwargs, deadline)?;
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(CodeBackendError::refusal(
                "timeout",
                "The local read deadline expired",
            ));
        }
        let backend = routed.as_deref().unwrap_or(self);
        let fresh_load = backend
            .shared_checkout_refresh
            .as_ref()
            .is_some_and(|refresh| refresh.fresh_load.swap(false, Ordering::AcqRel));
        let retry_kwargs = kwargs.clone();
        let stale = Cell::new(false);
        let result = read_noting_pending(&backend.index, || {
            let (generation, source_set) = backend.snapshot_pair()?;
            execute_op_on_generation_until(
                op,
                kwargs,
                already_listed,
                &generation,
                &source_set,
                backend.repo_root.as_deref(),
                &backend.project_name,
                &|path| backend.bump_commitment_frecency(path),
                deadline,
                backend.source_authority.as_deref(),
                Some(&backend.index),
                Some(&stale),
            )
        });
        if !stale.get() {
            return result;
        }
        let Some(refresh) = backend.shared_checkout_refresh.as_ref() else {
            return result;
        };
        if fresh_load {
            refresh
                .cache
                .mark_unverified(&refresh.root, refresh.ephemeral);
            return result;
        }
        let authority = backend.source_authority.clone().ok_or_else(|| {
            CodeBackendError::refusal(
                "source_unconfirmed",
                "The local repository root is unverified",
            )
        })?;
        let wait_budget = backend
            .checkout_open_wait
            .unwrap_or(super::DEFAULT_MAX_FEED_DURATION);
        let budget_deadline = Instant::now() + wait_budget;
        let wait_deadline = Some(deadline.map_or(budget_deadline, |script_deadline| {
            script_deadline.min(budget_deadline)
        }));
        let checkout = refresh.cache.refresh_after_answer_mismatch(
            &refresh.root,
            &refresh.binding,
            refresh.ephemeral,
            Arc::clone(&authority),
            wait_deadline,
            backend.request_cancelled.as_deref(),
        )?;
        if checkout.root_identity != authority.admission_root()
            || authority.verify_physical_root_anchor().is_err()
        {
            return Err(checkout_root_changed_refusal());
        }
        backend.invalidate_cached_generation();
        let retry_stale = Cell::new(false);
        let retried = read_noting_pending(&checkout.index, || {
            let source_set = checkout.index.published_source_set();
            let generation = source_set.current_generation();
            execute_op_on_generation_until(
                op,
                retry_kwargs,
                already_listed,
                &generation,
                &source_set,
                backend.repo_root.as_deref(),
                &backend.project_name,
                &|path| backend.bump_commitment_frecency(path),
                deadline,
                backend.source_authority.as_deref(),
                Some(&checkout.index),
                Some(&retry_stale),
            )
        })?;
        if retry_stale.get() {
            refresh
                .cache
                .mark_unverified(&refresh.root, refresh.ephemeral);
        }
        Ok(retried)
    }

    fn bump_commitment_frecency(&self, path: &str) {
        if let Some(root) = &self.repo_root {
            let scoped_state_dir = self
                .project_binding
                .as_ref()
                .map(|binding| binding.lock().state_dir.clone());
            let state_dir = scoped_state_dir.as_ref().unwrap_or(&self.project_state_dir);
            crate::live_index::frecency::bump(root, state_dir.as_ref(), &[PathBuf::from(path)]);
        }
    }
}

impl CodeReadBackend for LocalCodeBackend {
    fn execute_op(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
    ) -> Result<Value, CodeBackendError> {
        self.execute_op_with_completeness(op, kwargs, &BTreeSet::new())
            .map(|result| result.value)
    }

    fn execute_op_with_completeness(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
        already_listed: &BTreeSet<String>,
    ) -> Result<CodeReadResult, CodeBackendError> {
        self.execute_local_read(op, kwargs, already_listed, None)
    }

    fn execute_op_with_deadline(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
        already_listed: &BTreeSet<String>,
        deadline: Instant,
    ) -> Result<CodeReadResult, CodeBackendError> {
        self.execute_local_read(op, kwargs, already_listed, Some(deadline))
    }

    fn invalidate_cached_generation(&self) {
        self.pinned_snapshot.lock().take();
        self.read_backends.lock().clear();
    }
}

/// Samples the catching-up note before `read` loads its generation, so an
/// answer or refusal built on that generation keeps it.
pub(crate) fn read_noting_pending(
    shared: &SharedIndex,
    read: impl FnOnce() -> Result<CodeReadResult, CodeBackendError>,
) -> Result<CodeReadResult, CodeBackendError> {
    let note = shared.pending_note();
    let mut result = read();
    match &mut result {
        Ok(answer) => answer.notes.extend(note),
        Err(error) => error.notes.extend(note),
    }
    result
}

/// Evaluates one `CodeReadOp` against an immutable [`PublishedGeneration`].
///
/// Shared by `LocalCodeBackend`, the daemon `/code-query` handler, and local MCP
/// `SYMFORGE_SURFACE=code` so warm-daemon and local-fallback modes produce
/// byte-identical structured JSON.
#[allow(clippy::too_many_arguments)]
pub fn execute_op_on_generation(
    op: CodeReadOp,
    kwargs: Map<String, Value>,
    already_listed: &BTreeSet<String>,
    generation: &Arc<PublishedGeneration>,
    source_set: &Arc<PublishedSourceSet>,
    repo_root: Option<&Path>,
    project_name: &str,
    on_commitment_read: &dyn Fn(&str),
) -> Result<CodeReadResult, CodeBackendError> {
    execute_op_on_generation_until(
        op,
        kwargs,
        already_listed,
        generation,
        source_set,
        repo_root,
        project_name,
        on_commitment_read,
        None,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_op_on_generation_until(
    op: CodeReadOp,
    kwargs: Map<String, Value>,
    already_listed: &BTreeSet<String>,
    generation: &Arc<PublishedGeneration>,
    source_set: &Arc<PublishedSourceSet>,
    repo_root: Option<&Path>,
    project_name: &str,
    on_commitment_read: &dyn Fn(&str),
    deadline: Option<Instant>,
    authority: Option<&ProjectSourceAuthority>,
    index: Option<&SharedIndex>,
    answer_stale: Option<&Cell<bool>>,
) -> Result<CodeReadResult, CodeBackendError> {
    let mut completeness = CodeReadCompleteness::default();
    let mut withheld = Vec::new();
    let mut notes = Vec::new();
    let mut receipt = SourceReceipt::for_publication(repo_root, project_name, generation);
    let scope = receipt.project().map(|project| project.project_id.as_str());
    let already_listed = already_listed
        .iter()
        .filter_map(|path| match path.split_once('\0') {
            Some((project_id, path)) => (Some(project_id) == scope).then_some(path.to_owned()),
            None => Some(path.to_owned()),
        })
        .collect();
    let exact = is_exact_read(op);
    let paths = RefCell::new(BTreeSet::new());
    let disk_read = Cell::new(false);
    let max_tokens = kwargs.get("max_tokens").and_then(Value::as_u64);
    let historical = matches!(
        op,
        CodeReadOp::WhatChanged | CodeReadOp::DiffSymbols | CodeReadOp::DetectImpact
    ) || (op == CodeReadOp::SearchKnowledge
        && kwargs
            .get("source_scope")
            .and_then(Value::as_str)
            .is_some_and(|scope| scope != "current"));
    let value = execute_value_on_generation(
        op,
        kwargs,
        &already_listed,
        generation,
        source_set,
        repo_root,
        project_name,
        &|path| {
            if exact {
                paths.borrow_mut().insert(path.to_owned());
            }
            on_commitment_read(path);
        },
        &mut completeness,
        &mut withheld,
        &mut notes,
        deadline,
        authority,
        &disk_read,
    );
    let mut value = match value {
        Ok(value) => value,
        Err(mut error) => {
            for meta in std::mem::take(&mut withheld) {
                if !error.withheld.contains(&meta) {
                    error.withheld.push(meta);
                }
            }
            error.notes = std::mem::take(&mut notes);
            error.receipt = Some(receipt);
            return Err(error);
        }
    };
    let paths = paths.into_inner();
    if let SourceReceipt::Project { project } = &mut receipt
        && !paths.is_empty()
    {
        let scope = if disk_read.get() {
            "disk_file"
        } else {
            "target_files"
        };
        let current = if disk_read.get() {
            true
        } else {
            let status = confirm_pinned_paths_status(
                generation,
                authority,
                paths.iter().map(String::as_str),
                deadline,
            );
            if status == PinnedBytesStatus::Mismatch
                && let Some(stale) = answer_stale
            {
                stale.set(true);
            }
            status == PinnedBytesStatus::Confirmed
        };
        project.freshness = Some(AnswerFreshness {
            state: if current {
                AnswerFreshnessState::Current
            } else {
                AnswerFreshnessState::Unconfirmed
            },
            scope: scope.to_owned(),
            reason: (!current).then(|| "target_bytes_unconfirmed".to_owned()),
        });
        if !current {
            let caveat =
                "Target file freshness could not be confirmed against the pinned publication.";
            let field = match op {
                CodeReadOp::FileContent => Some("content"),
                CodeReadOp::FileContext => Some("rendered"),
                _ => None,
            };
            if let Some(text) = field.and_then(|field| value.get_mut(field))
                && let Value::String(body) = text
            {
                *body = crate::index_lifecycle::guidance::freshen::close_targeted_read(
                    std::mem::take(body),
                    &[caveat.to_owned()],
                    max_tokens,
                );
            } else {
                notes.push(caveat.to_owned());
            }
        }
    } else if let SourceReceipt::Project { project } = &mut receipt
        && is_search_read(op)
    {
        let rows = value.as_array().map(Vec::as_slice).unwrap_or_default();
        let claim = Claim::whole_if(rows.is_empty() || completeness.is_empty());
        project.freshness = Some(match claim {
            Claim::Whole => AnswerFreshness {
                state: AnswerFreshnessState::SnapshotOnly,
                scope: "query_scope".to_owned(),
                reason: Some(
                    if index.is_some_and(|shared| observed_publication(shared).is_none()) {
                        "working_tree_observations_lost"
                    } else {
                        "working_tree_scope_unchecked"
                    }
                    .to_owned(),
                ),
            },
            Claim::Rows => {
                let paths: Option<BTreeSet<&str>> =
                    rows.iter().map(|row| row.get("path")?.as_str()).collect();
                let confirmed = paths.is_some_and(|paths| {
                    let status =
                        confirm_pinned_paths_status(generation, authority, paths, deadline);
                    if status == PinnedBytesStatus::Mismatch
                        && let Some(stale) = answer_stale
                    {
                        stale.set(true);
                    }
                    status == PinnedBytesStatus::Confirmed
                });
                AnswerFreshness {
                    state: if confirmed {
                        AnswerFreshnessState::Current
                    } else {
                        AnswerFreshnessState::Unconfirmed
                    },
                    scope: "result_rows".to_owned(),
                    reason: (!confirmed).then(|| "result_bytes_unconfirmed".to_owned()),
                }
            }
        });
    } else if let SourceReceipt::Project { project } = &mut receipt
        && historical
        && let Some(freshness) = project.freshness.as_mut()
    {
        freshness.scope = "selected_sources".to_owned();
        freshness.reason = Some("historical_or_mixed_sources".to_owned());
    }
    Ok(CodeReadResult {
        value,
        completeness,
        withheld,
        notes,
        receipt,
    })
}

pub(crate) fn is_search_read(op: CodeReadOp) -> bool {
    matches!(
        op,
        CodeReadOp::SearchText
            | CodeReadOp::SearchSymbols
            | CodeReadOp::SearchFiles
            | CodeReadOp::FindReferences
            | CodeReadOp::FindDependents
    )
}

pub(crate) fn is_exact_read(op: CodeReadOp) -> bool {
    matches!(
        op,
        CodeReadOp::FileContent
            | CodeReadOp::GetSymbol
            | CodeReadOp::FileContext
            | CodeReadOp::SymbolContext
            | CodeReadOp::InspectMatch
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinnedBytesStatus {
    Confirmed,
    Mismatch,
    Unavailable,
}

pub(crate) fn confirm_pinned_paths<'a>(
    generation: &PublishedGeneration,
    authority: Option<&ProjectSourceAuthority>,
    paths: impl IntoIterator<Item = &'a str>,
    deadline: Option<Instant>,
) -> bool {
    matches!(
        confirm_pinned_paths_status(generation, authority, paths, deadline),
        PinnedBytesStatus::Confirmed
    )
}

fn confirm_pinned_paths_status<'a>(
    generation: &PublishedGeneration,
    authority: Option<&ProjectSourceAuthority>,
    paths: impl IntoIterator<Item = &'a str>,
    deadline: Option<Instant>,
) -> PinnedBytesStatus {
    use crate::index_lifecycle::guidance::freshen::ANSWER_CHECK_FILE_BOUND;
    let Some(authority) = authority else {
        return PinnedBytesStatus::Unavailable;
    };
    let mut total_bytes_left = crate::domain::index::HARD_SKIP_BYTES as usize;
    let mut compared = 0;
    for path in paths {
        let Some(file) = generation.live.get_file(path) else {
            return PinnedBytesStatus::Unavailable;
        };
        let len = file.content.len();
        if compared == ANSWER_CHECK_FILE_BOUND || len > total_bytes_left {
            return PinnedBytesStatus::Unavailable;
        }
        match observe_exact_bytes(authority, path, len, deadline) {
            Ok(Some(bytes)) if crate::hash::digest_hex(&bytes) == file.content_hash => {}
            Ok(Some(_)) | Ok(None) => return PinnedBytesStatus::Mismatch,
            Err(_) => return PinnedBytesStatus::Unavailable,
        }
        total_bytes_left -= len;
        compared += 1;
    }
    if compared > 0 && authority.verify_physical_root_anchor().is_ok() {
        PinnedBytesStatus::Confirmed
    } else {
        PinnedBytesStatus::Unavailable
    }
}

fn observe_exact_bytes(
    authority: &ProjectSourceAuthority,
    path: &str,
    byte_limit: usize,
    deadline: Option<Instant>,
) -> Result<Option<Vec<u8>>, CodeBackendError> {
    let timeout = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
    let timeout_error = || CodeBackendError::refusal("timeout", "Exact file observation timed out");
    if timeout() {
        return Err(timeout_error());
    }
    let byte_limit = byte_limit.min(crate::domain::index::HARD_SKIP_BYTES as usize);
    let observation = authority
        .with_source_anchor_read(|lease| {
            crate::index_lifecycle::physical_root::observe_stable_regular_beneath(
                lease,
                Path::new(path),
                byte_limit,
            )
        })
        .and_then(|observation| {
            authority.verify_physical_root_anchor()?;
            Ok(observation)
        })
        .map_err(|_| {
            CodeBackendError::refusal(
                "source_unconfirmed",
                "Could not safely observe the file beneath the admitted repository root",
            )
        })?;
    if timeout() {
        return Err(timeout_error());
    }
    Ok(observation.and_then(|file| file.bytes))
}

#[allow(clippy::too_many_arguments)]
fn execute_value_on_generation(
    op: CodeReadOp,
    mut kwargs: Map<String, Value>,
    already_listed: &BTreeSet<String>,
    generation: &Arc<PublishedGeneration>,
    source_set: &Arc<PublishedSourceSet>,
    repo_root: Option<&Path>,
    project_name: &str,
    on_commitment_read: &dyn Fn(&str),
    completeness: &mut CodeReadCompleteness,
    withheld: &mut Vec<WithheldMeta>,
    notes: &mut Vec<String>,
    deadline: Option<Instant>,
    authority: Option<&ProjectSourceAuthority>,
    disk_read: &Cell<bool>,
) -> Result<Value, CodeBackendError> {
    // Strip optional caller `project` if present after routing.
    kwargs.remove("project");

    match generation.live.index_state() {
        IndexState::Ready => {
            if generation.live.file_count() == 0 {
                notes.push(format!("{NO_FILES_INDEXED}."));
            }
        }
        IndexState::Loading => {
            return Err(CodeBackendError::refusal(
                "index_loading",
                "index is still loading; retry shortly",
            ));
        }
        IndexState::Empty => {
            return Err(CodeBackendError::refusal(
                "index_empty",
                match generation.live.local_empty_reason() {
                    Some(reason) if reason == crate::cli::entry::NO_SAFE_ROOT_REASON => format!(
                        "{reason}. To set a default for future sessions, set SYMFORGE_WORKSPACE_ROOT to the project path in this client's MCP config. It applies to every session that uses that config."
                    ),
                    Some(reason) => format!("the index is empty: {reason}"),
                    None => "the index holds no files".to_owned(),
                },
            ));
        }
        IndexState::CircuitBreakerTripped { summary } => {
            return Err(CodeBackendError::refusal(
                "index_degraded",
                format!("index degraded: {summary}"),
            ));
        }
    }

    for param in op.descriptor().params {
        if param.py_type.starts_with("list[dict]")
            && let Some(lone) = kwargs.get_mut(param.name).filter(|v| v.is_object())
        {
            *lone = Value::Array(vec![lone.take()]);
        }
    }
    notes.extend(validate_op_contract(op, &mut kwargs)?);

    match op {
        CodeReadOp::SearchSymbols => {
            let input: crate::protocol::tools::SearchSymbolsInput =
                decode_op_args(op, kwargs, notes)?;
            if let Some(q) = input.query.as_deref()
                && crate::knowledge::guard_query(q).is_err()
            {
                return Err(CodeBackendError::refusal(
                    "policy_withheld",
                    "sensitive query rejected by repository safety policy",
                ));
            }
            let refused = search_refusal_predicate(generation);
            let exec =
                crate::index_lifecycle::guidance::search::execute_symbol_search_for_code_mode(
                    &generation.live,
                    &input,
                    &refused,
                )
                .map_err(CodeBackendError::invalid_args)?;

            completeness.omitted_rows = exec.result.overflow_count;
            completeness.unparsed_files = exec.result.unparsed_files;
            completeness.omitted_rows_inexact = exec.result.unparsed_files != 0;
            let withheld_paths = crate::live_index::search::code_mode_withheld_in_scope(
                &generation.live,
                &crate::live_index::search::TextSearchOptions {
                    path_scope: exec.options.path_scope,
                    search_scope: exec.options.search_scope,
                    noise_policy: exec.options.noise_policy,
                    include_personal_tooling: exec.options.include_personal_tooling,
                    language_filter: exec.options.language_filter,
                    ..Default::default()
                },
                code_mode_withheld(generation),
                false,
            )
            .map_err(|err| CodeBackendError::invalid_args(format!("{err:?}")))?;
            note_withheld(completeness, already_listed, generation, withheld_paths);
            let mut out = Vec::with_capacity(exec.result.hits.len());
            for hit in &exec.result.hits {
                let tier = match hit.tier {
                    crate::live_index::search::SymbolMatchTier::Exact => "exact",
                    crate::live_index::search::SymbolMatchTier::Prefix => "prefix",
                    crate::live_index::search::SymbolMatchTier::Substring => "substring",
                };
                let end_line = generation
                    .live
                    .get_file(&hit.path)
                    .and_then(|f| {
                        f.symbols.iter().find(|s| {
                            s.name == hit.name && s.line_range.0.saturating_add(1) == hit.line
                        })
                    })
                    .map_or(hit.line, |s| s.line_range.1.saturating_add(1));
                out.push(json!({
                    "path": hit.path,
                    "name": hit.name,
                    "kind": hit.kind,
                    "start_line": hit.line,
                    "end_line": end_line,
                    "tier": tier,
                }));
            }
            Ok(Value::Array(out))
        }

        CodeReadOp::GetSymbol => {
            let (input, dropped): (crate::protocol::tools::GetSymbolInput, _) =
                decode_op_args_and_drops(op, kwargs, notes)?;
            if input.name.trim().is_empty()
                && input.targets.as_ref().is_none_or(Vec::is_empty)
                && let Some((name, reason)) = dropped.iter().find(|(name, _)| *name == "targets")
            {
                return Err(CodeBackendError::invalid_args(format!(
                    "\"{name}\" could not be read: {reason}. Signature: {}",
                    op.signature_one_liner()
                )));
            }
            notes.extend(dropped_notes(dropped));
            let mut owned_note: Option<DefinitionsNote> = None;
            let mut listed_targets = input.targets.filter(|list| !list.is_empty());
            let cap = crate::index_lifecycle::guidance::read_contract::MAX_SYMBOL_TARGETS;
            if let Some(list) = listed_targets.as_mut()
                && list.len() > cap
            {
                notes.push(format!(
                    "\"targets\" has {} entries, above its maximum of {cap}; the first {cap} were served.",
                    list.len()
                ));
                list.truncate(cap);
            }
            let targets: Vec<crate::protocol::tools::SymbolTarget> = if let Some(list) =
                listed_targets
            {
                list
            } else {
                if input.name.trim().is_empty() {
                    return Err(CodeBackendError::invalid_args(
                        "get_symbol requires `name` (with optional `path`) or `targets=[...]`",
                    ));
                }
                if input.path.trim().is_empty() {
                    let definitions = ranked_definitions(
                        &generation.live,
                        &input.name,
                        input.kind.as_deref(),
                        input.symbol_line,
                    );
                    if definitions.is_empty() {
                        let withheld: std::collections::HashSet<String> =
                            code_mode_withheld(generation)
                                .manifest
                                .iter()
                                .filter_map(|&index| generation.live.manifest_entries.get(index))
                                .filter_map(|entry| {
                                    let path = entry.path.normalized_utf8.as_deref()?;
                                    crate::domain::IndexTargets::for_path(
                                        path,
                                        entry.language.as_ref(),
                                    )
                                    .includes_code()
                                    .then(|| path.to_owned())
                                })
                                .collect();
                        let near = near_symbols(generation, &input.name);
                        let refusal = if withheld.is_empty() {
                            if !near.is_empty() {
                                notes.push(with_near(
                                    format!(
                                        "\"{}\"{} not found",
                                        input.name,
                                        filter_suffix(input.kind.as_deref(), input.symbol_line)
                                    ),
                                    &near,
                                ));
                            }
                            "not_found"
                        } else {
                            note_withheld(
                                completeness,
                                already_listed,
                                generation,
                                withheld.iter().map(String::as_str),
                            );
                            notes.push(with_near(
                                "No indexed definition was found. Withheld code files could contain one, so this lookup is incomplete".to_owned(),
                                &near,
                            ));
                            "incomplete"
                        };
                        return Ok(json!([{
                            "path": "",
                            "name": input.name,
                            "kind": input.kind.unwrap_or_default(),
                            "start_line": 0,
                            "end_line": 0,
                            "source": Value::Null,
                            "refusal": refusal,
                            "withheld_reason": Value::Null,
                        }]));
                    }
                    if definitions.len() > 1 {
                        let first = &definitions[0].0;
                        let single_file =
                            definitions.iter().all(|(path, _)| path == first).then(|| {
                                let one_line = definitions
                                    .iter()
                                    .all(|(_, line)| *line == definitions[0].1);
                                (first.clone(), one_line)
                            });
                        owned_note = Some((input.name.clone(), definitions.len(), single_file));
                    }
                    let mut locations = definitions;
                    locations.dedup();
                    readable_first(
                        locations,
                        SHOWN_DEFINITIONS,
                        search_refusal_predicate(generation),
                    )
                    .into_iter()
                    .map(|(path, line)| crate::protocol::tools::SymbolTarget {
                        path,
                        name: Some(input.name.clone()),
                        kind: input.kind.clone(),
                        symbol_line: Some(line),
                        start_byte: None,
                        end_byte: None,
                    })
                    .collect()
                } else {
                    vec![crate::protocol::tools::SymbolTarget {
                        path: crate::index_lifecycle::guidance::read_gate::normalize_requested_path(
                            &input.path,
                        ),
                        name: Some(input.name),
                        kind: input.kind,
                        symbol_line: input.symbol_line,
                        start_byte: None,
                        end_byte: None,
                    }]
                }
            };

            let max_bytes = input
                .max_tokens
                .filter(|t| *t > 0)
                .map(|t| (t as usize).saturating_mul(4));
            let source_row = |path: &str,
                              name: &str,
                              kind: &str,
                              symbol_line: Option<u32>,
                              file: &crate::live_index::IndexedFile,
                              (start, end): (usize, usize)| {
                let content = file.content.as_slice();
                let start = start.min(content.len());
                let end = end.clamp(start, content.len());
                let mut source = String::from_utf8_lossy(&content[start..end]).into_owned();
                let truncated = if let Some(max_bytes) = max_bytes.filter(|&n| n < source.len()) {
                    source.truncate(source.floor_char_boundary(max_bytes));
                    true
                } else {
                    false
                };
                let (start_line, end_line) =
                    crate::index_lifecycle::guidance::symbol_read::displayed_line_range(
                        content,
                        start,
                        source.as_bytes(),
                    );
                let mut row = json!({
                    "path": path,
                    "name": name,
                    "kind": kind,
                    "start_line": start_line,
                    "end_line": end_line,
                    "source": source,
                    "refusal": Value::Null,
                    "withheld_reason": Value::Null,
                });
                if let Some(symbol_line) = symbol_line {
                    row["symbol_line"] = json!(symbol_line);
                }
                if truncated {
                    row["truncated"] = json!(true);
                }
                if let Some(note) = crate::knowledge::masking::masked_values_header(
                    path,
                    content,
                    file.masks(),
                    Some((
                        u32::try_from(start_line).unwrap_or(u32::MAX),
                        u32::try_from(end_line).unwrap_or(u32::MAX),
                    )),
                ) {
                    row["masked_secrets"] = json!(note);
                }
                on_commitment_read(path);
                row
            };

            let mut results = Vec::with_capacity(targets.len());
            let mut unselected: Vec<String> = Vec::new();
            let mut withheld_targets = BTreeSet::new();
            let mut near_lookups = 0;
            for (index, target) in targets.into_iter().enumerate() {
                let norm_path =
                    crate::index_lifecycle::guidance::read_gate::normalize_requested_path(
                        &target.path,
                    );
                if let Some(refusal) = direct_read_refusal(&generation.live, &norm_path) {
                    for meta in refusal.withheld {
                        if !withheld.contains(&meta) {
                            withheld.push(meta);
                        }
                    }
                    results.push(json!({
                        "path": norm_path,
                        "name": target.name.unwrap_or_default(),
                        "kind": target.kind.unwrap_or_default(),
                        "start_line": 0,
                        "end_line": 0,
                        "source": Value::Null,
                        "refusal": "policy_withheld",
                        "withheld_reason": refusal.message,
                    }));
                    continue;
                }
                let Some(file) = generation.live.get_file(&norm_path) else {
                    if let Some(metadata) = crate::live_index::search::withheld_catalog_entries(
                        &generation.live,
                        code_mode_withheld(generation),
                        |path| path == norm_path,
                    )
                    .into_iter()
                    .next()
                    {
                        withheld_targets.insert(norm_path.clone());
                        results.push(json!({
                            "path": norm_path,
                            "name": target.name.unwrap_or_default(),
                            "kind": target.kind.unwrap_or_default(),
                            "start_line": 0,
                            "end_line": 0,
                            "source": Value::Null,
                            "refusal": "policy_withheld",
                            "withheld_reason": metadata.reason.as_str(),
                        }));
                        continue;
                    }
                    if near_lookups < NEAR_MATCHES {
                        near_lookups += 1;
                        let near = near_paths(generation, &norm_path);
                        if !near.is_empty() {
                            notes.push(
                                crate::index_lifecycle::guidance::file_read::not_found_file_with_suggestions(
                                    &norm_path, &near,
                                ),
                            );
                        }
                    }
                    results.push(json!({
                        "path": norm_path,
                        "name": target.name.unwrap_or_default(),
                        "kind": target.kind.unwrap_or_default(),
                        "start_line": 0,
                        "end_line": 0,
                        "source": Value::Null,
                        "refusal": "not_found",
                        "withheld_reason": Value::Null,
                    }));
                    continue;
                };
                if let Some(sym_name) = target.name.as_deref() {
                    match resolve_symbol_selector(
                        file,
                        sym_name,
                        target.kind.as_deref(),
                        target.symbol_line,
                    ) {
                        SymbolSelectorMatch::Selected(_idx, sym) => {
                            let span = sym.display_span(Some(file.language));
                            results.push(source_row(
                                &norm_path,
                                &sym.name,
                                &sym.kind.to_string(),
                                Some(sym.line_range.0 + 1),
                                file,
                                span,
                            ));
                        }
                        SymbolSelectorMatch::NotFound => {
                            if near_lookups < NEAR_MATCHES {
                                near_lookups += 1;
                                let near = near_symbols(generation, sym_name);
                                if !near.is_empty() {
                                    notes.push(with_near(
                                        format!(
                                            "\"{sym_name}\"{} not found in {norm_path}",
                                            filter_suffix(
                                                target.kind.as_deref(),
                                                target.symbol_line
                                            )
                                        ),
                                        &near,
                                    ));
                                }
                            }
                            results.push(json!({
                                "path": norm_path,
                                "name": sym_name,
                                "kind": target.kind.unwrap_or_default(),
                                "start_line": 0,
                                "end_line": 0,
                                "source": Value::Null,
                                "refusal": "not_found",
                                "withheld_reason": Value::Null,
                            }));
                        }
                        SymbolSelectorMatch::Ambiguous(_) => {
                            let candidates = find_candidates_cascade(
                                file,
                                sym_name,
                                target.kind.as_deref(),
                                target.symbol_line,
                            );
                            let total = candidates.len();
                            let one_line = candidates
                                .iter()
                                .all(|(_, sym)| sym.line_range.0 == candidates[0].1.line_range.0);
                            for (_idx, sym) in candidates.into_iter().take(SHOWN_DEFINITIONS) {
                                let span = sym.display_span(Some(file.language));
                                results.push(source_row(
                                    &norm_path,
                                    &sym.name,
                                    &sym.kind.to_string(),
                                    Some(sym.line_range.0 + 1),
                                    file,
                                    span,
                                ));
                            }
                            if owned_note.is_none() {
                                notes.push(definitions_note(
                                    sym_name,
                                    total,
                                    total.min(SHOWN_DEFINITIONS),
                                    Some(&norm_path),
                                    one_line,
                                ));
                            }
                        }
                    }
                } else if let Some(sb) = target.start_byte {
                    let end = target.end_byte.map_or(file.content.len(), |eb| eb as usize);
                    results.push(source_row(
                        &norm_path,
                        "",
                        "slice",
                        None,
                        file,
                        (sb as usize, end),
                    ));
                } else {
                    unselected.push(format!("\"targets.{index}\""));
                    results.push(json!({
                        "path": norm_path,
                        "name": "",
                        "kind": target.kind.unwrap_or_default(),
                        "start_line": 0,
                        "end_line": 0,
                        "source": Value::Null,
                        "refusal": "invalid_request",
                        "withheld_reason": Value::Null,
                    }));
                }
            }
            if let Some((name, total, single_file)) = owned_note {
                let (single_file, one_line) = single_file.unzip();
                let shown = results
                    .iter()
                    .filter(|row| row["source"].is_string())
                    .count();
                notes.push(definitions_note(
                    &name,
                    total,
                    shown,
                    single_file.as_deref(),
                    one_line.unwrap_or(false),
                ));
            }
            if !unselected.is_empty() {
                let (verb, rows) = if unselected.len() == 1 {
                    ("needs", "a refusal row")
                } else {
                    ("need", "refusal rows")
                };
                notes.push(format!(
                    "{} {verb} \"name\" or \"start_byte\"; returned {rows}.",
                    unselected.join(", ")
                ));
            }
            if !withheld_targets.is_empty() {
                note_withheld(
                    completeness,
                    already_listed,
                    generation,
                    withheld_targets.iter().map(String::as_str),
                );
            }
            completeness.truncated_rows = results
                .iter()
                .filter(|row| row.get("truncated") == Some(&Value::Bool(true)))
                .count();
            Ok(Value::Array(results))
        }

        CodeReadOp::FindReferences => {
            let context = take_hit_context(&mut kwargs)?;
            let input: crate::protocol::tools::FindReferencesInput =
                decode_op_args(op, kwargs, notes)?;
            if input.name.trim().is_empty() {
                return Err(needs_argument(op, "name"));
            }
            if crate::knowledge::guard_query(&input.name).is_err() {
                return Err(CodeBackendError::refusal(
                    "policy_withheld",
                    "sensitive query rejected by repository safety policy",
                ));
            }
            let live = &generation.live;
            let refuse = search_refusal_predicate(generation);
            let out_of_scope =
                |path: &str| input.include_tests == Some(false) && live.file_path_is_test(path);
            if input.mode.as_deref() == Some("implementations") {
                let cap = input.limit.unwrap_or(200).clamp(1, 500) as usize;
                let impls = generation
                    .live
                    .capture_implementations_view(&input.name, input.direction.as_deref());
                let mut refused =
                    withheld_reference_corpus(live, code_mode_withheld(generation), None, None);
                refused.retain(|path| !out_of_scope(path));
                let mut entries = impls.entries;
                entries.retain(|entry| {
                    if out_of_scope(&entry.file_path) {
                        return false;
                    }
                    let admitted = !refuse(&entry.file_path);
                    if !admitted {
                        refused.insert(entry.file_path.clone());
                    }
                    admitted
                });
                note_withheld(
                    completeness,
                    already_listed,
                    generation,
                    refused.iter().map(String::as_str),
                );
                completeness.omitted_rows = entries.len().saturating_sub(cap);
                let rows: Vec<Value> = entries
                    .into_iter()
                    .take(cap)
                    .map(|entry| {
                        let enc_line = generation.live.get_file(&entry.file_path).and_then(|f| {
                            f.symbols
                                .iter()
                                .find(|s| s.name == entry.implementor)
                                .map(|s| s.line_range.0.saturating_add(1))
                        });
                        json!({
                            "path": entry.file_path,
                            "line": entry.line,
                            "text": format!("impl {} for {}", entry.trait_name, entry.implementor),
                            "enclosing_symbol": entry.implementor,
                            "enclosing_line": enc_line,
                            "caller_kind": "impl",
                        })
                    })
                    .collect();
                return Ok(Value::Array(rows));
            }

            let limits = crate::index_lifecycle::guidance::reference_read::OutputLimits::new(
                input.limit.unwrap_or(20),
                input.max_per_file.unwrap_or(10),
            );
            let kind = crate::live_index::disambiguation::parse_reference_kind_filter(
                input.kind.as_deref(),
            );
            let target = input
                .path
                .as_deref()
                .map(crate::index_lifecycle::guidance::read_gate::normalize_requested_path);
            let refs = if let Some(path) = target.as_deref() {
                if refuse(path) {
                    return Err(CodeBackendError::refusal(
                        "policy_withheld",
                        "target excluded by repository safety policy",
                    ));
                }
                let mut refs = live
                    .find_exact_references_for_symbol(
                        path,
                        &input.name,
                        input.symbol_kind.as_deref(),
                        input.symbol_line,
                        kind,
                    )
                    .map_err(CodeBackendError::invalid_args)?;
                let unproven = live.split_unproven_uses(
                    path,
                    &input.name,
                    input.symbol_kind.as_deref(),
                    input.symbol_line,
                    kind,
                    &mut refs,
                );
                let readable = |path: &str| !out_of_scope(path) && !refuse(path);
                let uses: Vec<_> = unproven
                    .uses
                    .iter()
                    .filter(|(path, _)| readable(path))
                    .map(|(path, reference)| ((*path).to_owned(), reference.line_range.0 + 1))
                    .collect();
                let unlinked = unproven
                    .unlinked
                    .iter()
                    .filter(|(path, _)| readable(path))
                    .count();
                // The runner cuts long notes, so each stands alone and names few sites.
                notes.extend(
                    crate::index_lifecycle::guidance::reference_read::unproven_notes(
                        &uses,
                        unlinked,
                        &input.name,
                        2,
                    )
                    .into_iter()
                    .map(|note| format!("partial; {note}")),
                );
                refs
            } else {
                live.find_references_for_name(&input.name, kind, false)
            };
            let mut by_file = std::collections::HashMap::<String, Vec<_>>::new();
            for reference in refs {
                by_file
                    .entry(reference.0.to_owned())
                    .or_default()
                    .push(reference);
            }
            let target_lang = target
                .as_deref()
                .and_then(|p| live.get_file(p))
                .map(|f| f.language);
            let mut withheld =
                withheld_reference_corpus(live, code_mode_withheld(generation), target_lang, None);
            withheld.retain(|path| !out_of_scope(path));
            let mut selected = Vec::new();
            let mut shown_files = 0;
            for path in
                live.order_find_references_file_paths_fair(by_file.keys().cloned().collect())
            {
                let mut refs = by_file.remove(&path).expect("ordered reference path");
                if out_of_scope(&path) {
                    continue;
                }
                if refuse(&path) {
                    withheld.insert(path);
                    continue;
                }
                let keep = if shown_files < limits.max_files {
                    shown_files += 1;
                    refs.len().min(limits.max_per_file)
                } else {
                    0
                };
                completeness.omitted_rows += refs.len() - keep;
                refs.sort_by_key(|(_, r)| (r.line_range.0, r.byte_range.0));
                selected.extend(refs.into_iter().take(keep));
            }
            note_withheld(
                completeness,
                already_listed,
                generation,
                withheld.iter().map(String::as_str),
            );
            let view = live.build_find_references_view(
                &selected,
                limits.total_hits,
                &input.name,
                context.max(crate::live_index::query::REFERENCE_CONTEXT_LINES),
            );
            let mut out = Vec::new();
            for file in view.files {
                let idx_file = generation.live.get_file(&file.file_path);
                for hit in file.hits {
                    if let Some(ref_line) = hit.context_lines.iter().find(|l| l.is_reference_line) {
                        let (enc_name, enc_kind, enc_line) = idx_file
                            .and_then(|f| {
                                let zb = ref_line.line_number.saturating_sub(1);
                                crate::domain::find_enclosing_symbol(&f.symbols, zb)
                                    .and_then(|i| f.symbols.get(i as usize))
                            })
                            .map(|s| {
                                (
                                    Some(s.name.clone()),
                                    Some(s.kind.to_string()),
                                    Some(s.line_range.0.saturating_add(1)),
                                )
                            })
                            .unwrap_or((None, None, None));
                        let mut row = json!({
                            "path": file.file_path,
                            "line": ref_line.line_number,
                            "text": ref_line.text,
                            "enclosing_symbol": enc_name,
                            "enclosing_line": enc_line,
                            "caller_kind": enc_kind,
                        });
                        let mut window = (ref_line.line_number, ref_line.line_number);
                        if context > 0 {
                            row["context"] = Value::String(numbered_window(
                                hit.context_lines
                                    .iter()
                                    .map(|l| (l.line_number as usize, l.text.as_str())),
                            ));
                            for line in &hit.context_lines {
                                window.0 = window.0.min(line.line_number);
                                window.1 = window.1.max(line.line_number);
                            }
                        }
                        attach_masked_note(&mut row, live, &file.file_path, window);
                        out.push(row);
                    }
                }
            }
            Ok(Value::Array(out))
        }

        CodeReadOp::FindDependents => {
            let input: crate::protocol::tools::FindDependentsInput =
                decode_op_args(op, kwargs, notes)?;
            let norm_path =
                crate::index_lifecycle::guidance::read_gate::normalize_requested_path(&input.path);
            if let Some(refusal) = direct_read_refusal(&generation.live, &norm_path) {
                return Err(refusal);
            }
            let max_files = input.limit.unwrap_or(20).clamp(1, 100) as usize;
            let max_per_file = input.max_per_file.unwrap_or(10).clamp(1, 50) as usize;
            let live = &generation.live;
            let Some(target_file) = live.get_file(&norm_path) else {
                if live.capture_file_disposition(&norm_path).is_some() {
                    completeness.withheld_files = 1;
                    return Ok(Value::Array(Vec::new()));
                }
                return Err(file_not_found(generation, &norm_path));
            };
            let refuse = search_refusal_predicate(generation);
            let mut withheld = withheld_reference_corpus(
                live,
                code_mode_withheld(generation),
                Some(target_file.language),
                Some(&norm_path),
            );
            let view = live.capture_find_dependents_view(&norm_path);
            let mut out = Vec::new();
            let mut shown_files = 0;
            let name = input.name.as_deref().filter(|name| !name.is_empty());
            for file in view.files {
                let mut lines = file.lines;
                lines.retain(|line| name.is_none_or(|name| line.name == name));
                if lines.is_empty() {
                    continue;
                }
                if refuse(&file.file_path)
                    || generation
                        .live
                        .get_file(&file.file_path)
                        .is_some_and(|dep_file| {
                            check_bytes_admission(&file.file_path, &dep_file.content).is_some()
                        })
                {
                    withheld.insert(file.file_path);
                    continue;
                }
                let keep = if shown_files < max_files {
                    shown_files += 1;
                    lines.len().min(max_per_file)
                } else {
                    0
                };
                completeness.omitted_rows += lines.len() - keep;
                for line in lines.into_iter().take(keep) {
                    let mut row = json!({
                        "path": file.file_path,
                        "line": line.line_number,
                        "kind": line.kind,
                        "name": line.name,
                        "text": line.line_content,
                    });
                    attach_masked_note(
                        &mut row,
                        live,
                        &file.file_path,
                        (line.line_number, line.line_number),
                    );
                    out.push(row);
                }
            }
            note_withheld(
                completeness,
                already_listed,
                generation,
                withheld.iter().map(String::as_str),
            );
            Ok(Value::Array(out))
        }

        CodeReadOp::FileContext => {
            let include_tests_flag = kwargs
                .get("include_tests")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let input: crate::protocol::tools::GetFileContextInput =
                decode_op_args(op, kwargs, notes)?;
            let served_sections = crate::protocol::read_tools::visible_sections(&input.sections)
                .map(|secs| {
                    secs.into_iter()
                        .map(|sec| sec.to_ascii_lowercase())
                        .collect::<Vec<_>>()
                })
                .filter(|kept| !kept.is_empty());
            let norm_path =
                crate::index_lifecycle::guidance::read_gate::normalize_requested_path(&input.path);
            if let Some(refusal) = direct_read_refusal(&generation.live, &norm_path) {
                return Err(refusal);
            }
            let Some(file) = generation.live.get_file(&norm_path) else {
                return Err(file_not_found(generation, &norm_path));
            };
            let raw_tokens =
                crate::stel::handler::estimate_tokens_from_bytes(file.content.len() as u64);
            // Build structured outline + imports + consumers directly from IndexedFile & LiveIndex
            let selected: Vec<String> = served_sections.unwrap_or_else(|| {
                vec![
                    "outline".to_owned(),
                    "imports".to_owned(),
                    "consumers".to_owned(),
                ]
            });
            let mut rendered_parts = Vec::new();
            if selected.iter().any(|s| s == "outline") {
                let mut lines = vec![format!("## {norm_path} ({})", file.language.name())];
                for sym in &file.symbols {
                    if !include_tests_flag && sym.name == "tests" && sym.kind.to_string() == "mod" {
                        continue;
                    }
                    let indent = "  ".repeat(sym.depth as usize);
                    lines.push(format!(
                        "{indent}{} {} (L{}-{})",
                        sym.kind,
                        sym.name,
                        sym.line_range.0 + 1,
                        sym.line_range.1 + 1
                    ));
                }
                rendered_parts.push(lines.join("\n"));
            }
            if selected.iter().any(|s| s == "imports") {
                let imports: Vec<String> = file
                    .references
                    .iter()
                    .filter(|r| r.kind == crate::domain::ReferenceKind::Import)
                    .map(|r| {
                        format!(
                            "L{}: {}",
                            r.line_range.0 + 1,
                            r.qualified_name.as_deref().unwrap_or(&r.name)
                        )
                    })
                    .collect();
                completeness.omitted_rows += imports.len().saturating_sub(50);
                let imports = &imports[..imports.len().min(50)];
                if !imports.is_empty() {
                    rendered_parts.push(format!("### Imports\n{}", imports.join("\n")));
                }
            }
            if selected.iter().any(|s| s == "consumers") {
                let deps = generation.live.capture_find_dependents_view(&norm_path);
                completeness.omitted_rows += deps.files.len().saturating_sub(30);
                note_withheld(
                    completeness,
                    already_listed,
                    generation,
                    withheld_reference_corpus(
                        &generation.live,
                        code_mode_withheld(generation),
                        Some(file.language),
                        Some(&norm_path),
                    )
                    .iter()
                    .map(String::as_str),
                );
                if !deps.files.is_empty() {
                    let consumer_paths: Vec<String> = deps
                        .files
                        .into_iter()
                        .take(30)
                        .map(|f| f.file_path)
                        .collect();
                    rendered_parts.push(format!("### Consumers\n{}", consumer_paths.join("\n")));
                }
            }
            let mut rendered = rendered_parts.join("\n\n");
            if let Some(max_tok) = input.max_tokens.filter(|t| *t > 0) {
                rendered = crate::protocol::format::enforce_token_budget(rendered, Some(max_tok));
            }
            let est_tokens =
                crate::stel::handler::estimate_tokens_from_bytes(rendered.len() as u64);
            on_commitment_read(&norm_path);
            Ok(json!({
                "path": norm_path,
                "rendered": rendered,
                "selected_sections": selected,
                "estimated_tokens": est_tokens,
                "raw_file_tokens": raw_tokens,
            }))
        }

        CodeReadOp::FileContent => {
            let mut input: crate::protocol::tools::GetFileContentInput =
                decode_op_args(op, kwargs, notes)?;
            input.path =
                crate::index_lifecycle::guidance::read_gate::normalize_requested_path(&input.path);
            crate::protocol::read_tools::normalize_file_content_aliases(&mut input)
                .map_err(CodeBackendError::invalid_args)?;

            if let Some(refusal) = direct_read_refusal(&generation.live, &input.path) {
                return Err(refusal);
            }
            let options = crate::protocol::read_tools::file_content_options_from_input(&input)
                .map_err(CodeBackendError::invalid_args)?;

            let indexed = generation.live.get_file(&input.path);
            let bytes: Vec<u8> = if let Some(file) = indexed {
                file.content.clone()
            } else if let Some(root) = repo_root {
                if crate::index_lifecycle::guidance::read_gate::resolve_repo_path(root, &input.path)
                    .map_err(|msg| CodeBackendError::refusal("invalid_path", msg))?
                    .is_none()
                {
                    return Err(file_not_found(generation, &input.path));
                }
                let authority = authority.ok_or_else(|| {
                    CodeBackendError::refusal(
                        "source_unconfirmed",
                        "Repository root is unconfirmed",
                    )
                })?;
                let bytes = observe_exact_bytes(
                    authority,
                    &input.path,
                    crate::domain::index::HARD_SKIP_BYTES as usize,
                    deadline,
                )?
                .ok_or_else(|| file_not_found(generation, &input.path))?;
                let mut metadata = Vec::new();
                let admitted = crate::index_lifecycle::guidance::read_gate::admit_bytes_with(
                    generation.live.as_ref(),
                    &input.path,
                    bytes,
                    &mut |meta| metadata.push(meta),
                )
                .map_err(|message| CodeBackendError {
                    kind: "policy_withheld".to_string(),
                    message,
                    withheld: metadata,
                    notes: Vec::new(),
                    receipt: None,
                })?;
                disk_read.set(true);
                admitted
            } else {
                return Err(file_not_found(generation, &input.path));
            };

            let content_hash = crate::hash::digest_hex(&bytes);
            let mut rendered =
                crate::index_lifecycle::guidance::file_read::render_file_content_bytes(
                    &input.path,
                    &bytes,
                    options.content_context,
                );
            if let Some(max_tok) = input.max_tokens.filter(|t| *t > 0) {
                rendered = crate::protocol::format::enforce_token_budget(rendered, Some(max_tok));
            }
            let approx_tokens =
                crate::stel::handler::estimate_tokens_from_bytes(rendered.len() as u64);
            on_commitment_read(&input.path);
            let mut out = json!({
                "path": input.path,
                "content_hash": content_hash,
                "content": rendered,
                "approximate_tokens": approx_tokens,
            });
            if let Some(note) = indexed.and_then(|file| {
                crate::knowledge::masking::masked_values_header(
                    &file.relative_path,
                    &file.content,
                    file.masks(),
                    None,
                )
            }) {
                out["masked_secrets"] = json!(note);
            }
            Ok(out)
        }

        CodeReadOp::SearchText => {
            let mut input: crate::protocol::tools::SearchTextInput =
                decode_op_args(op, kwargs, notes)?;
            if let Some(negated) =
                crate::index_lifecycle::guidance::filters::negated_glob_as_exclude(
                    input.glob.as_deref(),
                    None,
                )
            {
                let exclude = input
                    .exclude_glob
                    .as_deref()
                    .map(str::trim)
                    .filter(|e| !e.is_empty());
                let sensitive = [Some(negated), exclude]
                    .into_iter()
                    .flatten()
                    .any(|pattern| crate::knowledge::guard_query(pattern).is_err());
                notes.push(match (sensitive, exclude) {
                    (true, Some(_)) => "Treated the negated glob as a second exclude_glob.".to_owned(),
                    (true, None) => "Treated the negated glob as an exclude_glob.".to_owned(),
                    (false, Some(exclude)) => format!(
                        "Treated glob \"!{negated}\" as a second exclude_glob next to \"{exclude}\"."
                    ),
                    (false, None) => {
                        format!("Treated glob \"!{negated}\" as exclude_glob \"{negated}\".")
                    }
                });
            }
            let row_limit = input.limit;
            let per_file = input.max_per_file.unwrap_or(5) as usize;
            let drop_noise = matches!(input.group_by.as_deref(), Some("usage" | "purpose"));
            if drop_noise {
                input.limit = Some(u32::MAX);
                input.max_per_file = Some(u32::MAX);
            }
            let refused = search_refusal_predicate(generation);
            let search_in = |input: &crate::protocol::tools::SearchTextInput| {
                let code_refused = |path: &str| {
                    (!input.include_vendor.unwrap_or(false)
                        && crate::live_index::query::is_vendor_path(path))
                        || refused(path)
                };
                let exec =
                    crate::index_lifecycle::guidance::search::execute_text_search_for_code_mode(
                        generation, input, &refused,
                    )
                    .map_err(CodeBackendError::invalid_args)?;
                let additional_file = if !exec.structural
                    && exec.result.is_ok()
                    && let Some(root) = repo_root
                    && let Some((path, entry)) = exact_metadata_only_search_file(
                        &generation.live,
                        input,
                        &exec.options,
                        &code_refused,
                    ) {
                    let mut metadata = Vec::new();
                    let admitted = crate::protocol::read_gate::observe_disk_beneath_for_search(
                        generation.live.as_ref(),
                        root,
                        &path,
                        &mut |meta| metadata.push(meta),
                    )
                    .map_err(|message| CodeBackendError {
                        kind: if metadata.is_empty() {
                            "unavailable".to_string()
                        } else {
                            "policy_withheld".to_string()
                        },
                        message,
                        withheld: metadata,
                        notes: Vec::new(),
                        receipt: None,
                    })?;
                    if crate::discovery::is_binary_content(&admitted.real_bytes)
                        || crate::knowledge::detect_lfs_pointer(&admitted.real_bytes).is_some()
                    {
                        return Err(CodeBackendError::refusal(
                            "policy_withheld",
                            format!("{path} [error: content is not searchable text]"),
                        ));
                    }
                    let byte_len = admitted.real_bytes.len() as u64;
                    let content_hash = crate::hash::digest_hex(&admitted.real_bytes);
                    let (content, secrets) = if admitted.masks.is_empty() {
                        (admitted.real_bytes, None)
                    } else {
                        let masked = crate::knowledge::masking::apply_masks(
                            &admitted.real_bytes,
                            &admitted.masks,
                        );
                        (
                            masked,
                            Some(Box::new(crate::live_index::store::FileSecrets {
                                unmasked: admitted.real_bytes.into_boxed_slice(),
                                masks: admitted.masks.into_boxed_slice(),
                            })),
                        )
                    };
                    let additional_file = crate::live_index::IndexedFile {
                        relative_path: path,
                        language: entry.language.unwrap_or(crate::domain::LanguageId::Text),
                        classification: entry.classification,
                        byte_len,
                        content_hash,
                        content,
                        symbols: Vec::new(),
                        parse_status: crate::live_index::store::ParseStatus::Failed {
                            error: "metadata-only search".to_string(),
                        },
                        parse_diagnostic: None,
                        references: Vec::new(),
                        alias_map: Default::default(),
                        mtime_secs: 0,
                        secrets,
                    };
                    Some(additional_file)
                } else {
                    None
                };
                let exec = if let Some(additional_file) = additional_file.as_ref() {
                    crate::index_lifecycle::guidance::search::execute_text_search_for_code_mode_with_file(
                        generation,
                        input,
                        &refused,
                        additional_file,
                    )
                    .map_err(CodeBackendError::invalid_args)?
                } else {
                    exec
                };
                Ok((exec, additional_file))
            };
            let (mut exec, mut additional_file) = search_in(&input)?;
            if !exec.structural
                && (input.include_generated.is_none() || input.include_vendor.is_none())
                && matches!(&exec.result, Ok(found) if found.files.iter().all(|file| file.matches.is_empty()))
            {
                input.include_generated.get_or_insert(true);
                input.include_vendor.get_or_insert(true);
                let (wide, wide_additional_file) = search_in(&input)?;
                if matches!(&wide.result, Ok(found) if found.files.iter().any(|file| !file.matches.is_empty()))
                {
                    notes.push(SKIPPED_CLASSES_SERVED.to_owned());
                    exec = wide;
                    additional_file = wide_additional_file;
                }
            }
            let res = exec.result.map_err(|e| match e {
                crate::live_index::search::TextSearchError::EmptyQueryOrTerms => {
                    needs_argument(op, "query")
                }
                crate::live_index::search::TextSearchError::InvalidRegex {
                    ref pattern, ..
                }
                | crate::live_index::search::TextSearchError::InvalidStructuralPattern {
                    ref pattern,
                    ..
                } if crate::knowledge::guard_query(pattern).is_err() => {
                    CodeBackendError::invalid_args(
                        "Search pattern is invalid; pattern details were omitted.",
                    )
                }
                crate::live_index::search::TextSearchError::UnsupportedStructuralLanguage {
                    ref pattern,
                    ..
                } if crate::knowledge::guard_query(pattern).is_err() => {
                    CodeBackendError::invalid_args(
                        "No supported grammar was found in the structural search scope.",
                    )
                }
                crate::live_index::search::TextSearchError::InvalidGlob {
                    field,
                    ref pattern,
                    ..
                } if crate::knowledge::guard_query(pattern).is_err() => {
                    CodeBackendError::invalid_args(format!(
                        "Invalid glob for `{field}`; pattern details were omitted."
                    ))
                }
                other => CodeBackendError::invalid_args(
                    crate::index_lifecycle::guidance::search_render::text_search_error_text(&other),
                ),
            })?;
            note_withheld(
                completeness,
                already_listed,
                generation,
                crate::live_index::search::code_mode_withheld_in_scope(
                    &generation.live,
                    &exec.options,
                    code_mode_withheld(generation),
                    exec.structural,
                )
                .map_err(|error| CodeBackendError::invalid_args(format!("{error:?}")))?,
            );
            notes.extend(left_out_note(
                &generation.live,
                &input,
                &res.suppressed_files,
            ));
            completeness.unparsed_files = res.unparsed_files;
            completeness.omitted_rows_inexact = res.unparsed_files != 0;
            completeness.incompatible_grammar_files = exec.incompatible_grammar_files;

            if input.group_by.as_deref() == Some("count") {
                let cap = input.limit.unwrap_or(200).clamp(1, 1000) as usize;
                let mut counts: Vec<Value> = Vec::new();
                completeness.omitted_rows = res
                    .files
                    .iter()
                    .filter(|file| !file.matches.is_empty())
                    .count()
                    .saturating_sub(cap);
                let files = res
                    .files
                    .into_iter()
                    .filter(|file| !file.matches.is_empty());
                for file in files.take(cap) {
                    counts.push(json!({
                        "path": file.path,
                        "count": file.matches.len(),
                    }));
                }
                return Ok(Value::Array(counts));
            }

            let cap = row_limit.unwrap_or(50).clamp(1, 500) as usize;
            let in_scope = |m: &crate::live_index::search::TextLineMatch| {
                !(drop_noise && crate::index_lifecycle::guidance::source::is_noise_line(&m.line))
            };
            let available: usize = res
                .files
                .iter()
                .map(|file| file.matches.iter().filter(|m| in_scope(m)).count())
                .sum();
            let by_symbol = matches!(input.group_by.as_deref(), Some("symbol" | "names"));
            let mut out = Vec::new();
            let mut groups: Vec<Value> = Vec::new();
            let mut taken = 0usize;
            for file in res.files {
                for (in_file, m) in file.matches.into_iter().filter(|m| in_scope(m)).enumerate() {
                    if taken >= cap || in_file >= per_file {
                        break;
                    }
                    taken += 1;
                    if by_symbol {
                        push_symbol_group(&mut groups, &file.path, &m);
                        continue;
                    }
                    let mut row = json!({
                        "path": file.path,
                        "line": m.line_number,
                        "preview": m.line,
                        "enclosing_symbol": m.enclosing_symbol.map(|s| s.name),
                    });
                    let line = u32::try_from(m.line_number).unwrap_or(u32::MAX);
                    let reach = input.context.unwrap_or(0);
                    attach_masked_note_with_file(
                        &mut row,
                        &generation.live,
                        &file.path,
                        (line.saturating_sub(reach), line.saturating_add(reach)),
                        additional_file.as_ref(),
                    );
                    if let Some(n) = input.context.filter(|n| *n > 0) {
                        row["context"] = Value::String(numbered_window(
                            file.rendered_lines
                                .iter()
                                .flatten()
                                .filter_map(|l| match l {
                                    crate::live_index::search::TextDisplayLine::Line(l)
                                        if l.line_number.abs_diff(m.line_number) <= n as usize =>
                                    {
                                        Some((l.line_number, l.line.as_str()))
                                    }
                                    _ => None,
                                }),
                        ));
                    }
                    out.push(row);
                }
                if taken >= cap {
                    break;
                }
            }
            completeness.omitted_rows = res.overflow_count + available - taken;
            Ok(Value::Array(if by_symbol { groups } else { out }))
        }

        CodeReadOp::SearchFiles => {
            let input: crate::protocol::tools::SearchFilesInput =
                decode_op_args(op, kwargs, notes)?;
            let q = input.query.trim();
            if q.is_empty() {
                return Err(needs_argument(op, "query"));
            }
            let scope = crate::index_lifecycle::guidance::filters::normalize_path_prefix(
                input.path_prefix.as_deref(),
            );
            if input.resolve == Some(true) {
                let view = generation
                    .live
                    .capture_search_files_resolve_view_with_scope(
                        q,
                        input.include_vendor.unwrap_or(false),
                        input.include_personal_tooling.unwrap_or(false),
                        &scope,
                    );
                let rows = match view {
                    SearchFilesResolveView::Resolved { path } => json!([{
                        "path": path,
                        "tier": "strong_path",
                        "coupling_score": Value::Null,
                    }]),
                    SearchFilesResolveView::ResolvedMetadataOnly { path, .. } => json!([{
                        "path": path,
                        "tier": "metadata_only",
                        "coupling_score": Value::Null,
                    }]),
                    SearchFilesResolveView::Ambiguous {
                        matches,
                        overflow_count,
                        ..
                    } => {
                        completeness.omitted_rows = overflow_count;
                        Value::Array(
                            matches
                                .into_iter()
                                .map(|p| json!({"path": p, "tier": "ambiguous", "coupling_score": Value::Null}))
                                .collect(),
                        )
                    }
                    _ => json!([]),
                };
                return Ok(with_withheld_reasons(generation, rows));
            }

            let limit = input.limit.unwrap_or(20).clamp(1, 100) as usize;
            let view = generation.live.capture_search_files_view_with_noise(
                q,
                limit,
                input.current_file.as_deref(),
                None,
                input.include_vendor.unwrap_or(false),
                input.include_personal_tooling.unwrap_or(false),
                &scope,
            );
            let out = match view {
                SearchFilesView::Found {
                    hits,
                    overflow_count,
                    ..
                } => {
                    completeness.omitted_rows = overflow_count;
                    hits.into_iter()
                        .map(|h| {
                            let tier = match h.tier {
                                crate::live_index::query::SearchFilesTier::CoChange => "co_change",
                                crate::live_index::query::SearchFilesTier::StrongPath => {
                                    "strong_path"
                                }
                                crate::live_index::query::SearchFilesTier::Basename => "basename",
                                crate::live_index::query::SearchFilesTier::LoosePath => {
                                    "loose_path"
                                }
                                crate::live_index::query::SearchFilesTier::MetadataOnly => {
                                    "metadata_only"
                                }
                            };
                            json!({
                                "path": h.path,
                                "tier": tier,
                                "coupling_score": h.coupling_score,
                            })
                        })
                        .collect()
                }
                _ => Vec::new(),
            };
            Ok(with_withheld_reasons(generation, Value::Array(out)))
        }

        CodeReadOp::SecretFindings => {
            let input: SecretFindingsInput = decode_op_args(op, kwargs, notes)?;
            secret_findings_value(&generation.live, repo_root, &input, completeness)
        }

        CodeReadOp::RepoMap => {
            let input: crate::protocol::tools::GetRepoMapInput = decode_op_args(op, kwargs, notes)?;
            let detail = input.detail.as_deref().unwrap_or("compact");
            let max_files = input.max_files.unwrap_or(200) as usize;
            let clean_prefix = input
                .path
                .as_deref()
                .map(|p| crate::paths::normalized_path_text(p, cfg!(windows)))
                .map(|p| {
                    let mut s = p.as_str();
                    while let Some(rest) = s.strip_prefix("./") {
                        s = rest;
                    }
                    s.trim_matches('/').to_owned()
                })
                .filter(|p| !p.is_empty() && p != ".");
            let scoped_count = match clean_prefix.as_deref() {
                None => generation.outline.files.len(),
                Some(pfx) => generation
                    .outline
                    .files
                    .iter()
                    .filter(|f| {
                        let rp = f.relative_path.as_str();
                        rp == pfx
                            || (rp.starts_with(pfx) && rp.as_bytes().get(pfx.len()) == Some(&b'/'))
                    })
                    .count(),
            };
            let (rendered, total_files, shown_files) = match detail {
                "full" => {
                    let mut files = generation.outline.files.clone();
                    if let Some(pfx) = clean_prefix.as_deref() {
                        files.retain(|f| {
                            let rp = f.relative_path.as_str();
                            rp == pfx
                                || (rp.starts_with(pfx)
                                    && rp.as_bytes().get(pfx.len()) == Some(&b'/'))
                        });
                    }
                    let total = files.len() as u64;
                    files.truncate(max_files);
                    let shown = files.len() as u64;
                    completeness.omitted_rows = (total - shown) as usize;
                    let total_symbols: usize = files.iter().map(|f| f.symbol_count).sum();
                    let view = crate::live_index::query::RepoOutlineView {
                        total_files: total as usize,
                        total_symbols,
                        files,
                    };
                    (
                        crate::protocol::format::repo_outline_view(&view, project_name),
                        total,
                        shown,
                    )
                }
                "tree" => {
                    let path = clean_prefix.as_deref().unwrap_or("");
                    let depth = input.depth.unwrap_or(2).min(5);
                    let skipped = generation.live.compatibility_skipped_files();
                    let text = crate::protocol::format::file_tree_view_with_skipped(
                        &generation.outline.files,
                        &skipped,
                        path,
                        depth,
                    );
                    let total = scoped_count as u64;
                    (text, total, total)
                }
                _ => {
                    let text = crate::index_lifecycle::guidance::read_context::repo_map_text_scoped(
                        generation,
                        input.path.as_deref(),
                        input.depth,
                    );
                    let total = scoped_count as u64;
                    (text, total, total)
                }
            };
            Ok(json!({
                "detail": detail,
                "rendered": rendered,
                "total_files": total_files,
                "shown_files": shown_files,
            }))
        }

        CodeReadOp::SymbolContext => {
            let include_tests_flag = kwargs
                .get("include_tests")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let input: crate::protocol::tools::GetSymbolContextInput =
                decode_op_args(op, kwargs, notes)?;
            if input.name.trim().is_empty() {
                return Err(needs_argument(op, "name"));
            }
            let mut other_files: Vec<String> = Vec::new();
            let target_path = if let Some(p) = input.path.as_deref().or(input.file.as_deref()) {
                crate::index_lifecycle::guidance::read_gate::normalize_requested_path(p)
            } else {
                let mut candidates: Vec<String> = Vec::new();
                for (path, _line) in ranked_definitions(
                    &generation.live,
                    &input.name,
                    input.symbol_kind.as_deref(),
                    input.symbol_line,
                ) {
                    if candidates.last() != Some(&path) {
                        candidates.push(path);
                    }
                }
                if candidates.is_empty() {
                    return Err(symbol_not_found(
                        generation,
                        &input.name,
                        format!(
                            "Symbol '{}'{} not found in index",
                            input.name,
                            filter_suffix(input.symbol_kind.as_deref(), input.symbol_line)
                        ),
                    ));
                }
                let top = candidates
                    .iter()
                    .position(|path| direct_read_refusal(&generation.live, path).is_none())
                    .unwrap_or(0);
                let chosen = candidates.remove(top);
                let refused = search_refusal_predicate(generation);
                other_files = candidates
                    .into_iter()
                    .filter(|path| !refused(path))
                    .collect();
                chosen
            };
            if let Some(refusal) = direct_read_refusal(&generation.live, &target_path) {
                return Err(refusal);
            }
            const CODE_MODE_CALLERS_CAP: usize = 100;
            const CODE_MODE_SECTION_CAP: usize = 20;
            let capture = |symbol_line: Option<u32>| {
                generation.live.capture_context_bundle_view_with_cap(
                    &target_path,
                    &input.name,
                    input.symbol_kind.as_deref(),
                    symbol_line,
                    usize::MAX,
                )
            };
            let mut view = capture(input.symbol_line);
            let mut other_lines: Vec<u32> = Vec::new();
            if let ContextBundleView::AmbiguousSymbol {
                candidate_lines, ..
            } = &view
                && let Some((first, rest)) = candidate_lines.split_first()
            {
                let first_line = first + 1;
                other_lines = rest.iter().map(|line| line + 1).collect();
                view = capture(Some(first_line));
                if matches!(view, ContextBundleView::AmbiguousSymbol { .. })
                    && let Some(file) = generation.live.get_file(&target_path)
                    && let Some(&(sym_idx, sym_rec)) = find_candidates_cascade(
                        file,
                        &input.name,
                        input.symbol_kind.as_deref(),
                        Some(first_line),
                    )
                    .first()
                {
                    view = generation.live.capture_context_bundle_for_symbol(
                        &target_path,
                        file,
                        &input.name,
                        sym_idx,
                        sym_rec,
                        usize::MAX,
                    );
                }
            }
            match view {
                ContextBundleView::Found(found) => {
                    on_commitment_read(&target_path);
                    let answered_line = found.line_range.0 + 1;
                    let answered = format!("{}:{answered_line}", found.file_path);
                    if !other_files.is_empty() {
                        let same_file = if other_lines.is_empty() {
                            String::new()
                        } else {
                            format!(", {} times in {target_path}", other_lines.len() + 1)
                        };
                        notes.push(format!(
                            "\"{}\" is defined in {} files{same_file}; answered for {answered}. Others: {}. Pass path= to choose.",
                            input.name,
                            other_files.len() + 1,
                            listed_with_more(&other_files)
                        ));
                    } else if !other_lines.is_empty()
                        && other_lines.iter().all(|line| *line == answered_line)
                    {
                        notes.push(format!(
                            "\"{}\" is defined {} times on {answered}; answered for the first.",
                            input.name,
                            other_lines.len() + 1
                        ));
                    } else if !other_lines.is_empty() {
                        let others: Vec<String> = other_lines
                            .iter()
                            .map(|line| format!("{target_path}:{line}"))
                            .collect();
                        notes.push(format!(
                            "\"{}\" is defined {} times in {target_path}; answered for {answered}. Others: {}. Pass symbol_line= to choose.",
                            input.name,
                            others.len() + 1,
                            listed_with_more(&others)
                        ));
                    }
                    let is_test_entry = |path: &str| -> bool {
                        generation
                            .live
                            .get_file(path)
                            .map(|f| f.classification.is_test)
                            .unwrap_or_else(|| {
                                crate::domain::index::FileClassification::for_code_path(path)
                                    .is_test
                            })
                    };
                    let filtered_callers: Vec<&crate::live_index::ContextBundleReferenceView> =
                        found
                            .callers
                            .entries
                            .iter()
                            .filter(|e| include_tests_flag || !is_test_entry(&e.file_path))
                            .collect();
                    let total_callers = filtered_callers.len();
                    let section_omitted =
                        |sec: &crate::live_index::ContextBundleSectionView| -> usize {
                            let shown = sec
                                .entries
                                .iter()
                                .filter(|e| include_tests_flag || !is_test_entry(&e.file_path))
                                .count()
                                .min(CODE_MODE_SECTION_CAP);
                            sec.overflow_count + sec.entries.len() - shown
                        };
                    completeness.omitted_rows = found.callers.entries.len()
                        - total_callers.min(CODE_MODE_CALLERS_CAP)
                        + section_omitted(&found.callees)
                        + section_omitted(&found.type_usages)
                        + usize::from(!found.unresolved_same_name_member_calls.is_empty());
                    let mut withheld = withheld_reference_corpus(
                        &generation.live,
                        code_mode_withheld(generation),
                        generation.live.get_file(&target_path).map(|f| f.language),
                        None,
                    );
                    let callers_json: Vec<Value> = filtered_callers
                        .into_iter()
                        .take(CODE_MODE_CALLERS_CAP)
                        .map(|e| {
                            json!({
                                "name": e.enclosing_name.as_deref().unwrap_or("<module>"),
                                "path": e.file_path,
                                "caller_kind": e.enclosing_kind,
                                "caller_line": e.enclosing_start_line,
                                "call_line": e.line_number,
                                "call_expr": e.display_name,
                                "confidence": e.confidence,
                                "occurrences": e.occurrence_count,
                            })
                        })
                        .collect();
                    let map_refs =
                        |sec: &crate::live_index::ContextBundleSectionView| -> Vec<Value> {
                            sec.entries
                                .iter()
                                .filter(|e| include_tests_flag || !is_test_entry(&e.file_path))
                                .take(CODE_MODE_SECTION_CAP)
                                .map(|e| {
                                    json!({
                                        "name": e.display_name,
                                        "path": e.file_path,
                                        "line": e.line_number,
                                        "enclosing": e.enclosing,
                                        "occurrences": e.occurrence_count,
                                    })
                                })
                                .collect()
                        };
                    let deps: Vec<Value> = if input.bundle.unwrap_or(false) {
                        completeness.omitted_rows_inexact |=
                            found.dependencies.len() >= crate::live_index::MAX_TYPE_DEPENDENCIES;
                        let (admitted, refused): (Vec<_>, Vec<_>) =
                            found.dependencies.iter().partition(|d| {
                                if check_secret_or_scope_refusal(&generation.live, &d.file_path)
                                    .is_some()
                                {
                                    return false;
                                }
                                if let Some(dep_file) = generation.live.get_file(&d.file_path)
                                    && check_bytes_admission(&d.file_path, &dep_file.content)
                                        .is_some()
                                {
                                    return false;
                                }
                                true
                            });
                        withheld.extend(refused.into_iter().map(|d| d.file_path.clone()));
                        admitted
                            .into_iter()
                            .map(|d| {
                                json!({
                                    "name": d.name,
                                    "kind": d.kind_label,
                                    "path": d.file_path,
                                    "start_line": d.line_range.0 + 1,
                                    "end_line": d.line_range.1 + 1,
                                    "body": d.body,
                                })
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    note_withheld(
                        completeness,
                        already_listed,
                        generation,
                        withheld.iter().map(String::as_str),
                    );
                    Ok(json!({
                        "path": found.file_path,
                        "name": input.name,
                        "kind": found.kind_label,
                        "body": found.body,
                        "total_callers": total_callers,
                        "callers": callers_json,
                        "callees": map_refs(&found.callees),
                        "type_usages": map_refs(&found.type_usages),
                        "dependencies": deps,
                    }))
                }
                ContextBundleView::AmbiguousSymbol {
                    candidate_lines, ..
                } => Err(CodeBackendError::refusal(
                    "ambiguous_symbol",
                    format!(
                        "Ambiguous symbol '{}' in {} at lines {:?}; pass `symbol_line`",
                        input.name,
                        target_path,
                        candidate_lines
                            .iter()
                            .map(|line| line + 1)
                            .collect::<Vec<_>>()
                    ),
                )),
                ContextBundleView::FileNotFound { path } => Err(file_not_found(generation, &path)),
                ContextBundleView::SymbolNotFound { name, .. } => Err(symbol_not_found(
                    generation,
                    &name,
                    format!(
                        "Symbol '{name}'{} not found in {target_path}",
                        filter_suffix(input.symbol_kind.as_deref(), input.symbol_line)
                    ),
                )),
            }
        }

        CodeReadOp::InspectMatch => {
            let requested_line = kwargs.get("line").and_then(integer_of);
            let line_cap = requested_line
                .filter(|line| *line < 1 || *line > i128::from(u32::MAX))
                .map(|line| {
                    crate::index_lifecycle::guidance::argument_values::clamped(
                        "line",
                        line,
                        1,
                        u64::from(u32::MAX),
                    )
                });
            if let Some((used, _)) = &line_cap {
                kwargs.insert("line".to_owned(), json!(used));
            }
            let input: crate::protocol::tools::InspectMatchInput =
                decode_op_args(op, kwargs, notes)?;
            let norm_path =
                crate::index_lifecycle::guidance::read_gate::normalize_requested_path(&input.path);
            if let Some(refusal) = direct_read_refusal(&generation.live, &norm_path) {
                return Err(refusal);
            }
            let mut view = generation.live.capture_inspect_match_view(
                &norm_path,
                input.line,
                input.context,
                input.sibling_limit,
            );
            if let InspectMatchView::LineOutOfBounds {
                path,
                line,
                total_lines,
            } = &view
                && let Ok(last) = u32::try_from(*total_lines)
                && last > 0
                && *line > last
            {
                let shown = requested_line.unwrap_or(i128::from(*line));
                notes.push(format!(
                    "\"line\" = {shown} is past the end of {path} ({total_lines} lines); {last} was used."
                ));
                view = generation.live.capture_inspect_match_view(
                    &norm_path,
                    last,
                    input.context,
                    input.sibling_limit,
                );
            } else if let Some((_, sentence)) = line_cap {
                notes.push(sentence);
            }
            match view {
                InspectMatchView::Found(found) => {
                    on_commitment_read(&norm_path);
                    completeness.omitted_rows = found.siblings_overflow;
                    Ok(json!({
                        "path": found.path,
                        "line": found.line,
                        "excerpt": found.excerpt,
                        "enclosing": found.enclosing.map(|e| json!({
                            "name": e.name,
                            "kind": e.kind_label,
                            "start_line": e.line_range.0,
                            "end_line": e.line_range.1,
                        })),
                        "parent_chain": found.parent_chain.into_iter().map(|e| json!({
                            "name": e.name,
                            "kind": e.kind_label,
                            "start_line": e.line_range.0,
                            "end_line": e.line_range.1,
                        })).collect::<Vec<_>>(),
                        "siblings": found.siblings.into_iter().map(|s| json!({
                            "name": s.name,
                            "kind": s.kind_label,
                            "start_line": s.line_range.0,
                            "end_line": s.line_range.1,
                        })).collect::<Vec<_>>(),
                    }))
                }
                InspectMatchView::FileNotFound { path } => Err(file_not_found(generation, &path)),
                InspectMatchView::LineOutOfBounds {
                    path,
                    line,
                    total_lines,
                } => Err(CodeBackendError::invalid_args(format!(
                    "Line {line} out of bounds for {path} ({total_lines} lines)"
                ))),
            }
        }

        CodeReadOp::WhatChanged => {
            let input: crate::protocol::tools::WhatChangedInput =
                decode_op_args(op, kwargs, notes)?;
            let options = crate::index_lifecycle::guidance::changes::WhatChangedOptions {
                since: input.since,
                git_ref: input.git_ref.as_deref(),
                uncommitted: input.uncommitted,
                path_prefix: input.path_prefix.as_deref(),
                language: input.language.as_deref(),
                code_only: input.code_only,
                include_symbol_diff: input.include_symbol_diff,
            };
            let mode = crate::index_lifecycle::guidance::changes::determine_what_changed_mode(
                &options,
                repo_root.is_some(),
            )
            .map_err(|msg| CodeBackendError::refusal("unavailable", msg))?;

            match mode {
                crate::index_lifecycle::guidance::changes::WhatChangedMode::Timestamp(since_ts) => {
                    let view = generation.live.capture_what_changed_timestamp_view();
                    let raw_paths = if since_ts <= view.loaded_secs {
                        view.paths
                    } else {
                        Vec::new()
                    };
                    let total_paths = raw_paths.len();
                    let filtered =
                        crate::index_lifecycle::guidance::changes::filter_paths_by_prefix_and_language(
                            raw_paths,
                            input.path_prefix.as_deref(),
                            input.language.as_deref(),
                            input.code_only.unwrap_or(false),
                        )
                        .map_err(CodeBackendError::invalid_args)?;
                    Ok(json!({
                        "paths": filtered,
                        "total_paths": total_paths,
                        "symbol_diff": Value::Null,
                    }))
                }
                crate::index_lifecycle::guidance::changes::WhatChangedMode::Uncommitted => {
                    let root = repo_root.ok_or_else(|| {
                        CodeBackendError::refusal("git_unavailable", "no repository root attached")
                    })?;
                    let repo = crate::git::GitRepo::open(root)
                        .map_err(|e| CodeBackendError::refusal("git_unavailable", e.to_string()))?;
                    let raw = repo
                        .uncommitted_paths()
                        .map_err(|e| CodeBackendError::refusal("git_unavailable", e.to_string()))?;
                    let total_paths = raw.len();
                    let filtered =
                        crate::index_lifecycle::guidance::changes::filter_paths_by_prefix_and_language(
                            raw,
                            input.path_prefix.as_deref(),
                            input.language.as_deref(),
                            input.code_only.unwrap_or(true),
                        )
                        .map_err(CodeBackendError::invalid_args)?;
                    let sym_diff = if input.include_symbol_diff.unwrap_or(false) {
                        let head = repo.resolve_ref_tree_reference("HEAD").map_err(|e| {
                            CodeBackendError::invalid_args(format!("Invalid git ref HEAD: {e}"))
                        })?;
                        let base_tree = head.tree_oid.to_string();
                        let refs: Vec<&str> = filtered.iter().map(String::as_str).collect();
                        let diff_view =
                            crate::index_lifecycle::guidance::changes::capture_symbol_diff(
                                "HEAD",
                                "",
                                &refs,
                                |reference, path| {
                                    if reference.is_empty() {
                                        crate::protocol::read_gate::admit_worktree_text(
                                            &generation.live,
                                            &repo,
                                            path,
                                        )
                                    } else {
                                        crate::protocol::read_gate::admit_git_text(
                                            &generation.live,
                                            &repo,
                                            &base_tree,
                                            path,
                                        )
                                    }
                                },
                            );
                        completeness.omitted_rows_inexact |= diff_view.name_collision_files > 0;
                        Some(symbol_diff_view_to_json(&diff_view))
                    } else {
                        None
                    };
                    Ok(json!({
                        "paths": filtered,
                        "total_paths": total_paths,
                        "symbol_diff": sym_diff,
                    }))
                }
                crate::index_lifecycle::guidance::changes::WhatChangedMode::GitRef(git_ref) => {
                    let root = repo_root.ok_or_else(|| {
                        CodeBackendError::refusal("git_unavailable", "no repository root attached")
                    })?;
                    let repo = crate::git::GitRepo::open(root)
                        .map_err(|e| CodeBackendError::refusal("git_unavailable", e.to_string()))?;
                    let raw = repo.changed_paths_from_ref(&git_ref).map_err(|e| {
                        CodeBackendError::invalid_args(format!("Invalid git ref '{git_ref}': {e}"))
                    })?;
                    let total_paths = raw.len();
                    let filtered =
                        crate::index_lifecycle::guidance::changes::filter_paths_by_prefix_and_language(
                            raw,
                            input.path_prefix.as_deref(),
                            input.language.as_deref(),
                            input.code_only.unwrap_or(false),
                        )
                        .map_err(CodeBackendError::invalid_args)?;
                    let sym_diff = if input.include_symbol_diff.unwrap_or(false) {
                        let ref_name = git_ref.strip_prefix("branch:").unwrap_or(&git_ref);
                        let resolved = repo.resolve_ref_tree_reference(ref_name).map_err(|e| {
                            CodeBackendError::invalid_args(format!("Invalid git ref: {e}"))
                        })?;
                        let base_tree = resolved.tree_oid.to_string();
                        let refs: Vec<&str> = filtered.iter().map(String::as_str).collect();
                        let diff_view =
                            crate::index_lifecycle::guidance::changes::capture_symbol_diff(
                                &git_ref,
                                "",
                                &refs,
                                |reference, path| {
                                    if reference.is_empty() {
                                        crate::protocol::read_gate::admit_worktree_text(
                                            &generation.live,
                                            &repo,
                                            path,
                                        )
                                    } else {
                                        crate::protocol::read_gate::admit_git_text(
                                            &generation.live,
                                            &repo,
                                            &base_tree,
                                            path,
                                        )
                                    }
                                },
                            );
                        completeness.omitted_rows_inexact |= diff_view.name_collision_files > 0;
                        Some(symbol_diff_view_to_json(&diff_view))
                    } else {
                        None
                    };
                    Ok(json!({
                        "paths": filtered,
                        "total_paths": total_paths,
                        "symbol_diff": sym_diff,
                    }))
                }
            }
        }

        CodeReadOp::DiffSymbols => {
            let input: crate::protocol::tools::DiffSymbolsInput =
                decode_op_args(op, kwargs, notes)?;
            let root = repo_root.ok_or_else(|| {
                CodeBackendError::refusal("git_unavailable", "no repository root attached")
            })?;
            let repo = crate::git::GitRepo::open(root)
                .map_err(|e| CodeBackendError::refusal("git_unavailable", e.to_string()))?;
            let base = input
                .base
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("HEAD");
            let target_opt = input
                .target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let view = if let Some(target) = target_opt {
                let range = repo
                    .comparison_range_between_refs(base, target)
                    .map_err(|e| CodeBackendError::invalid_args(format!("git diff failed: {e}")))?;
                let changed = repo
                    .changed_paths_for_comparison(&range)
                    .map_err(|e| CodeBackendError::invalid_args(format!("git diff failed: {e}")))?;
                let filtered = crate::index_lifecycle::guidance::changes::filter_diff_symbol_paths(
                    &changed,
                    input.path_prefix.as_deref(),
                    input.language.as_deref(),
                    input.code_only.unwrap_or(false),
                )
                .map_err(CodeBackendError::invalid_args)?;
                let base_commit = range.base_commit.to_string();
                let target_commit = range.target_commit.to_string();
                crate::index_lifecycle::guidance::changes::capture_symbol_diff(
                    base,
                    target,
                    &filtered,
                    |reference, path| {
                        let oid = if reference == base {
                            &base_commit
                        } else {
                            &target_commit
                        };
                        crate::protocol::read_gate::admit_git_text(
                            &generation.live,
                            &repo,
                            oid,
                            path,
                        )
                    },
                )
            } else {
                let ref_name = base.strip_prefix("branch:").unwrap_or(base);
                let resolved = repo
                    .resolve_ref_tree_reference(ref_name)
                    .map_err(|e| CodeBackendError::invalid_args(format!("git diff failed: {e}")))?;
                let mut changed = repo
                    .changed_paths_from_tree_oid(resolved.tree_oid)
                    .map_err(|e| CodeBackendError::invalid_args(format!("git diff failed: {e}")))?;
                if let Ok(untracked) = repo.untracked_paths() {
                    changed.extend(untracked);
                    changed.sort();
                    changed.dedup();
                }
                let filtered = crate::index_lifecycle::guidance::changes::filter_diff_symbol_paths(
                    &changed,
                    input.path_prefix.as_deref(),
                    input.language.as_deref(),
                    input.code_only.unwrap_or(false),
                )
                .map_err(CodeBackendError::invalid_args)?;
                let base_tree = resolved.tree_oid.to_string();
                crate::index_lifecycle::guidance::changes::capture_symbol_diff(
                    base,
                    "",
                    &filtered,
                    |reference, path| {
                        if reference.is_empty() {
                            crate::protocol::read_gate::admit_worktree_text(
                                &generation.live,
                                &repo,
                                path,
                            )
                        } else {
                            crate::protocol::read_gate::admit_git_text(
                                &generation.live,
                                &repo,
                                &base_tree,
                                path,
                            )
                        }
                    },
                )
            };
            completeness.omitted_rows_inexact |= view.name_collision_files > 0;
            Ok(symbol_diff_view_to_json(&view))
        }

        CodeReadOp::DetectImpact => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct CodeDetectImpactArgs {
                #[serde(default)]
                base_branch: Option<String>,
                #[serde(default)]
                since: Option<String>,
                #[serde(default)]
                depth: Option<u8>,
                #[serde(default)]
                scope: Option<crate::protocol::tools::ImpactScope>,
                #[serde(default)]
                include_untracked: Option<bool>,
                #[serde(default)]
                include_data: Option<bool>,
                #[serde(default)]
                paths: Option<Vec<String>>,
            }
            let input: CodeDetectImpactArgs = decode_op_args(op, kwargs, notes)?;
            let root = repo_root.ok_or_else(|| {
                CodeBackendError::refusal("git_unavailable", "no repository root attached")
            })?;
            let repo = crate::git::GitRepo::open(root)
                .map_err(|e| CodeBackendError::refusal("git_unavailable", e.to_string()))?;
            let req = crate::index_lifecycle::guidance::impact::ImpactRequest {
                base_branch: input.base_branch.as_deref(),
                since: input.since.as_deref(),
                depth: input.depth.unwrap_or(2),
                files_scope: matches!(
                    input.scope,
                    Some(crate::protocol::tools::ImpactScope::Files)
                ),
                include_untracked: input.include_untracked.unwrap_or(true),
                include_data: input.include_data.unwrap_or(false),
                paths: input.paths.as_deref(),
            };
            let refuse = search_refusal_predicate(generation);
            let mut refused_git = std::collections::HashSet::new();
            let mut refused_worktree = std::collections::HashSet::new();
            let report = crate::index_lifecycle::guidance::impact::compute_detect_impact_until(
                &generation.live,
                &repo,
                &req,
                &mut |git_ref, path| {
                    crate::protocol::read_gate::admit_git_text(
                        &generation.live,
                        &repo,
                        git_ref,
                        path,
                    )
                    .inspect_err(|_| {
                        refused_git.insert(path.to_owned());
                    })
                },
                &mut |path| {
                    crate::protocol::read_gate::admit_worktree_text(&generation.live, &repo, path)
                        .inspect_err(|_| {
                            refused_worktree.insert(path.to_owned());
                        })
                },
                deadline,
            )
            .map_err(|message| {
                if let Some(message) = message.strip_prefix("timeout: ") {
                    CodeBackendError::refusal("timeout", message)
                } else {
                    CodeBackendError::invalid_args(message)
                }
            })?;

            let cap = crate::index_lifecycle::guidance::impact::DETECT_IMPACT_MAX_RETURNED;
            refused_git.extend(refused_worktree);
            let unread = refused_git.len();
            refused_git.retain(|path: &String| refuse(path));
            completeness.withheld_files = refused_git.len();
            completeness.omitted_rows_inexact =
                report.effective_depth < report.requested_depth || refused_git.len() < unread;
            completeness.omitted_rows = [
                report.changed_files.len(),
                report.changed_symbols.len(),
                report.blast_entries.len(),
            ]
            .into_iter()
            .map(|len| len.saturating_sub(cap))
            .sum();
            let changed_symbols: Vec<Value> = report
                .changed_symbols
                .iter()
                .take(cap)
                .map(|s| {
                    json!({
                        "name": s.name,
                        "path": s.path,
                        "kind": s.kind.to_string(),
                    })
                })
                .collect();
            let blast_radius: Vec<Value> = report
                .blast_entries
                .iter()
                .take(cap)
                .map(|b| {
                    json!({
                        "symbol": b.symbol,
                        "hop": b.hop,
                        "risk": b.risk.as_str(),
                    })
                })
                .collect();
            let changed_files: Vec<String> = report.changed_files.into_iter().take(cap).collect();
            Ok(json!({
                "changed_files": changed_files,
                "changed_symbols": changed_symbols,
                "blast_radius": blast_radius,
            }))
        }

        CodeReadOp::SearchKnowledge => {
            let input: crate::protocol::tools::SearchKnowledgeInput =
                decode_op_args(op, kwargs, notes)?;
            let projection = crate::knowledge::search::search_scoped_projection(source_set, &input)
                .map_err(CodeBackendError::invalid_args)?;
            let rendered =
                crate::knowledge::search::budget_summary(&projection.rendered, input.max_tokens);
            let (hit_count, overflow, withheld_count) = match &projection.retrieval {
                Some(r) => (
                    r.hits.len() as u64,
                    r.overflow as u64,
                    r.withheld_count as u64,
                ),
                None => (0, 0, 0),
            };
            let rendered_hit_count = if hit_count == 0 {
                0
            } else {
                rendered
                    .lines()
                    .filter(|line| {
                        line.split_once(". ")
                            .is_some_and(|(ordinal, _)| ordinal.parse::<usize>().is_ok())
                    })
                    .count() as u64
            };
            Ok(json!({
                "rendered": rendered,
                "hit_count": hit_count,
                "rendered_hit_count": rendered_hit_count,
                "overflow": overflow,
                "withheld_count": withheld_count,
            }))
        }
    }
}

fn withheld_catalog_entries(
    generation: &PublishedGeneration,
    keep: impl Fn(&str) -> bool,
) -> Vec<WithheldFileEntry> {
    crate::live_index::search::withheld_catalog_entries(
        &generation.live,
        code_mode_withheld(generation),
        keep,
    )
}

fn with_withheld_reasons(generation: &PublishedGeneration, mut rows: Value) -> Value {
    let reasons: std::collections::HashMap<String, WithheldReason> = {
        let paths: std::collections::HashSet<&str> = rows
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["path"].as_str())
            .collect();
        withheld_catalog_entries(generation, |path| paths.contains(path))
            .into_iter()
            .map(|entry| (entry.path, entry.reason))
            .collect()
    };
    for row in rows.as_array_mut().into_iter().flatten() {
        let reason = row["path"]
            .as_str()
            .and_then(|path| reasons.get(path))
            .copied();
        if let Some(reason) = reason {
            row["withheld_reason"] = json!(reason);
        }
    }
    rows
}

const SECRET_FINDINGS_DEFAULT_LIMIT: u32 = 100;
const SECRET_FINDINGS_MAX_LIMIT: u32 = 1000;
const SECRET_FINDINGS_UNNAMED: &str = "(unnamed)";
const SECRET_FINDINGS_NEXT_STEP: &str = "Move each value out of the code into an environment variable or a secret store and read it from there; secret_remediate with a row's id previews that change for you (action \"externalize\"). A value checked and found harmless can be dismissed by the operator.";
const SECRET_BY_NAME_NEXT_STEP: &str = "Rows in files secret by name (.env files, key and credential files, infrastructure state) need no move: the file itself is where such values live. Make sure git ignores the file; if git already tracks it, take it out of git with git rm --cached <path> and keep the file local.";
const SECRET_FINDINGS_NONE: &str = "No masked secret values in the indexed files in scope.";

struct SecretFindingsCounts<'a> {
    listed: usize,
    by_name: usize,
    below: usize,
    unscanned: usize,
    scope_files: usize,
    unverified: usize,
    prefix: Option<&'a str>,
}

fn secret_findings_next_step(counts: &SecretFindingsCounts<'_>) -> String {
    let mut step = if counts.listed > 0 {
        let mut parts = Vec::new();
        if counts.listed > counts.by_name {
            parts.push(SECRET_FINDINGS_NEXT_STEP);
        }
        if counts.by_name > 0 {
            parts.push(SECRET_BY_NAME_NEXT_STEP);
        }
        parts.join(" ")
    } else if let Some(prefix) = counts.prefix.filter(|_| counts.scope_files == 0) {
        format!(
            "No indexed file is under {prefix}, so nothing was checked. Give path_prefix as a \
             file or folder relative to the repository root, such as src or src/config.py."
        )
    } else if counts.below > 0 {
        format!(
            "{} less likely masked value(s) in scope were left out by min_tier; call \
             secret_findings() without min_tier to list them.",
            counts.below
        )
    } else if counts.unscanned > 0 {
        format!(
            "No masked secret values in the scanned files in scope, but the secret detector could \
             not scan {} file(s) listed in unscanned_files: their whole content is shown \
             as '*' and no value in them was checked. Check those files by hand outside SymForge.",
            counts.unscanned
        )
    } else {
        SECRET_FINDINGS_NONE.to_string()
    };
    if counts.unverified > 0 {
        step.push_str(&format!(
            " {} file(s) in scope restored from the index snapshot are not verified since the \
             snapshot restore and were left out; they are listed again once a re-read verifies \
             them.",
            counts.unverified
        ));
    }
    step
}

#[derive(Debug, Default, Deserialize, Serialize, schemars::JsonSchema)]
pub struct SecretFindingsInput {
    /// Relative file or folder.
    #[serde(default)]
    pub path_prefix: Option<String>,
    /// Max rows (default 100, max 1000).
    #[schemars(with = "Option<u32>")]
    #[serde(
        default,
        deserialize_with = "crate::index_lifecycle::guidance::serde_input::lenient_u32"
    )]
    pub limit: Option<u32>,
    /// provider, likely or low (default).
    #[serde(default)]
    pub min_tier: Option<String>,
}

pub fn secret_findings_report(
    live: &crate::live_index::LiveIndex,
    repo_root: Option<&Path>,
    input: &SecretFindingsInput,
) -> Result<Value, String> {
    use crate::knowledge::masking::{MaskTier, classify_finding_path, mask_tier};
    let floor = match input.min_tier.as_deref() {
        None => MaskTier::Low,
        Some(label) => MaskTier::from_label(label).ok_or_else(|| {
            format!(
                "secret_findings: min_tier must be one of {}",
                MaskTier::ALL.map(MaskTier::label).join(", ")
            )
        })?,
    };
    let prefix = input.path_prefix.as_deref();
    let (scope_files, unverified) = live.secret_scope(prefix);
    let found = live.secret_findings(prefix);
    let unscanned: std::collections::BTreeSet<&str> = found
        .iter()
        .filter(|(_, mask)| mask.rule_id == crate::knowledge::INDETERMINATE_RULE_ID)
        .map(|(path, _)| *path)
        .collect();
    let (rows, below): (Vec<_>, Vec<_>) = found
        .into_iter()
        .filter(|(path, _)| !unscanned.contains(path))
        .map(|(path, mask)| (path, mask, mask_tier(path, mask)))
        .partition(|(_, _, tier)| *tier <= floor);
    let limit = input
        .limit
        .unwrap_or(SECRET_FINDINGS_DEFAULT_LIMIT)
        .clamp(1, SECRET_FINDINGS_MAX_LIMIT) as usize;
    let files = rows
        .iter()
        .map(|(path, _, _)| *path)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let findings: Vec<Value> = rows
        .iter()
        .take(limit)
        .map(|(path, mask, tier)| {
            json!({
                "path": path,
                "line": mask.line,
                "tier": tier.label(),
                "path_class": classify_finding_path(path).label(),
                "id": mask.finding_id,
                "rule_id": mask.rule_id,
                "key": mask.key_name.as_deref().unwrap_or(SECRET_FINDINGS_UNNAMED),
                "shape": mask.shape,
            })
        })
        .collect();
    let dismissed = repo_root.and_then(crate::knowledge::secret_dismissals::dismissal_count);
    Ok(json!({
        "total": rows.len(),
        "files": files,
        "findings": findings,
        "omitted_rows": rows.len().saturating_sub(limit),
        "below_min_tier": below.len(),
        "unscanned_count": unscanned.len(),
        "unscanned_files": unscanned.iter().take(limit).collect::<Vec<_>>(),
        "dismissed": dismissed,
        "next_step": secret_findings_next_step(&SecretFindingsCounts {
            listed: rows.len(),
            by_name: rows
                .iter()
                .filter(|(path, _, _)| crate::knowledge::sensitive_path_rule(path).is_some())
                .count(),
            below: below.len(),
            unscanned: unscanned.len(),
            scope_files,
            unverified,
            prefix: prefix.map(str::trim).filter(|prefix| !prefix.is_empty()),
        }),
    }))
}

fn secret_findings_value(
    live: &crate::live_index::LiveIndex,
    repo_root: Option<&Path>,
    input: &SecretFindingsInput,
    completeness: &mut CodeReadCompleteness,
) -> Result<Value, CodeBackendError> {
    let report =
        secret_findings_report(live, repo_root, input).map_err(CodeBackendError::invalid_args)?;
    completeness.omitted_rows = report["omitted_rows"].as_u64().unwrap_or(0) as usize;
    Ok(report)
}

fn protocol_tool_name(op: CodeReadOp) -> &'static str {
    match op {
        CodeReadOp::FileContext => "get_file_context",
        CodeReadOp::FileContent => "get_file_content",
        CodeReadOp::RepoMap => "get_repo_map",
        CodeReadOp::SymbolContext => "get_symbol_context",
        other => other.as_str(),
    }
}

fn push_symbol_group(
    groups: &mut Vec<Value>,
    path: &str,
    m: &crate::live_index::search::TextLineMatch,
) {
    let enclosing = m.enclosing_symbol.as_ref();
    let name = enclosing.map(|s| s.name.as_str());
    let start = enclosing.map(|s| s.line_range.0 + 1);
    let end = enclosing.map(|s| s.line_range.1 + 1);
    let existing = groups.iter_mut().find(|group| {
        group["path"] == path
            && group["enclosing_symbol"].as_str() == name
            && group["kind"].as_str() == enclosing.map(|s| s.kind.as_str())
            && group["line_start"].as_u64() == start.map(u64::from)
            && group["line_end"].as_u64() == end.map(u64::from)
    });
    if let Some(group) = existing {
        group["hits"] = json!(group["hits"].as_u64().unwrap_or(0) + 1);
        if let Some(lines) = group["lines"].as_array_mut() {
            lines.push(json!(m.line_number));
        }
        return;
    }
    groups.push(json!({
        "path": path,
        "enclosing_symbol": name,
        "kind": enclosing.map(|s| s.kind.as_str()),
        "line_start": start,
        "line_end": end,
        "lines": [m.line_number],
        "hits": 1,
    }));
}

fn validate_op_contract(
    op: CodeReadOp,
    kwargs: &mut Map<String, Value>,
) -> Result<Vec<String>, CodeBackendError> {
    let tool = protocol_tool_name(op);
    let mut notes: Vec<String> = drop_unused_context(op, kwargs).into_iter().collect();
    notes.extend(crate::protocol::tool_contract::drop_outside_mode(
        tool, kwargs,
    ));
    let settled = crate::index_lifecycle::guidance::argument_values::settle_values(tool, kwargs)
        .map_err(|refusal| {
            CodeBackendError::invalid_args(match near_name_hint(op, kwargs) {
                Some(hint) => format!("{} {hint}", refusal.text),
                None => refusal.text,
            })
        })?;
    notes.extend(settled.into_iter().map(|note| note.text));
    if let Err(refusal) = crate::protocol::tool_contract::apply_conditions(tool, kwargs) {
        return Err(CodeBackendError::invalid_args(refusal));
    }
    Ok(notes)
}

fn near_name_hint(op: CodeReadOp, kwargs: &Map<String, Value>) -> Option<String> {
    use crate::index_lifecycle::guidance::request_refusal::{capped_key, did_you_mean};

    let valid: Vec<&str> = op.descriptor().params.iter().map(|p| p.name).collect();
    let absent: Vec<&str> = valid
        .iter()
        .copied()
        .filter(|name| !kwargs.contains_key(*name))
        .collect();
    kwargs
        .keys()
        .filter(|key| !valid.contains(&key.as_str()))
        .find_map(|key| {
            did_you_mean(key, &absent).map(|near| {
                format!(
                    "\"{}\" is not an argument; did you mean \"{near}\"?",
                    capped_key(key)
                )
            })
        })
}

fn drop_unused_context(op: CodeReadOp, kwargs: &mut Map<String, Value>) -> Option<String> {
    let (controller, mode) = match op {
        CodeReadOp::FindReferences => ("mode", "implementations"),
        CodeReadOp::SearchText => ("group_by", "count"),
        _ => return None,
    };
    if kwargs.get(controller).and_then(Value::as_str) != Some(mode) {
        return None;
    }
    let given = kwargs.remove("context")?;
    let no_op = matches!(
        crate::index_lifecycle::guidance::serde_input::lenient_u32(given),
        Ok(None | Some(0))
    );
    (!no_op).then(|| format!("Ignored \"context\": not used when {controller} is \"{mode}\"."))
}

fn take_hit_context(kwargs: &mut Map<String, Value>) -> Result<usize, CodeBackendError> {
    kwargs
        .remove("context")
        .map_or(
            Ok(None),
            crate::index_lifecycle::guidance::serde_input::lenient_u32,
        )
        .map(|n| n.unwrap_or(0) as usize)
        .map_err(|e| CodeBackendError::invalid_args(e.to_string()))
}

fn attach_masked_note(row: &mut Value, live: &LiveIndex, path: &str, lines: (u32, u32)) {
    attach_masked_note_with_file(row, live, path, lines, None);
}

fn attach_masked_note_with_file(
    row: &mut Value,
    live: &LiveIndex,
    path: &str,
    lines: (u32, u32),
    additional_file: Option<&crate::live_index::IndexedFile>,
) {
    if let Some(note) = live
        .get_file(path)
        .or_else(|| additional_file.filter(|file| file.relative_path == path))
        .and_then(|file| {
            crate::knowledge::masking::masked_values_header(
                path,
                &file.content,
                file.masks(),
                Some(lines),
            )
        })
    {
        row["masked_secrets"] = json!(note);
    }
}

fn numbered_window<'a>(lines: impl Iterator<Item = (usize, &'a str)>) -> String {
    lines
        .map(|(number, text)| format!("{number}: {text}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn decode_op_args<T: serde::de::DeserializeOwned>(
    op: CodeReadOp,
    kwargs: Map<String, Value>,
    notes: &mut Vec<String>,
) -> Result<T, CodeBackendError> {
    let (decoded, dropped) = decode_op_args_and_drops(op, kwargs, notes)?;
    notes.extend(dropped_notes(dropped));
    Ok(decoded)
}

fn dropped_notes(dropped: Vec<DroppedArgument>) -> impl Iterator<Item = String> {
    dropped
        .into_iter()
        .map(|(name, reason)| format!("Ignored \"{name}\": {reason}; the default was used."))
}

fn decode_op_args_and_drops<T: serde::de::DeserializeOwned>(
    op: CodeReadOp,
    kwargs: Map<String, Value>,
    notes: &mut Vec<String>,
) -> Result<(T, Vec<DroppedArgument>), CodeBackendError> {
    use crate::index_lifecycle::guidance::request_refusal::{
        StrictError, capped_key, did_you_mean, unknown_arguments_refusal,
    };

    let valid: Vec<&str> = op.descriptor().params.iter().map(|p| p.name).collect();
    let given: Vec<&str> = valid
        .iter()
        .copied()
        .filter(|name| kwargs.contains_key(*name))
        .collect();
    let (outcome, dropped) = decode_dropping_unreadable::<T>(op, kwargs, notes)?;
    let absent: Vec<&str> = valid
        .iter()
        .copied()
        .filter(|name| !given.contains(name) || dropped.iter().any(|(param, _)| param == *name))
        .collect();
    match outcome {
        Ok((decoded, unknown)) => {
            let mut unmatched: Vec<String> = Vec::new();
            for key in &unknown {
                let shown = capped_key(&key.path());
                notes.push(match key.0.as_slice() {
                    [top] => match did_you_mean(top, &absent) {
                        Some(near) => {
                            format!(
                                "Ignored \"{shown}\": not an argument; did you mean \"{near}\"?"
                            )
                        }
                        None => {
                            unmatched.push(format!("\"{shown}\""));
                            continue;
                        }
                    },
                    [parent, ..] => format!(
                        "Ignored \"{shown}\": not a field of \"{}\".",
                        capped_key(parent)
                    ),
                    [] => format!("Ignored \"{shown}\": not an argument."),
                });
            }
            if !unmatched.is_empty() {
                let kind = if unmatched.len() == 1 {
                    "not an argument"
                } else {
                    "not arguments"
                };
                notes.push(format!(
                    "Ignored {}: {kind}; valid arguments: {}.",
                    unmatched.join(", "),
                    valid.join(", ")
                ));
            }
            Ok((decoded, dropped))
        }
        Err(StrictError::Unknown(unknown)) => {
            let valid: Vec<String> = valid.iter().map(|name| (*name).to_owned()).collect();
            Err(CodeBackendError::invalid_args(format!(
                "{} Signature: {}",
                unknown_arguments_refusal(op.as_str(), &unknown, &valid),
                op.signature_one_liner()
            )))
        }
        Err(StrictError::Decode(err)) => Err(CodeBackendError::invalid_args(format!(
            "{} Signature: {}",
            crate::index_lifecycle::guidance::request_refusal::decode_failure_text(
                op.as_str(),
                &err.to_string(),
                &[],
            ),
            op.signature_one_liner()
        ))),
    }
}

type StrictDecode<T> = Result<
    (
        T,
        Vec<crate::index_lifecycle::guidance::request_refusal::UnknownKey>,
    ),
    crate::index_lifecycle::guidance::request_refusal::StrictError,
>;

type DroppedArgument = (String, String);

fn decode_dropping_unreadable<T: serde::de::DeserializeOwned>(
    op: CodeReadOp,
    mut kwargs: Map<String, Value>,
    notes: &mut Vec<String>,
) -> Result<(StrictDecode<T>, Vec<DroppedArgument>), CodeBackendError> {
    use crate::index_lifecycle::guidance::request_refusal::{
        StrictError, decode_noting_unknown, redact_values,
    };

    let params = op.descriptor().params;
    let missing = |error: &StrictError| match error {
        StrictError::Decode(err) => err
            .to_string()
            .strip_prefix("missing field `")
            .and_then(|rest| rest.split('`').next())
            .map(str::to_owned),
        StrictError::Unknown(_) => None,
    };
    let outcome = decode_noting_unknown::<T>(Value::Object(kwargs.clone()));
    let Err(error) = &outcome else {
        return Ok((outcome, Vec::new()));
    };
    if let Some(name) = missing(error) {
        return Err(needs_argument(op, &name));
    }
    let optional: Vec<(String, &'static str)> = kwargs
        .keys()
        .filter_map(|key| match params.iter().find(|p| p.name == key) {
            Some(param) if param.required => None,
            Some(param) => Some((key.clone(), param.py_type)),
            None => Some((key.clone(), "")),
        })
        .collect();
    let mut base = kwargs.clone();
    for (name, _) in &optional {
        base.remove(name);
    }
    let base_outcome = match decode_noting_unknown::<T>(Value::Object(base.clone())) {
        Err(base_error) => {
            if let Some(name) = missing(&base_error) {
                return Err(needs_argument(op, &name));
            }
            cap_required_integers::<T>(op, &mut base, &mut kwargs, notes)
        }
        decoded => decoded,
    };
    match base_outcome {
        Ok((_, unknown)) => {
            for key in &unknown {
                if let [top] = key.0.as_slice() {
                    base.remove(top);
                }
            }
        }
        Err(_) => {
            if let Some(param) = params
                .iter()
                .find(|p| p.required && kwargs.get(p.name).is_some_and(|v| !fits(p.py_type, v)))
            {
                return Err(CodeBackendError::invalid_args(format!(
                    "\"{}\" is not {}. Signature: {}",
                    param.name,
                    py_type_phrase(param.py_type),
                    op.signature_one_liner()
                )));
            }
            return Ok((outcome, Vec::new()));
        }
    }
    let mut dropped = Vec::new();
    for (name, py_type) in optional {
        let Some(value) = kwargs.get(&name).cloned() else {
            continue;
        };
        if let Err(err) = decode_noting_unknown::<T>(Value::Object(with(&base, &name, &value))) {
            if let Some((used, sentence)) = within_integer_type::<T>(&base, &name, &value, false) {
                kwargs.insert(name, json!(used));
                notes.extend(sentence);
                continue;
            }
            kwargs.remove(&name);
            let reason = if !fits(py_type, &value) {
                format!("not {}", py_type_phrase(py_type))
            } else if let Some(min) = integer_of(&value)
                .filter(|n| *n < 0)
                .and_then(|n| lowest_integer::<T>(&base, &name, n))
            {
                format!("below its minimum of {min}")
            } else {
                match err {
                    StrictError::Decode(err) => redact_values(&err.to_string()),
                    StrictError::Unknown(unknown) => redact_values(&unknown.to_string()),
                }
            };
            dropped.push((name, reason));
        }
    }
    Ok((decode_noting_unknown::<T>(Value::Object(kwargs)), dropped))
}

fn cap_required_integers<T: serde::de::DeserializeOwned>(
    op: CodeReadOp,
    base: &mut Map<String, Value>,
    kwargs: &mut Map<String, Value>,
    notes: &mut Vec<String>,
) -> StrictDecode<T> {
    let mut trial = base.clone();
    let mut capped = Vec::new();
    for param in op.descriptor().params.iter().filter(|p| p.required) {
        if let Some(value) = trial.get(param.name).cloned()
            && let Some((used, sentence)) =
                within_integer_type::<T>(&trial, param.name, &value, true)
        {
            trial.insert(param.name.to_owned(), json!(used));
            capped.push((param.name, used, sentence));
        }
    }
    let outcome = crate::index_lifecycle::guidance::request_refusal::decode_noting_unknown::<T>(
        Value::Object(trial.clone()),
    );
    if outcome.is_ok() {
        for (name, used, sentence) in capped {
            kwargs.insert(name.to_owned(), json!(used));
            notes.extend(sentence);
        }
        *base = trial;
    }
    outcome
}

fn with(base: &Map<String, Value>, name: &str, value: &Value) -> Map<String, Value> {
    let mut trial = base.clone();
    trial.insert(name.to_owned(), value.clone());
    trial
}

fn takes<T: serde::de::DeserializeOwned>(
    base: &Map<String, Value>,
    name: &str,
    value: Value,
) -> bool {
    crate::index_lifecycle::guidance::request_refusal::decode_noting_unknown::<T>(Value::Object(
        with(base, name, &value),
    ))
    .is_ok()
}

fn integer_of(value: &Value) -> Option<i128> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from)),
        Value::String(text) => text.trim().parse::<i128>().ok(),
        _ => None,
    }
}

fn lowest_integer<T: serde::de::DeserializeOwned>(
    base: &Map<String, Value>,
    name: &str,
    number: i128,
) -> Option<i64> {
    let decodes =
        |bound: i128| i64::try_from(bound).is_ok_and(|bound| takes::<T>(base, name, json!(bound)));
    let (mut rejected, mut accepted) = (number.max(i128::from(i64::MIN)), 0i128);
    if !decodes(accepted) {
        return None;
    }
    if decodes(rejected) {
        if rejected == number {
            return None;
        }
        accepted = rejected;
    }
    while accepted - rejected > 1 {
        let middle = rejected + (accepted - rejected) / 2;
        if decodes(middle) {
            accepted = middle;
        } else {
            rejected = middle;
        }
    }
    i64::try_from(accepted).ok()
}

fn within_integer_type<T: serde::de::DeserializeOwned>(
    base: &Map<String, Value>,
    name: &str,
    value: &Value,
    negative_to_zero: bool,
) -> Option<(u64, Option<String>)> {
    let number = integer_of(value)?;
    let decodes = |bound: u64| takes::<T>(base, name, json!(bound));
    let max = if number < 0 {
        (negative_to_zero && !takes::<T>(base, name, json!(-1)) && decodes(0))
            .then_some(u64::MAX)?
    } else {
        let requested = u64::try_from(number).unwrap_or(u64::MAX);
        let (mut accepted, mut rejected) = (0u64, requested);
        if !decodes(accepted) {
            return None;
        }
        if decodes(rejected) {
            if i128::from(requested) == number {
                return None;
            }
            accepted = rejected;
        }
        while rejected - accepted > 1 {
            let middle = accepted + (rejected - accepted) / 2;
            if decodes(middle) {
                accepted = middle;
            } else {
                rejected = middle;
            }
        }
        accepted
    };
    let (used, sentence) =
        crate::index_lifecycle::guidance::argument_values::clamped(name, number, 0, max);
    Some((
        used,
        (number < 0 || max < crate::index_lifecycle::guidance::argument_values::BEYOND_ANY_INDEX)
            .then_some(sentence),
    ))
}

/// Names matching files a default filter left out, and the arguments that add them.
/// A class the caller excluded needs no note.
fn left_out_note(
    live: &LiveIndex,
    input: &crate::protocol::tools::SearchTextInput,
    files: &[String],
) -> Option<String> {
    const LISTED: usize = 3;
    let mut left_out = Vec::new();
    let mut arguments = BTreeSet::new();
    for path in files {
        let Some(class) = live.get_file(path).map(|file| file.classification) else {
            continue;
        };
        let personal = crate::live_index::query::is_personal_tooling_path(path);
        let hiding: Vec<_> = [
            (
                class.is_generated,
                input.include_generated,
                "include_generated=True",
            ),
            (
                class.is_vendor || crate::live_index::query::is_vendor_path(path),
                input.include_vendor,
                "include_vendor=True",
            ),
            (
                class.is_test && input.include_tests == Some(false),
                input.include_tests,
                "include_tests=True",
            ),
            (
                personal,
                input.include_personal_tooling,
                "include_personal_tooling=True",
            ),
        ]
        .into_iter()
        .filter(|(applies, given, _)| *applies && *given != Some(true))
        .collect();
        if hiding.iter().all(|(_, given, _)| given.is_none()) {
            left_out.push(path.as_str());
            arguments.extend(hiding.into_iter().map(|(_, _, argument)| argument));
        }
    }
    let more = match left_out.len().saturating_sub(LISTED) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    (!left_out.is_empty()).then(|| {
        format!(
            "{} matching file(s) left out: {}{more}. To include: {}.",
            left_out.len(),
            left_out[..left_out.len().min(LISTED)].join(", "),
            arguments.into_iter().collect::<Vec<_>>().join(", "),
        )
    })
}

const SKIPPED_CLASSES_SERVED: &str = "Rows matched after including generated or vendored files.";

fn needs_argument(op: CodeReadOp, name: &str) -> CodeBackendError {
    CodeBackendError::invalid_args(format!(
        "{} needs \"{name}\". Signature: {}",
        op.as_str(),
        op.signature_one_liner()
    ))
}

fn py_type_phrase(py_type: &str) -> String {
    let base = py_type.split(" | ").next().unwrap_or(py_type);
    match base.split('[').next().unwrap_or(base) {
        "int" => "an integer".to_owned(),
        "bool" => "a boolean".to_owned(),
        "str" => "a string".to_owned(),
        "list" => match base.strip_prefix("list[").and_then(|s| s.strip_suffix(']')) {
            Some("str") => "a list of strings".to_owned(),
            Some("dict") => "a list of dicts".to_owned(),
            _ => "a list".to_owned(),
        },
        "dict" => "a dict".to_owned(),
        other => format!("a {other}"),
    }
}

fn fits(py_type: &str, value: &Value) -> bool {
    match py_type.split(" | ").next().unwrap_or(py_type) {
        "str" => value.is_string(),
        "int" => {
            value.is_i64()
                || value.is_u64()
                || value
                    .as_str()
                    .is_some_and(|s| s.trim().parse::<i128>().is_ok())
        }
        "bool" => value.is_boolean(),
        "list[str]" => value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string)),
        "list[dict]" => value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_object)),
        base if base.starts_with("list") => value.is_array(),
        _ => true,
    }
}

fn symbol_diff_view_to_json(
    view: &crate::index_lifecycle::guidance::changes::SymbolDiffView,
) -> Value {
    let files: Vec<Value> = view
        .files
        .iter()
        .map(|f| {
            json!({
                "path": f.path,
                "added": f.added,
                "removed": f.removed,
                "modified": f.modified,
                "withheld": f.withheld,
            })
        })
        .collect();
    json!({
        "base": view.base,
        "target": view.target,
        "added_count": view.added_count,
        "removed_count": view.removed_count,
        "modified_count": view.modified_count,
        "withheld_count": view.withheld_count,
        "files": files,
    })
}

// A target path disambiguates the relationship, not the caller's directory.
// Exact targets restrict caller languages; name-based lookups do not.
fn withheld_reference_corpus(
    live: &LiveIndex,
    catalog: &crate::live_index::search::CodeModeWithheld,
    target_language: Option<crate::domain::LanguageId>,
    exclude_path: Option<&str>,
) -> std::collections::HashSet<String> {
    catalog
        .manifest
        .iter()
        .filter_map(|&i| {
            let entry = live.manifest_entries.get(i)?;
            let path = entry.path.normalized_utf8.as_deref()?;
            let language = entry.language.as_ref()?;
            (exclude_path != Some(path)
                && language.is_code_language()
                && target_language.as_ref().is_none_or(|target| {
                    crate::live_index::query::import_languages_compatible(language, target)
                }))
            .then(|| path.to_owned())
        })
        .collect()
}

fn note_withheld<'a>(
    completeness: &mut CodeReadCompleteness,
    already_listed: &BTreeSet<String>,
    generation: &PublishedGeneration,
    paths: impl IntoIterator<Item = &'a str>,
) {
    let mut paths: Vec<&str> = paths.into_iter().collect();
    completeness.withheld_files = paths.len();
    let remaining =
        crate::live_index::search::WITHHELD_PATHS_LISTED.saturating_sub(already_listed.len());
    paths.retain(|path| !already_listed.contains(*path));
    paths.sort_unstable();
    paths.dedup();
    paths.truncate(remaining);
    if paths.is_empty() {
        return;
    }
    let wanted: HashSet<&str> = paths.iter().copied().collect();
    let live = &generation.live;
    let dispositions: std::collections::HashMap<&str, &crate::domain::FileDisposition> =
        code_mode_withheld(generation)
            .manifest
            .iter()
            .filter_map(|&i| live.manifest_entries.get(i))
            .filter_map(|entry| Some((entry.path.normalized_utf8.as_deref()?, &entry.disposition)))
            .filter(|(path, _)| wanted.contains(path))
            .collect();
    completeness.withheld_listed = paths
        .into_iter()
        .map(|path| {
            crate::live_index::search::withheld_entry(live, path, dispositions.get(path).copied())
        })
        .collect();
}

fn code_mode_withheld(
    generation: &PublishedGeneration,
) -> &crate::live_index::search::CodeModeWithheld {
    generation
        .code_mode_withheld
        .get_or_init(|| crate::live_index::search::build_code_mode_withheld(&generation.live))
}

fn search_refusal_predicate(generation: &PublishedGeneration) -> impl Fn(&str) -> bool + '_ {
    let catalog = code_mode_withheld(generation);
    let live = &*generation.live;
    move |path| {
        catalog.known_refusal(path).unwrap_or_else(|| {
            crate::live_index::search::path_refused_without_catalog(
                live,
                &crate::live_index::query::normalize_path_query(path),
            )
        })
    }
}

fn exact_metadata_only_search_file<'a>(
    live: &'a LiveIndex,
    input: &crate::protocol::tools::SearchTextInput,
    options: &crate::live_index::search::TextSearchOptions,
    refuse: &dyn Fn(&str) -> bool,
) -> Option<(String, &'a crate::domain::CatalogEntry)> {
    let path_prefix = input
        .path_prefix
        .as_deref()
        .map(crate::index_lifecycle::guidance::read_gate::normalize_requested_path)
        .filter(|path| !path.is_empty());
    let exact_glob = options
        .glob
        .as_deref()
        .map(str::trim)
        .filter(|pattern| {
            !pattern.is_empty()
                && !pattern.starts_with('!')
                && !pattern.ends_with('/')
                && !pattern.contains('*')
                && !pattern.contains('?')
                && !pattern.contains('[')
                && !pattern.contains('{')
                && !pattern.contains('}')
        })
        .and_then(|pattern| {
            crate::live_index::search::text_glob_matcher(pattern)
                .ok()
                .flatten()
        });
    if path_prefix.is_none() && exact_glob.is_none() {
        return None;
    }
    let mut candidates = live.manifest_entries.iter().filter(|entry| {
        let Some(path) = entry.path.normalized_utf8.as_deref() else {
            return false;
        };
        if !matches!(
            &entry.disposition,
            crate::domain::FileDisposition::MetadataOnly {
                reason: crate::domain::MetadataOnlyReason::Lockfile
            }
        ) {
            return false;
        }
        let prefix_matches = path_prefix.as_ref().is_none_or(|prefix| prefix == path);
        let glob_matches = exact_glob
            .as_ref()
            .is_none_or(|matcher| matcher.is_match(path));
        prefix_matches && glob_matches
    });
    let entry = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    let path = entry.path.normalized_utf8.as_deref()?.to_string();
    if live.get_file(&path).is_some()
        || path_prefix.as_ref().is_some_and(|prefix| {
            !matches!(
                &options.path_scope,
                crate::live_index::search::PathScope::Prefix(scoped) if scoped == prefix
            )
        })
    {
        return None;
    }
    if !options.path_scope.matches(&path)
        || !options
            .search_scope
            .allows_targets(&entry.classification, None)
        || !options.noise_policy.allows(&entry.classification)
        || (!options.include_personal_tooling
            && crate::live_index::query::is_personal_tooling_path(&path))
        || options
            .language_filter
            .as_ref()
            .is_some_and(|language| entry.language.as_ref() != Some(language))
        || !crate::live_index::search::compile_text_glob_filters(options)
            .is_ok_and(|globs| globs.matches(&path))
        || refuse(&path)
    {
        return None;
    }
    Some((path, entry))
}

fn check_secret_or_scope_refusal(live: &LiveIndex, norm_path: &str) -> Option<String> {
    if let Some(scope_err) =
        crate::index_lifecycle::guidance::read_gate::hard_scope_refusal(norm_path)
    {
        return Some(scope_err);
    }
    crate::index_lifecycle::guidance::read_gate::refuse_by_policy_with(live, norm_path)
}

const SHOWN_DEFINITIONS: usize = 5;

pub(crate) const NO_FILES_INDEXED: &str = "the index holds no files for this root";

type DefinitionsNote = (String, usize, Option<(String, bool)>);
const NEAR_MATCHES: usize = 3;

fn rank_definition_paths(live: &LiveIndex, paths: &mut [String]) {
    paths.sort_by_cached_key(|path| {
        let tier = live.get_file(path).map_or(2, |file| {
            let class = file.classification;
            if class.is_vendor || class.is_generated {
                2
            } else if class.is_test {
                1
            } else {
                0
            }
        });
        (tier, path.matches('/').count(), path.clone())
    });
}

fn readable_first(
    locations: Vec<(String, u32)>,
    shown: usize,
    mut is_refused: impl FnMut(&str) -> bool,
) -> Vec<(String, u32)> {
    let mut verdicts = std::collections::HashMap::<String, bool>::new();
    let mut readable = Vec::with_capacity(shown);
    let mut refused = Vec::new();
    for location in locations {
        if readable.len() == shown {
            break;
        }
        let refused_here = match verdicts.get(&location.0) {
            Some(verdict) => *verdict,
            None => {
                let verdict = is_refused(&location.0);
                verdicts.insert(location.0.clone(), verdict);
                verdict
            }
        };
        if refused_here {
            refused.push(location);
        } else {
            readable.push(location);
        }
    }
    let room = shown - readable.len();
    readable.extend(refused.into_iter().take(room));
    readable
}

fn ranked_definitions(
    live: &LiveIndex,
    name: &str,
    kind: Option<&str>,
    symbol_line: Option<u32>,
) -> Vec<(String, u32)> {
    let mut paths =
        crate::index_lifecycle::guidance::reference_read::symbol_candidate_paths(live, name);
    rank_definition_paths(live, &mut paths);
    let mut definitions = Vec::new();
    for path in paths {
        let Some(file) = live.get_file(&path) else {
            continue;
        };
        let mut lines = match resolve_symbol_selector(file, name, kind, symbol_line) {
            SymbolSelectorMatch::Selected(_, symbol) => vec![symbol.line_range.0],
            SymbolSelectorMatch::Ambiguous(lines) => lines,
            SymbolSelectorMatch::NotFound => Vec::new(),
        };
        lines.sort_unstable();
        definitions.extend(lines.into_iter().map(|line| (path.clone(), line + 1)));
    }
    definitions
}

fn definitions_note(
    name: &str,
    total: usize,
    shown: usize,
    single_file: Option<&str>,
    one_line: bool,
) -> String {
    let mut note = format!("\"{name}\" has {total} definitions");
    if let Some(path) = single_file {
        note.push_str(&format!(" in {path}"));
    }
    if shown < total {
        note.push_str(&format!("; showing {shown}"));
        if single_file.is_none() {
            note.push_str(" (source first, then tests, then vendor)");
        }
    }
    note.push_str(match single_file {
        Some(_) if one_line => ".",
        Some(_) => ". Pass symbol_line= to choose.",
        None => ". Pass path= to choose.",
    });
    note
}

fn listed_with_more(items: &[String]) -> String {
    let mut listed: Vec<String> = items.iter().take(NEAR_MATCHES).cloned().collect();
    if items.len() > NEAR_MATCHES {
        listed.push(format!("+{} more", items.len() - NEAR_MATCHES));
    }
    listed.join(", ")
}

fn near_symbols(generation: &PublishedGeneration, name: &str) -> Vec<String> {
    if crate::knowledge::guard_query(name).is_err() {
        return Vec::new();
    }
    let refused = search_refusal_predicate(generation);
    let searched = serde_json::from_value(json!({"query": name, "limit": NEAR_MATCHES}))
        .ok()
        .and_then(|input| {
            crate::index_lifecycle::guidance::search::execute_symbol_search_for_code_mode(
                &generation.live,
                &input,
                &refused,
            )
            .ok()
        })
        .map(|exec| {
            exec.result
                .hits
                .iter()
                .take(NEAR_MATCHES)
                .map(|hit| format!("{} ({}:{})", hit.name, hit.path, hit.line))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !searched.is_empty() {
        return searched;
    }
    let mut close: Vec<(usize, &str, &str, u32)> = Vec::new();
    for (path, file) in generation.live.all_files() {
        if refused(path) {
            continue;
        }
        for symbol in &file.symbols {
            if let Some(distance) = crate::index_lifecycle::guidance::edit_body::bounded_levenshtein(
                name,
                &symbol.name,
                2,
            ) {
                close.push((distance, &symbol.name, path, symbol.line_range.0 + 1));
            }
        }
    }
    close.sort_unstable();
    close.dedup();
    close
        .into_iter()
        .take(NEAR_MATCHES)
        .map(|(_, symbol, path, line)| format!("{symbol} ({path}:{line})"))
        .collect()
}

fn filter_suffix(kind: Option<&str>, symbol_line: Option<u32>) -> String {
    let filters: Vec<String> = kind
        .map(|kind| format!("kind={kind}"))
        .into_iter()
        .chain(symbol_line.map(|line| format!("symbol_line={line}")))
        .collect();
    if filters.is_empty() {
        String::new()
    } else {
        format!(" ({})", filters.join(", "))
    }
}

fn with_near(message: String, near: &[String]) -> String {
    if near.is_empty() {
        message
    } else {
        format!("{message}. Near: {}", near.join(", "))
    }
}

fn symbol_not_found(
    generation: &PublishedGeneration,
    name: &str,
    message: String,
) -> CodeBackendError {
    CodeBackendError::refusal(
        "not_found",
        with_near(message, &near_symbols(generation, name)),
    )
}

fn near_paths(generation: &PublishedGeneration, path: &str) -> Vec<String> {
    let refused = search_refusal_predicate(generation);
    crate::index_lifecycle::guidance::file_read::suggest_similar_files(&generation.live, path)
        .into_iter()
        .filter(|candidate| !refused(candidate))
        .take(NEAR_MATCHES)
        .collect()
}

fn file_not_found(generation: &PublishedGeneration, path: &str) -> CodeBackendError {
    CodeBackendError::refusal(
        "not_found",
        crate::index_lifecycle::guidance::file_read::not_found_file_with_suggestions(
            path,
            &near_paths(generation, path),
        ),
    )
}

/// Direct refusals may gather bounded evidence, but never release refused bytes.
fn direct_read_refusal(live: &LiveIndex, path: &str) -> Option<CodeBackendError> {
    use crate::index_lifecycle::guidance::read_gate;

    if let Some(message) = read_gate::hard_scope_refusal(path) {
        return Some(CodeBackendError::refusal("policy_withheld", message));
    }
    let mut withheld = Vec::new();
    let mut record = |meta| withheld.push(meta);
    let refusal =
        read_gate::refuse_by_policy_naming_lines_with(live, path, &mut record).or_else(|| {
            let file = live.get_file(path)?;
            read_gate::classify_admitted_bytes_with(path, &file.content, &mut record)
        });
    refusal.map(|message| CodeBackendError {
        kind: "policy_withheld".to_string(),
        message,
        withheld,
        notes: Vec::new(),
        receipt: None,
    })
}

fn check_bytes_admission(norm_path: &str, bytes: &[u8]) -> Option<String> {
    let mut noop = |_meta| {};
    crate::index_lifecycle::guidance::read_gate::classify_admitted_bytes_with(
        norm_path, bytes, &mut noop,
    )
}

/// Synchronous HTTP client wrapper routing `CodeReadOp` calls over a warm local
/// SymForge daemon (`POST /v1/sessions/{session_id}/code-query`).
pub struct DaemonCodeBackend {
    handle: tokio::runtime::Handle,
    session: crate::daemon::DaemonSessionClient,
    project_override: Option<String>,
    default_project: Option<String>,
    owns_session: bool,
    closed: Mutex<bool>,
}

impl DaemonCodeBackend {
    /// Creates a borrowed backend over an existing shared `DaemonSessionClient`.
    /// Dropping this backend NEVER closes the underlying daemon session.
    #[must_use]
    pub fn new(
        handle: tokio::runtime::Handle,
        session: crate::daemon::DaemonSessionClient,
        project_override: Option<String>,
    ) -> Self {
        Self::new_borrowed(handle, session, project_override)
    }

    /// Creates a borrowed backend over an existing shared `DaemonSessionClient`
    /// (used by MCP `SymForgeServer::code_execute_tool`).
    #[must_use]
    pub fn new_borrowed(
        handle: tokio::runtime::Handle,
        session: crate::daemon::DaemonSessionClient,
        project_override: Option<String>,
    ) -> Self {
        Self {
            handle,
            session,
            project_override,
            default_project: None,
            owns_session: false,
            closed: Mutex::new(false),
        }
    }

    /// Creates an ephemeral backend that owns its `DaemonSessionClient` (used by
    /// one-shot CLI invocations) and closes the session on drop or `close_best_effort`.
    #[must_use]
    pub fn new_ephemeral(
        handle: tokio::runtime::Handle,
        session: crate::daemon::DaemonSessionClient,
        project_override: Option<String>,
    ) -> Self {
        Self {
            handle,
            session,
            project_override,
            default_project: None,
            owns_session: true,
            closed: Mutex::new(false),
        }
    }

    pub(crate) fn with_default_project(mut self, project: Option<String>) -> Self {
        self.default_project = project;
        self
    }

    pub fn close_best_effort(&self) {
        if !self.owns_session {
            return;
        }
        let mut guard = self.closed.lock();
        if *guard {
            return;
        }
        *guard = true;
        let session = self.session.clone();
        let _ = self.handle.block_on(async move {
            tokio::time::timeout(std::time::Duration::from_secs(2), session.close()).await
        });
    }
}

impl Drop for DaemonCodeBackend {
    fn drop(&mut self) {
        if self.owns_session {
            self.close_best_effort();
        }
    }
}
impl CodeReadBackend for DaemonCodeBackend {
    fn execute_op(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
    ) -> Result<Value, CodeBackendError> {
        self.execute_op_with_completeness(op, kwargs, &BTreeSet::new())
            .map(|result| result.value)
    }

    fn execute_op_with_completeness(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
        already_listed: &BTreeSet<String>,
    ) -> Result<CodeReadResult, CodeBackendError> {
        let req = DaemonCodeQueryRequest {
            op,
            kwargs,
            project: self.project_override.clone(),
            default_project: self.default_project.clone(),
            already_listed: already_listed.clone(),
            timeout_ms: None,
        };
        let session = self.session.clone();
        self.handle.block_on(async move {
            session
                .call_code_query_with_completeness(&req)
                .await
                .map_err(|e| CodeBackendError::refusal("daemon_transport", e.to_string()))
        })?
    }

    fn execute_op_with_deadline(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
        already_listed: &BTreeSet<String>,
        deadline: Instant,
    ) -> Result<CodeReadResult, CodeBackendError> {
        let timeout = deadline.saturating_duration_since(Instant::now());
        let timeout_error =
            || CodeBackendError::refusal("timeout", "code query exceeded its wall-clock deadline");
        if timeout.is_zero() {
            return Err(timeout_error());
        }
        let req = DaemonCodeQueryRequest {
            op,
            kwargs,
            project: self.project_override.clone(),
            default_project: self.default_project.clone(),
            already_listed: already_listed.clone(),
            timeout_ms: Some(
                u64::try_from(timeout.as_millis().saturating_add(1)).unwrap_or(u64::MAX),
            ),
        };
        let session = self.session.clone();
        self.handle.block_on(async move {
            tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                session.call_code_query_with_completeness(&req),
            )
            .await
            .map_err(|_| timeout_error())?
            .map_err(|error| CodeBackendError::refusal("daemon_transport", error.to_string()))
        })?
    }
}

#[cfg(test)]
mod refusal_predicate_tests {
    use super::*;
    use crate::domain::FileDisposition;
    use crate::live_index::store::{SnapshotVerifyReport, SnapshotVerifyState};

    #[test]
    fn direct_reads_answer_secret_by_name_files_and_refuse_only_internals() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join(".env"), "NAME=placeholder\n").unwrap();
        std::fs::write(repo.path().join("plain.rs"), "fn plain() {}\n").unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        let live = shared.read();
        assert!(direct_read_refusal(&live, ".env").is_none());
        assert!(direct_read_refusal(&live, "plain.rs").is_none());
        assert!(
            direct_read_refusal(&live, ".git/config")
                .unwrap()
                .withheld
                .is_empty()
        );
    }

    #[test]
    fn a_pending_new_file_asked_for_by_path_is_refused_with_the_note() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("lib.rs"), "fn ready() {}\n").unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        std::fs::write(repo.path().join("new.rs"), "fn added() {}\n").unwrap();
        shared.mark_pending(shared.current_project_generation(), ["new.rs"]);
        let backend = LocalCodeBackend::new(
            Arc::clone(&shared),
            Some(repo.path().to_path_buf()),
            "repo",
            None,
        );

        let error = backend
            .execute_op_with_completeness(
                CodeReadOp::FileContext,
                serde_json::json!({"path": "new.rs"})
                    .as_object()
                    .unwrap()
                    .clone(),
                &BTreeSet::new(),
            )
            .expect_err("new.rs is not published");

        assert!(
            error
                .notes
                .iter()
                .any(|note| note.contains("catching up: 1 changed")),
            "{:?}",
            error.notes
        );
    }

    #[test]
    fn a_path_that_settles_during_the_read_keeps_the_note() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("lib.rs"), "fn ready() {}\n").unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        shared.mark_pending(shared.current_project_generation(), ["lib.rs"]);

        let answer = read_noting_pending(&shared, || {
            shared.settle_pending("lib.rs");
            execute_op_on_generation(
                CodeReadOp::SearchSymbols,
                serde_json::json!({"query": "ready"})
                    .as_object()
                    .unwrap()
                    .clone(),
                &BTreeSet::new(),
                &shared.published_generation(),
                &shared.published_source_set(),
                Some(repo.path()),
                "repo",
                &|_| {},
            )
        })
        .expect("read");

        assert!(answer.notes.iter().any(|note| note.contains("catching up")));
    }

    #[test]
    fn snapshot_pair_pins_a_generation_only_once_it_is_ready() {
        let repo = tempfile::tempdir().unwrap();
        let path = repo.path().join("lib.rs");
        let original = b"fn ready() {}\n";
        let changed = b"fn moved() {}\n";
        let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::write(&path, original).unwrap();
        let restore_stamp = || {
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(stamp)
                .unwrap();
        };
        restore_stamp();
        assert_eq!(original.len(), changed.len());
        let shared = LiveIndex::load(repo.path()).unwrap();
        let settled = std::mem::replace(
            &mut shared.write().snapshot_verify_state,
            SnapshotVerifyState::Pending,
        );
        let backend = LocalCodeBackend::new(
            Arc::clone(&shared),
            Some(repo.path().to_path_buf()),
            "repo",
            None,
        );
        let (loading, _) = backend.snapshot_pair().unwrap();
        assert_eq!(loading.live.index_state(), IndexState::Loading);
        assert!(backend.pinned_snapshot.lock().is_none());

        shared.write().snapshot_verify_state = settled;
        let (ready, _) = backend.snapshot_pair().unwrap();
        assert_eq!(ready.live.index_state(), IndexState::Ready);
        let pinned = backend
            .pinned_snapshot
            .lock()
            .as_ref()
            .map(|pair| Arc::clone(&pair.0));
        assert!(pinned.is_some_and(|pinned| Arc::ptr_eq(&pinned, &ready)));

        use crate::protocol::result_status::AnswerFreshnessState;

        let read = || {
            let args = json!({"path": "lib.rs"}).as_object().unwrap().clone();
            let result = backend
                .execute_op_with_completeness(CodeReadOp::FileContent, args, &BTreeSet::new())
                .unwrap();
            assert!(
                result.value["content"]
                    .as_str()
                    .unwrap()
                    .contains("fn ready() {}")
            );
            let source = result.receipt.project().expect("pinned project receipt");
            assert_eq!(source.generation, ready.publication_generation);
            source.freshness.as_ref().expect("answer freshness").state
        };
        assert_eq!(read(), AnswerFreshnessState::Current);

        std::fs::write(&path, changed).unwrap();
        restore_stamp();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), stamp);
        assert_eq!(read(), AnswerFreshnessState::Unconfirmed);

        std::fs::remove_file(&path).unwrap();
        assert_eq!(read(), AnswerFreshnessState::Unconfirmed);

        std::fs::write(&path, original).unwrap();
        restore_stamp();
        std::fs::rename(&path, repo.path().join("renamed.rs")).unwrap();
        assert_eq!(read(), AnswerFreshnessState::Unconfirmed);

        std::fs::write(&path, original).unwrap();
        restore_stamp();
        let mut replacement = tempfile::NamedTempFile::new_in(repo.path()).unwrap();
        std::io::Write::write_all(&mut replacement, changed).unwrap();
        replacement.as_file().set_modified(stamp).unwrap();
        replacement.persist(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), stamp);
        assert_eq!(read(), AnswerFreshnessState::Unconfirmed);

        shared.reload(repo.path()).unwrap();
        assert!(
            shared.published_generation().publication_generation > ready.publication_generation
        );
        assert_eq!(read(), AnswerFreshnessState::Unconfirmed);
    }

    #[test]
    fn exact_disk_fallback_receipt_does_not_expose_a_masked_value() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src/lib.rs"), "fn ready() {}\n").unwrap();
        let backend = LocalCodeBackend::open_read_only(repo.path()).unwrap();
        let (pinned, _) = backend.snapshot_pair().unwrap();
        let synthetic = ["sk", "proj", &"0123456789".repeat(5)].join("-");
        let key = ["OPENAI_API", "_KEY"].concat();
        std::fs::write(repo.path().join("src/.env"), format!("{key}={synthetic}\n")).unwrap();
        assert!(pinned.live.get_file("src/.env").is_none());

        let result = backend
            .execute_op_with_completeness(
                CodeReadOp::FileContent,
                json!({"path": "src/.env"}).as_object().unwrap().clone(),
                &BTreeSet::new(),
            )
            .unwrap();
        let rendered = result.value["content"].as_str().unwrap();
        assert!(!rendered.contains(&synthetic));
        assert!(rendered.contains(&"*".repeat(synthetic.len())));
        assert!(
            !serde_json::to_string(&result.receipt)
                .unwrap()
                .contains(&synthetic)
        );
        let project = result.receipt.project().expect("disk read root receipt");
        assert_eq!(project.generation, pinned.publication_generation);
        assert_eq!(project.freshness.as_ref().unwrap().scope, "disk_file");
    }

    #[test]
    fn local_script_refuses_the_rebound_project_on_first_or_refreshed_read() {
        let original = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::write(original.path().join("lib.rs"), "fn original() {}\n").unwrap();
        std::fs::write(other.path().join("lib.rs"), "fn other() {}\n").unwrap();
        let shared = LiveIndex::load(original.path()).unwrap();
        let initial_generation = shared.current_project_generation();
        let backend = LocalCodeBackend::new(
            Arc::clone(&shared),
            Some(original.path().to_path_buf()),
            "repo",
            None,
        )
        .for_project_binding(Arc::new(Mutex::new(LocalCodeBinding {
            generation: initial_generation,
            state_dir: None,
        })));
        let (pinned, _) = backend.snapshot_pair().unwrap();
        shared.reload(other.path()).unwrap();
        assert!(Arc::ptr_eq(&backend.snapshot_pair().unwrap().0, &pinned));
        backend.invalidate_cached_generation();
        assert!(matches!(
            backend.snapshot_pair(),
            Err(error) if error.kind == "project_routing"
        ));
        shared.reload(original.path()).unwrap();
        assert!(matches!(
            backend.snapshot_pair(),
            Err(error) if error.kind == "project_routing"
        ));
    }

    #[test]
    fn get_symbol_without_path_fills_its_slots_with_readable_definitions_first() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("held.rs"), "pub fn cb() {}\n").unwrap();
        std::fs::create_dir_all(repo.path().join("p")).unwrap();
        for name in ["b", "c", "d", "e", "f"] {
            std::fs::write(repo.path().join(format!("p/{name}.rs")), "pub fn cb() {}\n").unwrap();
        }
        let shared = LiveIndex::load(repo.path()).unwrap();
        shared.write().snapshot_verify_state = SnapshotVerifyState::Completed(
            SnapshotVerifyReport::from_mismatched_paths(vec!["held.rs".to_string()])
                .with_unverified(std::collections::BTreeMap::from([(
                    "held.rs".to_string(),
                    "it could not be read".to_string(),
                )])),
        );
        let rows = run_named_op(&shared, "get_symbol", json!({"name": "cb"}));
        let paths: Vec<&str> = rows
            .value
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths,
            ["p/b.rs", "p/c.rs", "p/d.rs", "p/e.rs", "p/f.rs"],
            "{}",
            rows.value
        );
    }

    #[test]
    fn get_symbol_policy_refuses_an_exact_symbol_retained_in_withheld_metadata() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(
            repo.path().join("src/held.rs"),
            "pub fn withheld_only_symbol() {}\n",
        )
        .unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        {
            let mut live = shared.write();
            let entry = live
                .manifest_entries
                .iter_mut()
                .find(|entry| entry.path.normalized_utf8.as_deref() == Some("src/held.rs"))
                .unwrap();
            entry.disposition = FileDisposition::HardSkip {
                reason: crate::domain::HardSkipReason::PerFileCeiling,
            };
            live.snapshot_verify_state = SnapshotVerifyState::Completed(
                SnapshotVerifyReport::from_mismatched_paths(vec!["src/held.rs".to_string()])
                    .with_unverified(std::collections::BTreeMap::from([(
                        "src/held.rs".to_string(),
                        "it could not be read".to_string(),
                    )])),
            );
        }
        let result = run_named_op(
            &shared,
            "get_symbol",
            json!({"name": "withheld_only_symbol"}),
        );
        let row = &result.value[0];
        assert_eq!(row["path"], "src/held.rs", "{result:?}");
        assert_eq!(row["refusal"], "policy_withheld", "{result:?}");
        assert!(row["source"].is_null(), "{result:?}");
        assert!(row["withheld_reason"].as_str().is_some(), "{result:?}");
    }

    #[test]
    fn get_symbol_treats_withheld_config_as_incomplete_but_true_misses_as_not_found() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("config")).unwrap();
        std::fs::File::create(repo.path().join("config/settings.json"))
            .unwrap()
            .set_len(crate::domain::index::METADATA_ONLY_BYTES + 1)
            .unwrap();
        std::fs::write(repo.path().join("lib.rs"), "pub fn visible() {}\n").unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        assert!(shared.read().get_file("config/settings.json").is_none());

        let incomplete = run_named_op(
            &shared,
            "get_symbol",
            json!({"name": "unindexed_config_symbol"}),
        );
        assert_eq!(
            incomplete.value[0]["refusal"], "incomplete",
            "{incomplete:?}"
        );
        assert_eq!(incomplete.completeness.withheld_files, 1, "{incomplete:?}");
        assert_eq!(
            incomplete.completeness.withheld_listed[0].path, "config/settings.json",
            "{incomplete:?}"
        );

        let explicit = run_named_op(
            &shared,
            "get_symbol",
            json!({"name": "unindexed_config_symbol", "path": "config/settings.json"}),
        );
        assert_eq!(
            explicit.value[0]["refusal"], "policy_withheld",
            "{explicit:?}"
        );
        assert_eq!(
            explicit.value[0]["withheld_reason"], "oversized",
            "{explicit:?}"
        );
        assert!(explicit.value[0]["source"].is_null(), "{explicit:?}");

        let missing = run_named_op(
            &shared,
            "get_symbol",
            json!({"name": "unindexed_config_symbol", "path": "config/missing.json"}),
        );
        assert_eq!(missing.value[0]["refusal"], "not_found", "{missing:?}");
        assert_eq!(missing.completeness.withheld_files, 0, "{missing:?}");
    }

    #[test]
    fn get_symbol_marks_name_misses_incomplete_when_code_metadata_is_withheld() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        let oversized = repo.path().join("src/oversized.rs");
        std::fs::write(&oversized, "pub fn withheld_target() {}\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&oversized)
            .unwrap()
            .set_len(4 * 1024 * 1024 + 1)
            .unwrap();
        std::fs::write(
            repo.path().join("src/visible.rs"),
            "pub fn visible_target() {}\n",
        )
        .unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();

        let result = run_named_op(&shared, "get_symbol", json!({"name": "withheld_target"}));
        let row = &result.value[0];
        assert_eq!(row["path"], "", "{result:?}");
        assert_eq!(row["refusal"], "incomplete", "{result:?}");
        assert!(row["source"].is_null(), "{result:?}");
        assert_eq!(result.completeness.withheld_files, 1, "{result:?}");
        assert_eq!(
            result.completeness.withheld_listed[0].path, "src/oversized.rs",
            "{result:?}"
        );
        assert!(
            result
                .notes
                .iter()
                .any(|note| note.contains("lookup is incomplete")),
            "{result:?}"
        );

        let explicit = run_named_op(
            &shared,
            "get_symbol",
            json!({"name": "withheld_target", "path": "src/oversized.rs"}),
        );
        let row = &explicit.value[0];
        assert_eq!(row["path"], "src/oversized.rs", "{explicit:?}");
        assert_eq!(row["refusal"], "policy_withheld", "{explicit:?}");
        assert_eq!(row["withheld_reason"], "oversized", "{explicit:?}");
        assert!(row["source"].is_null(), "{explicit:?}");

        let backend = LocalCodeBackend::new(
            Arc::clone(&shared),
            Some(repo.path().to_path_buf()),
            "fixture",
            None,
        );
        let outcome = crate::codemode::CodeModeRunner::default()
            .execute(r#"get_symbol(name="withheld_target")"#, &backend);
        assert_eq!(
            outcome.outcome_class(),
            crate::protocol::result_status::OutcomeClass::Ambiguous
        );
    }

    #[test]
    fn get_symbol_keeps_true_not_found_and_near_names_when_coverage_is_complete() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(
            repo.path().join("src/visible.rs"),
            "pub fn near_target() {}\n",
        )
        .unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        let result = run_named_op(&shared, "get_symbol", json!({"name": "near_targot"}));
        assert_eq!(result.value[0]["refusal"], "not_found", "{result:?}");
        assert_eq!(result.completeness.withheld_files, 0, "{result:?}");
        assert!(
            result.notes.iter().any(|note| note.contains("near_target")),
            "{result:?}"
        );
    }

    fn empty_index_failure(shared: &crate::live_index::SharedIndex) -> CodeBackendError {
        let mut kwargs = Map::new();
        kwargs.insert("query".to_string(), json!("x"));
        execute_op_on_generation(
            CodeReadOp::SearchText,
            kwargs,
            &BTreeSet::new(),
            &shared.published_generation(),
            &shared.published_source_set(),
            None,
            "fixture",
            &|_| {},
        )
        .unwrap_err()
    }

    #[test]
    fn readable_first_stops_scanning_once_its_slots_are_full_and_scans_each_path_once() {
        let mut scanned: Vec<String> = Vec::new();
        let locations: Vec<(String, u32)> =
            (0..40).map(|n| (format!("src/f{}.rs", n / 2), n)).collect();
        let picked = readable_first(locations, 5, |path| {
            scanned.push(path.to_owned());
            path == "src/f0.rs"
        });
        assert_eq!(
            picked,
            vec![
                ("src/f1.rs".to_owned(), 2),
                ("src/f1.rs".to_owned(), 3),
                ("src/f2.rs".to_owned(), 4),
                ("src/f2.rs".to_owned(), 5),
                ("src/f3.rs".to_owned(), 6),
            ]
        );
        assert_eq!(
            scanned,
            ["src/f0.rs", "src/f1.rs", "src/f2.rs", "src/f3.rs"]
        );
        let picked = readable_first(
            vec![("a.rs".to_owned(), 1), ("b.rs".to_owned(), 1)],
            5,
            |path| path == "a.rs",
        );
        assert_eq!(picked, vec![("b.rs".to_owned(), 1), ("a.rs".to_owned(), 1)]);
    }

    #[test]
    fn an_empty_index_without_a_project_root_says_how_to_bind_one() {
        let shared = LiveIndex::empty();
        shared
            .read()
            .set_local_empty_reason(Some(crate::cli::entry::NO_SAFE_ROOT_REASON.to_string()));
        let failure = empty_index_failure(&shared);
        assert!(
            failure
                .message
                .contains(crate::cli::entry::NO_SAFE_ROOT_REASON)
                && failure.message.contains("SYMFORGE_WORKSPACE_ROOT")
                && failure
                    .message
                    .contains("applies to every session that uses that config")
                && !failure.message.contains("then reconnect"),
            "{}",
            failure.message
        );
    }

    #[test]
    fn an_empty_index_reports_its_recorded_reason_or_only_what_it_holds() {
        let shared = LiveIndex::empty();
        let failure = empty_index_failure(&shared);
        assert_eq!(
            (failure.kind.as_str(), failure.message.as_str()),
            ("index_empty", "the index holds no files")
        );
        shared.read().set_local_empty_reason(Some(
            "the background index load failed: disk gone".to_string(),
        ));
        let failure = empty_index_failure(&shared);
        assert_eq!(
            failure.message,
            "the index is empty: the background index load failed: disk gone"
        );
    }

    #[test]
    fn a_ready_index_with_no_files_says_so_once_in_a_note() {
        let repo = tempfile::tempdir().unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        let rows = run_named_op(&shared, "search_text", json!({"query": "x"}));
        assert_eq!(rows.value, json!([]));
        assert_eq!(rows.notes, vec!["the index holds no files for this root."]);
    }

    fn every_refusal_reason_index(root: &Path) -> crate::live_index::SharedIndex {
        let key_marker = format!("// -----BEGIN {} KEY-----\n", "PRIVATE");
        let files = [
            ("src/lib.rs", "pub fn ok() {}\n"),
            ("src/held.rs", "pub fn held() {}\n"),
            ("src/key.rs", key_marker.as_str()),
            (".env", "NAME=placeholder\n"),
            ("config/id_rsa", "placeholder\n"),
            ("docs/plain.md", "# plain\n"),
        ];
        for (path, body) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let shared = LiveIndex::load(root).unwrap();
        let mut live = shared.write();
        live.snapshot_verify_state = SnapshotVerifyState::Completed(
            SnapshotVerifyReport::from_mismatched_paths(vec!["src/held.rs".to_string()])
                .with_unverified(std::collections::BTreeMap::from([(
                    "src/held.rs".to_string(),
                    "it could not be read".to_string(),
                )])),
        );
        drop(live);
        shared
    }

    #[test]
    fn bulk_search_refusal_agrees_with_the_read_gate_for_every_refusal_reason() {
        let repo = tempfile::tempdir().unwrap();
        let shared = every_refusal_reason_index(repo.path());
        let generation = shared.published_generation();
        let live: &LiveIndex = &generation.live;
        let mut probes: std::collections::BTreeSet<String> = live
            .manifest_entries
            .iter()
            .filter_map(|entry| entry.path.normalized_utf8.clone())
            .chain(live.all_files().map(|(path, _)| path.clone()))
            .collect();
        probes.extend(
            [
                ".git/config",
                ".symforge/state.json",
                "src/.env",
                "src/missing.rs",
                "./src/key.rs",
                "src\\key.rs",
            ]
            .map(str::to_string),
        );
        let refuse = search_refusal_predicate(&generation);
        for probe in &probes {
            let gate_path =
                crate::index_lifecycle::guidance::read_gate::normalize_requested_path(probe);
            assert_eq!(
                refuse(probe),
                check_secret_or_scope_refusal(live, &gate_path).is_some(),
                "bulk predicate and read gate disagree on {probe}"
            );
        }
        for refused in ["src/held.rs", ".git/config"] {
            assert!(refuse(refused), "{refused} must be refused");
        }
        for answered in ["src/lib.rs", "src/key.rs", ".env", "config/id_rsa"] {
            assert!(!refuse(answered), "{answered} must be answered masked");
        }
    }

    #[test]
    fn search_notices_name_unavailable_files_and_leave_masked_files_out() {
        let repo = tempfile::tempdir().unwrap();
        let shared = every_refusal_reason_index(repo.path());
        {
            let mut live = shared.write();
            let mut entry = live
                .manifest_entries
                .iter()
                .find(|entry| entry.path.normalized_utf8.as_deref() == Some("src/lib.rs"))
                .unwrap()
                .clone();
            entry.path.normalized_utf8 = Some("src/huge.rs".to_string());
            entry.path.public_id = "src/huge.rs".to_string();
            entry.disposition = FileDisposition::HardSkip {
                reason: crate::domain::HardSkipReason::PerFileCeiling,
            };
            live.manifest_entries.push(entry);
        }
        let generation = shared.published_generation();
        let source_set = shared.published_source_set();
        let mut kwargs = Map::new();
        kwargs.insert("query".to_string(), json!("NAME="));
        let result = execute_op_on_generation(
            CodeReadOp::SearchText,
            kwargs,
            &BTreeSet::new(),
            &generation,
            &source_set,
            None,
            "fixture",
            &|_| {},
        )
        .unwrap();
        let completeness = serde_json::to_value(&result.completeness).unwrap();
        assert_eq!(
            completeness["withheld_listed"],
            json!([
                {"path": "src/held.rs", "reason": "unverified_since_restore", "rule_ids": []},
                {"path": "src/huge.rs", "reason": "oversized", "rule_ids": []},
            ]),
            "{completeness}"
        );
        assert_eq!(completeness["withheld_files"], 2, "{completeness}");
        assert!(
            result
                .value
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["path"] == ".env")
        );
    }

    fn run_named_op(
        shared: &crate::live_index::SharedIndex,
        name: &str,
        args: Value,
    ) -> CodeReadResult {
        let op = CodeReadOp::from_name(name)
            .unwrap_or_else(|| panic!("{name} is not a registered code-mode read op"));
        let Value::Object(kwargs) = args else {
            panic!("kwargs must be a JSON object");
        };
        execute_op_on_generation(
            op,
            kwargs,
            &BTreeSet::new(),
            &shared.published_generation(),
            &shared.published_source_set(),
            None,
            "fixture",
            &|_| {},
        )
        .unwrap()
    }

    #[test]
    fn search_files_path_prefix_spellings_scope_like_the_plain_prefix() {
        let repo = tempfile::tempdir().unwrap();
        let shared = every_refusal_reason_index(repo.path());
        let unscoped = run_named_op(&shared, "search_files", json!({"query": "rs", "limit": 50}));
        let plain = run_named_op(
            &shared,
            "search_files",
            json!({"query": "rs", "path_prefix": "src", "limit": 50}),
        );
        let row_paths = |value: &Value| -> Vec<String> {
            value
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["path"].as_str().unwrap().to_owned())
                .collect()
        };
        let plain_paths = row_paths(&plain.value);
        assert!(
            !plain_paths.is_empty() && plain_paths.iter().all(|path| path.starts_with("src/")),
            "{}",
            plain.value
        );
        assert!(
            row_paths(&unscoped.value)
                .iter()
                .any(|path| !path.starts_with("src/")),
            "the fixture needs a match outside src: {}",
            unscoped.value
        );
        let spellings: &[&str] = if cfg!(windows) {
            &["./src", "src\\", "/src/", " src "]
        } else {
            &["./src", "/src/", " src "]
        };
        for &spelling in spellings {
            let spelled = run_named_op(
                &shared,
                "search_files",
                json!({"query": "rs", "path_prefix": spelling, "limit": 50}),
            );
            assert_eq!(
                spelled.value, plain.value,
                "path_prefix {spelling:?} must scope like \"src\""
            );
        }
        #[cfg(not(windows))]
        {
            let literal = run_named_op(
                &shared,
                "search_files",
                json!({"query": "rs", "path_prefix": "src\\", "limit": 50}),
            );
            assert_ne!(
                literal.value, plain.value,
                "on Unix a backslash path_prefix must stay literal, not scope like \"src\""
            );
            assert!(
                row_paths(&literal.value).is_empty(),
                "literal backslash prefix has no fixture matches: {}",
                literal.value
            );
        }
    }

    #[test]
    fn search_files_marks_unavailable_content_and_keeps_secret_paths_searchable() {
        let repo = tempfile::tempdir().unwrap();
        let shared = every_refusal_reason_index(repo.path());
        let rows = run_named_op(
            &shared,
            "search_files",
            json!({"query": "src", "limit": 20}),
        );
        let by_path: std::collections::BTreeMap<&str, &Value> = rows
            .value
            .as_array()
            .unwrap()
            .iter()
            .map(|row| (row["path"].as_str().unwrap(), row))
            .collect();
        assert_ne!(by_path["src/key.rs"]["tier"], "metadata_only");
        assert!(by_path["src/key.rs"].get("withheld_reason").is_none());
        assert_eq!(
            by_path["src/held.rs"]["withheld_reason"], "unverified_since_restore",
            "{}",
            rows.value
        );
        assert!(
            by_path["src/lib.rs"].get("withheld_reason").is_none(),
            "{}",
            rows.value
        );
        let resolved = run_named_op(
            &shared,
            "search_files",
            json!({"query": "src/key.rs", "resolve": true}),
        );
        assert_eq!(
            resolved.value,
            json!([{
                "path": "src/key.rs",
                "tier": "strong_path",
                "coupling_score": null,
            }])
        );
    }

    #[test]
    fn find_dependents_reports_a_size_skipped_target_as_withheld_and_a_missing_one_as_not_found() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        {
            let mut live = shared.write();
            let mut entry = live.manifest_entries[0].clone();
            entry.path.normalized_utf8 = Some("src/huge.rs".to_string());
            entry.path.public_id = "src/huge.rs".to_string();
            entry.disposition = FileDisposition::HardSkip {
                reason: crate::domain::HardSkipReason::PerFileCeiling,
            };
            live.manifest_entries.push(entry);
        }
        let generation = shared.published_generation();
        let source_set = shared.published_source_set();
        let run = |path: &str| {
            let mut kwargs = Map::new();
            kwargs.insert("path".to_string(), json!(path));
            execute_op_on_generation(
                CodeReadOp::FindDependents,
                kwargs,
                &BTreeSet::new(),
                &generation,
                &source_set,
                None,
                "fixture",
                &|_| {},
            )
        };
        let huge = run("src/huge.rs").unwrap();
        assert_eq!(huge.value, json!([]));
        assert_eq!(huge.completeness.withheld_files, 1);
        let missing = run("src/none.rs").unwrap_err();
        assert_eq!(missing.kind, "not_found");
    }

    #[test]
    fn withheld_paths_are_recomputed_for_each_published_generation() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        std::fs::write(repo.path().join("src/later.rs"), "pub fn later() {}\n").unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        let first = shared.published_generation();
        assert!(!search_refusal_predicate(&first)("src/later.rs"));
        assert!(code_mode_withheld(&first).manifest.is_empty());
        {
            let mut live = shared.write();
            live.snapshot_verify_state = SnapshotVerifyState::Completed(
                SnapshotVerifyReport::from_mismatched_paths(vec!["src/later.rs".to_string()])
                    .with_unverified(std::collections::BTreeMap::from([(
                        "src/later.rs".to_string(),
                        "it could not be read".to_string(),
                    )])),
            );
        }
        let second = shared.published_generation();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(search_refusal_predicate(&second)("src/later.rs"));
        assert!(!search_refusal_predicate(&first)("src/later.rs"));
    }

    #[test]
    fn search_text_usage_applies_the_row_caps_after_dropping_import_lines() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        let imports: String = (0..6)
            .map(|i| format!("use crate::mod_{i}::usage_marker;\n"))
            .collect();
        std::fs::write(
            repo.path().join("src/lib.rs"),
            format!("{imports}pub fn caller() {{\n    usage_marker();\n    usage_marker();\n}}\n"),
        )
        .unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        let usage = run_named_op(
            &shared,
            "search_text",
            json!({"query": "usage_marker", "group_by": "usage", "max_per_file": 1}),
        );
        let lines: Vec<u64> = usage
            .value
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["line"].as_u64().unwrap())
            .collect();
        assert_eq!(lines, vec![8], "{usage:?}");
        assert_eq!(usage.completeness.omitted_rows, 1, "{usage:?}");
        assert!(!usage.completeness.omitted_rows_inexact, "{usage:?}");
    }

    #[test]
    fn search_text_serves_a_negated_glob_as_an_exclude_with_one_note() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src/lib.rs"), "pub fn marker_fn() {}\n").unwrap();
        std::fs::write(repo.path().join("src/main.py"), "marker_fn = 1\n").unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        let served = run_named_op(
            &shared,
            "search_text",
            json!({"query": "marker_fn", "glob": "!*.py"}),
        );
        let paths: Vec<_> = served
            .value
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, vec!["src/lib.rs"], "{served:?}");
        assert_eq!(
            served.notes,
            vec!["Treated glob \"!*.py\" as exclude_glob \"*.py\".".to_string()]
        );
    }

    #[test]
    fn search_text_adds_a_negated_glob_to_a_given_exclude_glob() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src/lib.rs"), "pub fn marker_fn() {}\n").unwrap();
        std::fs::write(repo.path().join("src/main.py"), "marker_fn = 1\n").unwrap();
        std::fs::write(repo.path().join("src/notes.md"), "marker_fn\n").unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        let served = run_named_op(
            &shared,
            "search_text",
            json!({"query": "marker_fn", "glob": "!*.py", "exclude_glob": "*.md"}),
        );
        let paths: Vec<_> = served
            .value
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, vec!["src/lib.rs"], "{served:?}");
        assert_eq!(
            served.notes,
            vec!["Treated glob \"!*.py\" as a second exclude_glob next to \"*.md\".".to_string()]
        );
    }

    #[test]
    fn search_text_honours_every_listed_group_by_and_serves_unknown_values_without_echoing() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(
            repo.path().join("src/lib.rs"),
            "use crate::marker_fn;\npub fn caller() {\n    marker_fn();\n    marker_fn();\n}\npub fn other() {\n    marker_fn();\n}\n",
        )
        .unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        let rows = run_named_op(&shared, "search_text", json!({"query": "marker_fn"}));
        assert_eq!(
            rows.value
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["line"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![1, 3, 4, 7]
        );
        for value in ["file", "symbol", "names", "usage", "purpose"] {
            let Value::Object(kwargs) = json!({"query": "marker_fn", "group_by": value}) else {
                unreachable!()
            };
            let result = execute_op_on_generation(
                CodeReadOp::SearchText,
                kwargs,
                &BTreeSet::new(),
                &shared.published_generation(),
                &shared.published_source_set(),
                None,
                "fixture",
                &|_| {},
            );
            assert!(result.is_ok(), "{value}: {:?}", result.err());
        }
        let file = run_named_op(
            &shared,
            "search_text",
            json!({"query": "marker_fn", "group_by": "file"}),
        );
        assert_eq!(file.value, rows.value);
        let usage = run_named_op(
            &shared,
            "search_text",
            json!({"query": "marker_fn", "group_by": "usage"}),
        );
        assert_eq!(
            usage.value,
            Value::Array(rows.value.as_array().unwrap()[1..].to_vec())
        );
        assert_eq!(usage.completeness.omitted_rows, 0);
        for value in ["symbol", "names"] {
            let grouped = run_named_op(
                &shared,
                "search_text",
                json!({"query": "marker_fn", "group_by": value}),
            );
            let groups = grouped.value.as_array().unwrap();
            let summary: Vec<(Option<&str>, Vec<u64>, u64)> = groups
                .iter()
                .map(|group| {
                    (
                        group["enclosing_symbol"].as_str(),
                        group["lines"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|line| line.as_u64().unwrap())
                            .collect(),
                        group["hits"].as_u64().unwrap(),
                    )
                })
                .collect();
            assert_eq!(
                summary,
                vec![
                    (None, vec![1], 1),
                    (Some("caller"), vec![3, 4], 2),
                    (Some("other"), vec![7], 1),
                ],
                "{value}: {grouped:?}"
            );
            assert!(groups.iter().all(|group| group["path"] == "src/lib.rs"));
            assert_eq!(groups[1]["kind"], "fn");
            assert_eq!(
                (
                    groups[1]["line_start"].as_u64(),
                    groups[1]["line_end"].as_u64()
                ),
                (Some(2), Some(5))
            );
        }
        let Value::Object(kwargs) = json!({"query": "marker_fn", "group_by": "grp-unlisted-value"})
        else {
            unreachable!()
        };
        let unlisted = execute_op_on_generation(
            CodeReadOp::SearchText,
            kwargs,
            &BTreeSet::new(),
            &shared.published_generation(),
            &shared.published_source_set(),
            None,
            "fixture",
            &|_| {},
        )
        .unwrap();
        assert_eq!(unlisted.value, rows.value);
        assert_eq!(unlisted.notes.len(), 1, "{:?}", unlisted.notes);
        assert!(
            unlisted.notes[0].contains("\"symbol\"")
                && !unlisted.notes[0].contains("grp-unlisted-value"),
            "{:?}",
            unlisted.notes
        );
        let counted = run_named_op(
            &shared,
            "search_text",
            json!({"query": "marker_fn", "group_by": "count"}),
        );
        assert_eq!(counted.value, json!([{"path": "src/lib.rs", "count": 4}]));
    }

    fn production_and_test_reference_index(root: &Path) -> crate::live_index::SharedIndex {
        let files = [
            (
                "src/lib.rs",
                "pub trait Shape {}\npub struct Real;\nimpl Shape for Real {}\npub fn target_fn() {}\npub fn caller() {\n    target_fn();\n}\n",
            ),
            (
                "tests/shape_test.rs",
                "struct Mock;\nimpl Shape for Mock {}\nfn check() {\n    target_fn();\n}\n",
            ),
        ];
        for (path, body) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        LiveIndex::load(root).unwrap()
    }

    fn row_paths(value: &Value) -> std::collections::BTreeSet<&str> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["path"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn find_references_include_tests_false_drops_test_file_rows_and_the_default_keeps_them() {
        let repo = tempfile::tempdir().unwrap();
        let shared = production_and_test_reference_index(repo.path());
        let both = std::collections::BTreeSet::from(["src/lib.rs", "tests/shape_test.rs"]);
        let production = std::collections::BTreeSet::from(["src/lib.rs"]);
        for (args, expected) in [
            (json!({"name": "target_fn"}), &both),
            (json!({"name": "target_fn", "include_tests": true}), &both),
            (
                json!({"name": "target_fn", "include_tests": false}),
                &production,
            ),
            (json!({"name": "Shape", "mode": "implementations"}), &both),
            (
                json!({"name": "Shape", "mode": "implementations", "include_tests": false}),
                &production,
            ),
        ] {
            let result = run_named_op(&shared, "find_references", args.clone());
            assert_eq!(
                &row_paths(&result.value),
                expected,
                "{args}: {}",
                result.value
            );
            assert_eq!(result.completeness.omitted_rows, 0, "{args}");
        }
    }
}

#[cfg(test)]
mod secret_findings_report_tests {
    use super::*;
    use crate::knowledge::masking::MaskSpan;
    use crate::live_index::store::FileSecrets;

    fn mask(rule_id: &str, end: usize) -> MaskSpan {
        MaskSpan {
            start: 0,
            end,
            rule_id: rule_id.to_string(),
            line: 1,
            key_name: Some("api_key".to_string()),
            shape: "8 chars".to_string(),
            finding_id: None,
            plain_setting: false,
        }
    }

    fn index_with(files: &[(&str, &str)]) -> crate::live_index::SharedIndex {
        let repo = tempfile::tempdir().unwrap();
        for (path, _) in files {
            let path = repo.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "value = 1\n").unwrap();
        }
        let shared = LiveIndex::load(repo.path()).unwrap();
        {
            let mut live = shared.write();
            for (path, rule_id) in files {
                let mut file = (**live.files.get(*path).unwrap()).clone();
                file.secrets = Some(Box::new(FileSecrets {
                    unmasked: file.content.clone().into_boxed_slice(),
                    masks: vec![mask(rule_id, file.content.len())].into_boxed_slice(),
                }));
                live.files.insert(path.to_string(), Arc::new(file));
            }
        }
        shared
    }

    fn report(shared: &crate::live_index::SharedIndex, min_tier: Option<&str>) -> Value {
        let input = SecretFindingsInput {
            min_tier: min_tier.map(str::to_string),
            ..SecretFindingsInput::default()
        };
        secret_findings_report(&shared.read(), None, &input).unwrap()
    }

    #[test]
    fn a_filtered_listing_never_reports_the_scope_clean() {
        let shared = index_with(&[("src/app.py", "secret.context-assignment")]);
        let filtered = report(&shared, Some("provider"));
        assert_eq!(filtered["total"], 0, "{filtered}");
        assert_eq!(filtered["below_min_tier"], 1, "{filtered}");
        let next = filtered["next_step"].as_str().unwrap();
        assert_ne!(next, SECRET_FINDINGS_NONE, "{filtered}");
        assert!(next.contains("min_tier"), "{filtered}");
        assert!(next.contains("secret_findings()"), "{filtered}");
    }

    #[test]
    fn files_the_detector_could_not_scan_are_not_counted_as_secrets() {
        let shared = index_with(&[
            ("src/app.py", "secret.context-assignment"),
            ("src/unsure.py", crate::knowledge::INDETERMINATE_RULE_ID),
        ]);
        let all = report(&shared, None);
        assert_eq!(all["total"], 1, "{all}");
        assert_eq!(all["findings"][0]["path"], "src/app.py", "{all}");
        assert_eq!(all["unscanned_count"], 1, "{all}");
        assert_eq!(all["unscanned_files"], json!(["src/unsure.py"]), "{all}");

        let only = index_with(&[("src/unsure.py", crate::knowledge::INDETERMINATE_RULE_ID)]);
        let only = report(&only, None);
        assert_eq!(only["total"], 0, "{only}");
        let next = only["next_step"].as_str().unwrap();
        assert_ne!(next, SECRET_FINDINGS_NONE, "{only}");
        assert!(next.contains("could not scan"), "{only}");
    }

    fn report_in(shared: &crate::live_index::SharedIndex, prefix: &str) -> Value {
        let input = SecretFindingsInput {
            path_prefix: Some(prefix.to_string()),
            ..SecretFindingsInput::default()
        };
        secret_findings_report(&shared.read(), None, &input).unwrap()
    }

    #[test]
    fn a_prefix_is_read_like_a_requested_path_and_one_matching_nothing_says_so() {
        let shared = index_with(&[("src/config/app.py", "secret.context-assignment")]);
        let separators: &[&str] = if cfg!(windows) {
            &["src\\config"]
        } else {
            &["src/config"]
        };
        for prefix in [separators, &["./src", "src/config/", " src "]].concat() {
            let scoped = report_in(&shared, prefix);
            assert_eq!(scoped["total"], 1, "{prefix}: {scoped}");
        }
        #[cfg(not(windows))]
        {
            let literal = report_in(&shared, "src\\config");
            assert_eq!(literal["total"], 0, "{literal}");
        }
        let typo = report_in(&shared, "scr");
        assert_eq!(typo["total"], 0, "{typo}");
        let next = typo["next_step"].as_str().unwrap();
        assert_ne!(next, SECRET_FINDINGS_NONE, "{typo}");
        assert!(next.starts_with("No indexed file is under scr"), "{typo}");
    }

    #[test]
    fn files_secret_by_name_are_told_to_stay_out_of_git_not_to_move_their_values() {
        let shared = index_with(&[
            (".env", "path.environment-credentials"),
            ("src/app.py", "secret.context-assignment"),
        ]);
        let both = report(&shared, None);
        let next = both["next_step"].as_str().unwrap();
        assert!(next.contains("secret_remediate"), "{both}");
        assert!(next.contains("git rm --cached"), "{both}");

        let env = report_in(&shared, ".env");
        assert_eq!(env["total"], 1, "{env}");
        let next = env["next_step"].as_str().unwrap();
        assert!(!next.contains("secret_remediate"), "{env}");
        assert!(next.contains("git rm --cached"), "{env}");
    }

    #[test]
    fn restored_files_the_verify_withheld_stay_out_of_the_listing_and_the_headline() {
        use crate::live_index::store::{SnapshotVerifyReport, SnapshotVerifyState};
        let shared = index_with(&[
            ("src/held.py", "secret.context-assignment"),
            ("src/app.py", "secret.context-assignment"),
        ]);
        shared.write().snapshot_verify_state = SnapshotVerifyState::Completed(
            SnapshotVerifyReport::from_mismatched_paths(vec!["src/held.py".to_string()])
                .with_unverified(std::collections::BTreeMap::from([(
                    "src/held.py".to_string(),
                    "it could not be read".to_string(),
                )])),
        );
        let all = report(&shared, None);
        assert_eq!(all["total"], 1, "{all}");
        assert_eq!(all["findings"][0]["path"], "src/app.py", "{all}");
        let headline = shared
            .read()
            .secrets_headline()
            .expect("src/app.py is listed");
        assert!(!headline.contains("src/held.py"), "{headline}");

        let held = report_in(&shared, "src/held.py");
        assert_eq!(held["total"], 0, "{held}");
        let next = held["next_step"].as_str().unwrap();
        assert_ne!(next, SECRET_FINDINGS_NONE, "{held}");
        assert!(
            next.contains("not verified since the snapshot restore"),
            "{held}"
        );
    }
}

#[cfg(test)]
mod integer_cap_tests {
    use super::*;
    use crate::domain::{FileDisposition, MetadataOnlyReason};

    #[derive(serde::Deserialize)]
    struct Byte {
        #[allow(dead_code)]
        n: u8,
    }

    #[derive(serde::Deserialize)]
    struct Wide {
        #[allow(dead_code)]
        n: u32,
    }

    #[derive(serde::Deserialize)]
    struct UpToThousand {
        #[allow(dead_code)]
        #[serde(deserialize_with = "at_most_thousand")]
        n: u32,
    }

    fn at_most_thousand<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<u32, D::Error> {
        let n = <u32 as serde::Deserialize>::deserialize(deserializer)?;
        if n > 1000 {
            return Err(serde::de::Error::custom("above 1000"));
        }
        Ok(n)
    }

    #[test]
    fn a_cap_names_the_largest_value_the_field_accepts() {
        assert_eq!(
            within_integer_type::<Byte>(&Map::new(), "n", &json!(300), false),
            Some((
                255,
                Some("\"n\" = 300 is above its maximum of 255; 255 was used.".to_owned())
            ))
        );
        assert_eq!(
            within_integer_type::<UpToThousand>(&Map::new(), "n", &json!(50000), false),
            Some((
                1000,
                Some("\"n\" = 50000 is above its maximum of 1000; 1000 was used.".to_owned())
            ))
        );
        assert_eq!(
            within_integer_type::<Wide>(&Map::new(), "n", &json!(99_999_999_999u64), false),
            Some((u64::from(u32::MAX), None))
        );
    }

    #[test]
    fn release_review_medium_metadata_only_lockfile_search_masks_raw_matches() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join("src")).unwrap();
        std::fs::create_dir(repo.path().join("nested")).unwrap();
        std::fs::write(repo.path().join("src/lib.rs"), "pub fn target() {}\n").unwrap();
        std::fs::write(
            repo.path().join("nested/yarn.lock"),
            "nested_directory_marker\n",
        )
        .unwrap();
        let value = ["qZ7r", "Tk2V", "nMq8", "Jw6P"].concat();
        let key = ["API", "_KEY"].concat();
        let text = format!("version = 3\n{key} = \"{value}\" # adjacent_marker\n");
        std::fs::write(repo.path().join("Cargo.lock"), &text).unwrap();
        let value_start = text.find(&value).unwrap();
        let masks = crate::knowledge::masking::compute_masks(
            Some(repo.path()),
            "Cargo.lock",
            text.as_bytes(),
        );
        assert!(
            masks
                .iter()
                .any(|mask| { mask.start <= value_start && mask.end >= value_start + value.len() })
        );

        let index = LiveIndex::load(repo.path()).unwrap();
        assert!(index.read().get_file("Cargo.lock").is_none());
        assert!(index.read().get_file("nested/yarn.lock").is_none());
        let generation = index.published_generation();
        let sources = index.published_source_set();
        for (query, regex) in [(r"qZ[0-9][a-z][A-Z]", true), ("adjacent_marker", false)] {
            for selector in [
                json!({"path_prefix": "Cargo.lock"}),
                json!({"glob": r"Cargo\.lock"}),
                json!({"path_prefix": "Cargo.lock", "glob": r"Cargo\.lock"}),
            ] {
                let mut args = selector.as_object().unwrap().clone();
                args.insert("query".to_owned(), json!(query));
                args.insert("regex".to_owned(), json!(regex));
                let matches = execute_op_on_generation(
                    CodeReadOp::SearchText,
                    args,
                    &BTreeSet::new(),
                    &generation,
                    &sources,
                    Some(repo.path()),
                    "lockfile-mask-test",
                    &|_| {},
                )
                .unwrap();
                let rows = matches.value.as_array().unwrap();
                assert_eq!(rows.len(), 1, "query must match one lockfile line");
                let row = &rows[0];
                assert_eq!(row["line"], 2);
                assert!(!row["preview"].as_str().unwrap().contains(&value));
                assert!(row["masked_secrets"].as_str().is_some());
            }
        }
        let args = json!({"query": "nested_directory_marker", "glob": "nested/"});
        let matches = execute_op_on_generation(
            CodeReadOp::SearchText,
            args.as_object().unwrap().clone(),
            &BTreeSet::new(),
            &generation,
            &sources,
            Some(repo.path()),
            "lockfile-mask-test",
            &|_| {},
        )
        .unwrap();
        assert!(matches.value.as_array().unwrap().is_empty());
    }

    #[test]
    fn search_text_reads_only_an_explicit_admitted_lockfile() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            repo.path().join("Cargo.lock"),
            "version = 3\nFR25_LOCKFILE_MARKER\nFR25_LOCKFILE_MARKER\nFR25_LOCKFILE_ALTERNATE\n",
        )
        .unwrap();
        let env_marker = "FR25_ENV_MARKER";
        let env_key = format!("{env_marker}_{}", ["PASS", "WORD"].concat());
        let env_value = ["uZ7d5", "Yp9T2", "kHm4X", "Ds8Nv"].concat();
        std::fs::write(
            repo.path().join(".env"),
            format!("{env_key}={env_value}\n# {env_marker}\n"),
        )
        .unwrap();
        let shared = LiveIndex::load(repo.path()).unwrap();
        assert!(shared.read().get_file("Cargo.lock").is_none());
        assert!(shared.read().manifest_entries.iter().any(|entry| {
            entry.path.normalized_utf8.as_deref() == Some("Cargo.lock")
                && matches!(
                    &entry.disposition,
                    FileDisposition::MetadataOnly {
                        reason: MetadataOnlyReason::Lockfile
                    }
                )
        }));
        let generation = shared.published_generation();
        let source_set = shared.published_source_set();
        let query = |args: Value| {
            execute_op_on_generation(
                CodeReadOp::SearchText,
                args.as_object().unwrap().clone(),
                &BTreeSet::new(),
                &generation,
                &source_set,
                Some(repo.path()),
                "fixture",
                &|_| {},
            )
        };
        let run = |args| query(args).unwrap();

        assert_eq!(
            run(json!({"query": "FR25_LOCKFILE_MARKER"})).value,
            json!([])
        );
        let capped = run(json!({
            "query": "FR25_LOCKFILE_MARKER",
            "path_prefix": "Cargo.lock",
            "limit": 1,
            "max_per_file": 1
        }));
        assert_eq!(
            capped.value,
            json!([{
                "path": "Cargo.lock",
                "line": 2,
                "preview": "FR25_LOCKFILE_MARKER",
                "enclosing_symbol": null
            }])
        );
        assert!(capped.completeness.omitted_rows > 0);

        let regex = run(json!({
            "query": "FR25_LOCKFILE_(?:MARKER|ALTERNATE)",
            "regex": true,
            "path_prefix": "Cargo.lock"
        }));
        assert_eq!(regex.value.as_array().unwrap().len(), 3);

        let grouped = run(json!({
            "terms": ["FR25_LOCKFILE_MARKER", "FR25_LOCKFILE_ALTERNATE"],
            "path_prefix": "Cargo.lock",
            "group_by": "count"
        }));
        assert_eq!(grouped.value, json!([{"path": "Cargo.lock", "count": 3}]));

        let glob = run(json!({
            "query": "FR25_LOCKFILE_ALTERNATE",
            "glob": "Cargo.lock"
        }));
        assert_eq!(glob.value.as_array().unwrap().len(), 1);

        let included = run(json!({
            "query": "FR25_LOCKFILE_ALTERNATE",
            "path_prefix": "Cargo.lock",
            "glob": "!*.toml"
        }));
        assert_eq!(included.value.as_array().unwrap().len(), 1);

        let excluded = run(json!({
            "query": "FR25_LOCKFILE_MARKER",
            "path_prefix": "Cargo.lock",
            "exclude_glob": "Cargo.lock"
        }));
        assert_eq!(excluded.value, json!([]));

        let env = run(json!({"query": env_marker, "path_prefix": ".env"}));
        let env_rows = env.value.as_array().unwrap();
        assert_eq!(env_rows.len(), 2);
        assert!(!env.value.to_string().contains(&env_value));
        assert!(env_rows.iter().all(|row| row["path"] == ".env"));
        let masked_assignment = format!("{env_key}={}", "*".repeat(env_value.len()));
        assert!(
            env_rows[0]["preview"]
                .as_str()
                .is_some_and(|preview| preview.starts_with(&masked_assignment)),
            "exact-path search must preserve the assignment and mask its value byte for byte"
        );
        assert!(
            env_rows[0]["masked_secrets"]
                .as_str()
                .is_some_and(|note| note.contains(&env_key))
        );
        assert_eq!(env_rows[1]["preview"], format!("# {env_marker}"));
        assert!(env_rows[1].get("masked_secrets").is_none());
        assert_eq!(env.completeness.withheld_files, 0);

        let denied_marker = "FR25_DENIED_MARKER";
        std::fs::write(
            repo.path().join("Cargo.lock"),
            format!(
                "{denied_marker}\n{}",
                " ".repeat(crate::knowledge::SECRET_SCAN_MAX_BYTES)
            ),
        )
        .unwrap();
        let denied =
            query(json!({"query": denied_marker, "path_prefix": "Cargo.lock"})).unwrap_err();
        assert_eq!(denied.kind, "policy_withheld");
        assert!(denied.message.contains("Cargo.lock"));
        assert!(!denied.message.contains(denied_marker));
        assert_eq!(denied.withheld, vec![WithheldMeta::unscanned("Cargo.lock")]);
    }
}

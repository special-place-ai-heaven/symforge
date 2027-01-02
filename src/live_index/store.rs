use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak, mpsc};

use arc_swap::{ArcSwap, ArcSwapOption};
#[cfg(test)]
use parking_lot::Condvar;
use parking_lot::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use rayon::prelude::*;
use tracing::{debug, error, info, warn};

use super::knowledge_authority::{
    AuthorityLimits, AuthorityTemporalIndex, KnowledgeAuthorityView, build_knowledge_authority,
    restamped_authority,
};
use super::knowledge_bridge::{
    BridgeLimits, DerivedCoverage, DerivedLimitKind, KnowledgeBridge, LimitBreach,
    build_knowledge_bridge, carry_knowledge_bridge, code_only_changes,
};
use super::query::RepoOutlineView;
use crate::domain::ParseDiagnostic;
use crate::domain::index::{AdmissionDecision, AdmissionTier, SkipReason, SkippedFile};
use crate::domain::{
    CatalogEntry, CoverageStatus, FileClassification, FileDisposition, FileOutcome,
    FileProcessingResult, FreshnessReason, FreshnessStatus, HardSkipReason, HistoryCoverage,
    HistoryLimit, LanguageId, ManifestResourceUsage, MetadataOnlyReason, ProjectStateDir,
    ReferenceRecord, RepositoryManifest, ScoutDecision, SourceId, SourceIdentity,
    SourceResponseEnvelope, SourceVersion, StatePlacement, SymbolRecord, WorkingTreeState,
};
use crate::{discovery, parsing};

/// Normalize a filesystem root into a stable comparison key.
///
/// Used to record the root an in-memory index was built from
/// ([`LiveIndex::indexed_root`]) and to compare it against the current target
/// root in `SymForgeServer::ensure_local_index`, so a changed project root
/// always invalidates a stale index regardless of `\\?\` UNC prefixes,
/// trailing separators, or path-separator/case differences.
///
/// Both sides of any root comparison MUST flow through this single helper so
/// the steady-state path (same project, repeated calls) never reloads on a
/// cosmetic path difference. We delegate to `dunce::canonicalize`, which on
/// Windows strips the extended-length `\\?\` prefix and normalizes separators
/// while resolving symlinks; on non-Windows it falls back to
/// `std::fs::canonicalize`. When canonicalization fails (e.g. the path does not
/// exist on disk — common in unit tests), we fall back to the input path so the
/// comparison still works as a literal, normalized-once key.
pub(crate) fn normalize_root(root: &Path) -> PathBuf {
    dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

/// A candidate reload was abandoned before it reached the publish boundary.
///
/// This is deliberately crate-private: cancellation is the close path's
/// implementation detail, not a second public source state.
#[derive(Debug)]
pub(crate) struct ReloadCancelled;

impl std::fmt::Display for ReloadCancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("embedded reload cancelled during close")
    }
}

impl std::error::Error for ReloadCancelled {}

pub(crate) fn reload_cancelled() -> anyhow::Error {
    anyhow::Error::new(ReloadCancelled)
}

pub(crate) fn reload_was_cancelled(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ReloadCancelled>().is_some()
}

fn check_reload_cancelled(cancel: Option<&AtomicBool>) -> anyhow::Result<()> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        Err(reload_cancelled())
    } else {
        Ok(())
    }
}

#[cfg(feature = "__test-internals")]
struct ReloadGateState {
    pause_after_parses: usize,
    parsed: AtomicUsize,
    blocked: std::sync::Mutex<bool>,
    reached: std::sync::Condvar,
    released: AtomicBool,
    release_on_cancel: bool,
}

#[cfg(feature = "__test-internals")]
static RELOAD_GATES: OnceLock<std::sync::Mutex<HashMap<PathBuf, Arc<ReloadGateState>>>> =
    OnceLock::new();

/// Root-scoped deterministic observation gate for embed integration tests.
/// It is behind the repository-only test door. The default installer
/// releases when the close flag is set so it cannot manufacture a shutdown
/// delay; [`hold_reload_through_cancel_for_test`] keeps the worker parked
/// so an unrelated open can be timed against the factory lock.
#[cfg(feature = "__test-internals")]
pub struct ReloadGateForTest {
    root: PathBuf,
    state: Arc<ReloadGateState>,
}

#[cfg(feature = "__test-internals")]
pub fn hold_reload_after_parses_for_test(
    root: &Path,
    pause_after_parses: usize,
) -> ReloadGateForTest {
    assert!(
        pause_after_parses > 0,
        "reload gate needs a positive parse count"
    );
    install_reload_gate(root, pause_after_parses, true)
}

/// Holds the reload right after discovery and before any parse starts, so the
/// progress a test observes is exactly the reset-plus-discovered state. A parse
/// hold cannot give that: parsing is parallel, so the workers that did not hit
/// the gate keep raising `files_parsed` while it is held, and the observed count
/// depends on the machine's thread count.
#[cfg(feature = "__test-internals")]
pub fn hold_reload_after_discovery_for_test(root: &Path) -> ReloadGateForTest {
    install_reload_gate(root, 0, true)
}

/// Same parse hold as [`hold_reload_after_parses_for_test`], but cancel does
/// not release it. Drop still releases, so a leaked gate cannot hang the suite.
#[cfg(feature = "__test-internals")]
pub fn hold_reload_through_cancel_for_test(
    root: &Path,
    pause_after_parses: usize,
) -> ReloadGateForTest {
    assert!(
        pause_after_parses > 0,
        "reload gate needs a positive parse count"
    );
    install_reload_gate(root, pause_after_parses, false)
}

#[cfg(feature = "__test-internals")]
fn install_reload_gate(
    root: &Path,
    pause_after_parses: usize,
    release_on_cancel: bool,
) -> ReloadGateForTest {
    let root = normalize_root(root);
    let state = Arc::new(ReloadGateState {
        pause_after_parses,
        parsed: AtomicUsize::new(0),
        blocked: std::sync::Mutex::new(false),
        reached: std::sync::Condvar::new(),
        released: AtomicBool::new(false),
        release_on_cancel,
    });
    let gates = RELOAD_GATES.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let previous = gates
        .lock()
        .expect("reload gate registry")
        .insert(root.clone(), Arc::clone(&state));
    assert!(previous.is_none(), "a root can hold only one reload gate");
    ReloadGateForTest { root, state }
}

#[cfg(feature = "__test-internals")]
impl ReloadGateForTest {
    pub fn wait_until_blocked(&self, timeout: Duration) -> bool {
        let blocked = self.state.blocked.lock().expect("reload gate state");
        let (blocked, _) = self
            .state
            .reached
            .wait_timeout_while(blocked, timeout, |blocked| !*blocked)
            .expect("reload gate state");
        *blocked
    }

    pub fn release(&self) {
        self.state.released.store(true, Ordering::Release);
        self.state.reached.notify_all();
    }
}

#[cfg(feature = "__test-internals")]
impl Drop for ReloadGateForTest {
    fn drop(&mut self) {
        self.release();
        let gates = RELOAD_GATES.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
        let mut gates = gates.lock().expect("reload gate registry");
        if gates
            .get(&self.root)
            .is_some_and(|current| Arc::ptr_eq(current, &self.state))
        {
            gates.remove(&self.root);
        }
    }
}

#[cfg(feature = "__test-internals")]
fn pause_after_parse_for_test(source_scope: &Path, cancel: Option<&AtomicBool>) {
    let Some(state) = RELOAD_GATES
        .get()
        .and_then(|gates| gates.lock().ok()?.get(source_scope).cloned())
    else {
        return;
    };
    if state.parsed.fetch_add(1, Ordering::AcqRel) + 1 != state.pause_after_parses {
        return;
    }
    park_reload_gate(&state, cancel);
}

#[cfg(feature = "__test-internals")]
fn pause_after_discovery_for_test(source_scope: &Path, cancel: Option<&AtomicBool>) {
    let source_scope = normalize_root(source_scope);
    let Some(state) = RELOAD_GATES
        .get()
        .and_then(|gates| gates.lock().ok()?.get(&source_scope).cloned())
    else {
        return;
    };
    if state.pause_after_parses == 0 {
        park_reload_gate(&state, cancel);
    }
}

#[cfg(feature = "__test-internals")]
fn park_reload_gate(state: &ReloadGateState, cancel: Option<&AtomicBool>) {
    let mut blocked = state.blocked.lock().expect("reload gate state");
    *blocked = true;
    state.reached.notify_all();
    while !(state.released.load(Ordering::Acquire)
        || (state.release_on_cancel && cancel.is_some_and(|flag| flag.load(Ordering::Acquire))))
    {
        let (next, _) = state
            .reached
            .wait_timeout(blocked, Duration::from_millis(5))
            .expect("reload gate state");
        blocked = next;
    }
}

#[cfg(not(feature = "__test-internals"))]
fn pause_after_parse_for_test(_source_scope: &Path, _cancel: Option<&AtomicBool>) {}

#[cfg(not(feature = "__test-internals"))]
fn pause_after_discovery_for_test(_source_scope: &Path, _cancel: Option<&AtomicBool>) {}

#[cfg(feature = "__test-internals")]
static DERIVED_STAGE_HOLD: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "__test-internals")]
static DERIVED_STAGE_REACHED: AtomicBool = AtomicBool::new(false);

/// Hold every derived-index rebuild after the trigram pass until cancel or drop.
#[cfg(feature = "__test-internals")]
pub struct DerivedStageHoldForTest;

#[cfg(feature = "__test-internals")]
pub fn hold_derived_stage_for_test() -> DerivedStageHoldForTest {
    DERIVED_STAGE_REACHED.store(false, Ordering::Release);
    DERIVED_STAGE_HOLD.store(true, Ordering::Release);
    DerivedStageHoldForTest
}

#[cfg(feature = "__test-internals")]
impl DerivedStageHoldForTest {
    pub fn wait_until_blocked(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if DERIVED_STAGE_REACHED.load(Ordering::Acquire) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        DERIVED_STAGE_REACHED.load(Ordering::Acquire)
    }
}

#[cfg(feature = "__test-internals")]
impl Drop for DerivedStageHoldForTest {
    fn drop(&mut self) {
        DERIVED_STAGE_HOLD.store(false, Ordering::Release);
    }
}

fn pause_between_derived_stages(cancel: Option<&AtomicBool>) -> anyhow::Result<()> {
    #[cfg(feature = "__test-internals")]
    if DERIVED_STAGE_HOLD.load(Ordering::Acquire) {
        DERIVED_STAGE_REACHED.store(true, Ordering::Release);
        loop {
            check_reload_cancelled(cancel)?;
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let _ = cancel;
    Ok(())
}

#[derive(Default)]
pub(crate) struct ReloadProgressSink {
    files_discovered: AtomicU64,
    files_parsed: AtomicU64,
    symbols_found: AtomicU64,
}

impl ReloadProgressSink {
    pub(crate) fn reset(&self) {
        self.files_discovered.store(0, Ordering::Release);
        self.files_parsed.store(0, Ordering::Release);
        self.symbols_found.store(0, Ordering::Release);
    }

    pub(crate) fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.files_discovered.load(Ordering::Acquire),
            self.files_parsed.load(Ordering::Acquire),
            self.symbols_found.load(Ordering::Acquire),
        )
    }
}

#[cfg(feature = "__test-internals")]
struct CensusHoldState {
    blocked: std::sync::Mutex<bool>,
    reached: std::sync::Condvar,
    released: AtomicBool,
}

#[cfg(feature = "__test-internals")]
static CENSUS_HOLDS: OnceLock<std::sync::Mutex<HashMap<PathBuf, Arc<CensusHoldState>>>> =
    OnceLock::new();

#[cfg(feature = "__test-internals")]
pub struct CensusHoldForTest {
    root: PathBuf,
    state: Arc<CensusHoldState>,
}

#[cfg(feature = "__test-internals")]
pub fn hold_census_after_first_read_for_test(root: &Path) -> CensusHoldForTest {
    let root = normalize_root(root);
    let state = Arc::new(CensusHoldState {
        blocked: std::sync::Mutex::new(false),
        reached: std::sync::Condvar::new(),
        released: AtomicBool::new(false),
    });
    let previous = CENSUS_HOLDS
        .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .expect("census hold registry")
        .insert(root.clone(), Arc::clone(&state));
    assert!(previous.is_none(), "a root can hold only one census gate");
    CensusHoldForTest { root, state }
}

#[cfg(feature = "__test-internals")]
impl CensusHoldForTest {
    pub fn wait_until_blocked(&self, timeout: Duration) -> bool {
        let blocked = self.state.blocked.lock().expect("census hold state");
        let (blocked, _) = self
            .state
            .reached
            .wait_timeout_while(blocked, timeout, |blocked| !*blocked)
            .expect("census hold state");
        *blocked
    }

    pub fn release(&self) {
        self.state.released.store(true, Ordering::Release);
        self.state.reached.notify_all();
    }
}

#[cfg(feature = "__test-internals")]
impl Drop for CensusHoldForTest {
    fn drop(&mut self) {
        self.release();
        let holds = CENSUS_HOLDS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
        let mut holds = holds.lock().expect("census hold registry");
        if holds
            .get(&self.root)
            .is_some_and(|current| Arc::ptr_eq(current, &self.state))
        {
            holds.remove(&self.root);
        }
    }
}

pub(crate) fn pause_census_after_first_read_for_test(root: &Path) {
    #[cfg(feature = "__test-internals")]
    {
        let root = normalize_root(root);
        let Some(state) = CENSUS_HOLDS
            .get()
            .and_then(|holds| holds.lock().ok()?.get(&root).cloned())
        else {
            return;
        };
        let mut blocked = state.blocked.lock().expect("census hold state");
        *blocked = true;
        state.reached.notify_all();
        while !state.released.load(Ordering::Acquire) {
            let (next, _) = state
                .reached
                .wait_timeout(blocked, Duration::from_millis(5))
                .expect("census hold state");
            blocked = next;
        }
    }
    #[cfg(not(feature = "__test-internals"))]
    {
        let _ = root;
    }
}

#[cfg(windows)]
const INDEXING_THREAD_STACK_SIZE_ENV: &str = "SYMFORGE_INDEXING_THREAD_STACK_BYTES";
#[cfg(windows)]
const DEFAULT_INDEXING_THREAD_STACK_BYTES: usize = 4 * 1024 * 1024;
#[cfg(windows)]
const MIN_INDEXING_THREAD_STACK_BYTES: usize = 3 * 1024 * 1024;

static INDEXING_THREAD_POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();

#[cfg(windows)]
fn indexing_thread_stack_size() -> usize {
    match std::env::var(INDEXING_THREAD_STACK_SIZE_ENV) {
        Ok(raw) => match raw.parse::<usize>() {
            Ok(bytes) if bytes >= MIN_INDEXING_THREAD_STACK_BYTES => bytes,
            Ok(bytes) => {
                warn!(
                    env = INDEXING_THREAD_STACK_SIZE_ENV,
                    requested = bytes,
                    minimum = MIN_INDEXING_THREAD_STACK_BYTES,
                    "indexing thread stack size too small; using Windows minimum"
                );
                MIN_INDEXING_THREAD_STACK_BYTES
            }
            Err(error) => {
                warn!(
                    env = INDEXING_THREAD_STACK_SIZE_ENV,
                    value = %raw,
                    %error,
                    default = DEFAULT_INDEXING_THREAD_STACK_BYTES,
                    "invalid indexing thread stack size; using default"
                );
                DEFAULT_INDEXING_THREAD_STACK_BYTES
            }
        },
        Err(_) => DEFAULT_INDEXING_THREAD_STACK_BYTES,
    }
}

/// Env override for the worker count of the indexing and query pools. They
/// are the ONLY background machinery an embed-feature index load creates
/// (lazy, compute only — no watchers/timers/runtimes), so a tight-RAM PID-1
/// embedder can cap them explicitly. Invalid or zero values fall back to
/// rayon's default.
const INDEXING_THREADS_ENV: &str = "SYMFORGE_INDEXING_THREADS";

fn indexing_thread_count() -> Option<usize> {
    let raw = std::env::var(INDEXING_THREADS_ENV).ok()?;
    match raw.trim().parse::<usize>() {
        Ok(count) if count >= 1 => Some(count),
        _ => {
            warn!(
                env = INDEXING_THREADS_ENV,
                value = %raw,
                "ignoring invalid indexing thread count; using rayon default"
            );
            None
        }
    }
}

fn indexing_thread_pool() -> &'static rayon::ThreadPool {
    INDEXING_THREAD_POOL.get_or_init(|| build_bounded_pool("symforge-index"))
}

fn indexing_batches<T: Sync, R: Send>(
    pool: &rayon::ThreadPool,
    entries: &[T],
    process: impl Fn(&[T]) -> Vec<R> + Sync,
) -> Vec<R> {
    let batch_size = pool.current_num_threads().saturating_mul(16).max(64);
    if entries.len() <= batch_size {
        return pool.install(|| process(entries));
    }
    let mut output = Vec::with_capacity(entries.len());
    for batch in entries.chunks(batch_size) {
        output.extend(pool.install(|| process(batch)));
    }
    output
}

/// Pool for [`ordered_parallel_map`], kept apart from the indexing pool: a
/// rayon worker serves its own and stolen work before injected jobs, so a
/// query installed into a pool busy with an admission parse would wait for
/// that parse to drain. Same thread cap and stack size as the indexing pool.
static QUERY_THREAD_POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();

fn query_thread_pool() -> &'static rayon::ThreadPool {
    QUERY_THREAD_POOL.get_or_init(|| build_bounded_pool("symforge-query"))
}

fn build_bounded_pool(name: &'static str) -> rayon::ThreadPool {
    let builder =
        rayon::ThreadPoolBuilder::new().thread_name(move |index| format!("{name}-{index}"));
    let builder = match indexing_thread_count() {
        Some(count) => {
            info!(
                count,
                pool = name,
                env = INDEXING_THREADS_ENV,
                "initializing thread pool with explicit worker count"
            );
            builder.num_threads(count)
        }
        None => builder,
    };

    #[cfg(windows)]
    let builder = {
        let stack_size = indexing_thread_stack_size();
        info!(
            stack_size,
            pool = name,
            env = INDEXING_THREAD_STACK_SIZE_ENV,
            "initializing thread pool with explicit worker stack size"
        );
        builder.stack_size(stack_size)
    };

    builder.build().expect("thread pool should initialize")
}

thread_local! {
    static SERIAL_ORACLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test-only: run `work` with every [`ordered_parallel_map`] on this thread
/// (and the paths that gate a fast lane on [`serial_oracle_active`]) taking
/// the original serial route, so a test can compare both over one corpus.
#[cfg(test)]
pub(crate) fn with_serial_oracle<R>(work: impl FnOnce() -> R) -> R {
    SERIAL_ORACLE.with(|flag| flag.set(true));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    SERIAL_ORACLE.with(|flag| flag.set(false));
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Whether the calling thread is inside [`with_serial_oracle`]; always false
/// outside tests.
pub(crate) fn serial_oracle_active() -> bool {
    SERIAL_ORACLE.with(std::cell::Cell::get)
}

/// Map `items` on the query pool, returning results in input order. The pool
/// is bounded and separate from the indexing pool, so a running admission
/// parse cannot delay it. Callers must be off the async runtime's workers
/// (the tool handlers run inside `off_async_worker`).
pub(crate) fn ordered_parallel_map<T, R>(
    items: &[T],
    work: impl Fn(&T) -> R + Sync + Send,
) -> Vec<R>
where
    T: Sync,
    R: Send,
{
    if serial_oracle_active() || items.len() < 2 {
        return items.iter().map(work).collect();
    }
    query_thread_pool().install(|| items.par_iter().map(work).collect())
}

/// Env override for the peak concurrent in-memory read budget enforced during
/// the admission gate. Value is parsed as a byte count.
const MAX_INFLIGHT_BYTES_ENV: &str = "SYMFORGE_MAX_INFLIGHT_BYTES";

/// Default peak concurrent in-memory read budget: 512 MiB. High enough that
/// normal repositories never block on it (their files are tiny), but low
/// enough to bound peak resident memory when a tree contains many large
/// recognized-source files that would otherwise be read fully in parallel.
const DEFAULT_MAX_INFLIGHT_BYTES: u64 = 512 * 1024 * 1024;

/// Bounds the peak concurrent in-memory bytes consumed by full-file reads.
///
/// The cumulative byte cap in discovery limits total tree size, but says
/// nothing about how much is resident *at once*. The admission gate reads every
/// `Normal`-tier file fully into a `Vec<u8>` in parallel via Rayon. Today the
/// per-file read ceiling on that path is `METADATA_ONLY_BYTES` (1 MiB) — larger
/// files are classified `MetadataOnly` and skipped without a read — so peak is
/// already `num_threads * up-to-1-MiB`. Every admitted read reserves its declared
/// size before access and holds that permit through parse and staged hand-off.
/// Callers reject a file larger than the total budget before allocation.
struct InflightByteBudget {
    total: u64,
    state: std::sync::Mutex<u64>,
    available: std::sync::Condvar,
}

impl InflightByteBudget {
    fn new(total: u64) -> Self {
        // A zero budget would deadlock acquisition; clamp to at least 1 byte.
        let total = total.max(1);
        Self {
            total,
            state: std::sync::Mutex::new(total),
            available: std::sync::Condvar::new(),
        }
    }

    fn from_env() -> Self {
        let total = std::env::var(MAX_INFLIGHT_BYTES_ENV)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_MAX_INFLIGHT_BYTES);
        Self::new(total)
    }

    /// Acquire permits for `bytes`, blocking until enough budget is free.
    ///
    /// The requested amount is clamped to the total budget so that a single
    /// file larger than the entire budget never deadlocks — it waits until the
    /// budget is fully free, then runs alone. Returns an owned guard that
    /// releases the permits (and wakes waiters) on drop. The guard is owned (it
    /// holds an `Arc` to the budget) so it can travel alongside the file's bytes
    /// and be released only once those bytes are dropped.
    fn acquire(self: &Arc<Self>, bytes: u64) -> InflightPermit {
        let want = bytes.min(self.total).max(1);
        let mut available = self.state.lock().expect("inflight budget mutex poisoned");
        while *available < want {
            available = self
                .available
                .wait(available)
                .expect("inflight budget condvar poisoned");
        }
        *available -= want;
        InflightPermit {
            budget: Arc::clone(self),
            held: want,
        }
    }

    /// Currently free budget, in bytes. Test-only observation hook.
    #[cfg(test)]
    fn available_bytes(&self) -> u64 {
        *self.state.lock().expect("inflight budget mutex poisoned")
    }
}

/// Configured peak in-flight admission byte budget (M-001 health surface).
///
/// This is operational health state, not manifest identity (data-model.md
/// §ManifestResourceUsage: "In-flight/peak/derived-state usage is operational
/// health state"), so it is reconstructed from the same env source the
/// admission gate uses rather than stored in the published generation.
pub fn configured_inflight_byte_budget() -> u64 {
    InflightByteBudget::from_env().total
}

/// RAII permit that returns its held bytes to the [`InflightByteBudget`] and
/// wakes waiters on drop. Dropping it is the point at which the large file's
/// bytes are considered no longer in flight. Owned (holds an `Arc`) so it can be
/// carried across Rayon stages alongside the bytes it accounts for.
struct InflightPermit {
    budget: Arc<InflightByteBudget>,
    held: u64,
}

impl Drop for InflightPermit {
    fn drop(&mut self) {
        let mut available = self
            .budget
            .state
            .lock()
            .expect("inflight budget mutex poisoned");
        *available += self.held;
        // Wake all waiters: a large release may unblock several small waiters.
        self.budget.available.notify_all();
    }
}

/// Independent resident-byte accounting for content that has crossed from the
/// transient read/parse pipeline into the staged index. A successful hand-off
/// reserves staged capacity first and only then releases the transient permit,
/// so the bytes are continuously accounted without retaining permits for the
/// entire cold-load generation.
struct StagedContentAccounting {
    ceiling: u64,
    used: AtomicU64,
}

impl StagedContentAccounting {
    fn new(ceiling: u64) -> Self {
        Self {
            ceiling,
            used: AtomicU64::new(0),
        }
    }

    fn handoff(&self, bytes: u64, permit: Option<InflightPermit>) -> bool {
        let reserved = self
            .used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|next| *next <= self.ceiling)
            })
            .is_ok();
        drop(permit);
        reserved
    }

    #[cfg(test)]
    fn used_bytes(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StableReadLimits {
    per_file_bytes: u64,
    inflight_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StableReadPass {
    bytes: Option<Vec<u8>>,
    length: u64,
    hash: [u8; 32],
    handle_before: crate::domain::FileStamp,
    handle_after: crate::domain::FileStamp,
    path_after: crate::domain::FileStamp,
}

/// The access layer. Failures carry what the failure site observed
/// ([`AccessFailure`]), so the classifier sees the NT status on Windows.
trait StableReadAccess {
    fn first_pass(&self, path: &Path, max_bytes: usize) -> Result<StableReadPass, AccessFailure>;
    fn second_pass(&self, path: &Path, max_bytes: usize) -> Result<StableReadPass, AccessFailure>;
}

use crate::discovery::os_response::{AccessFailure, OsCause, RetryBudget};

struct FilesystemStableReadAccess;

fn file_stamp_from_metadata(metadata: &std::fs::Metadata) -> crate::domain::FileStamp {
    crate::domain::FileStamp {
        size: metadata.len(),
        created_hint: metadata.created().ok(),
        modified_hint: metadata.modified().ok(),
        platform_id: None,
    }
}

impl FilesystemStableReadAccess {
    /// Every fallible OS call converts its error with `?` on the spot, so
    /// [`AccessFailure::capture`] runs before any other call on this thread.
    fn read_pass(
        path: &Path,
        max_bytes: usize,
        retain_bytes: bool,
    ) -> Result<StableReadPass, AccessFailure> {
        use sha2::{Digest, Sha256};
        use std::io::Read;

        crate::paths::path_must_be_regular_non_link(path)?;
        let mut file = std::fs::File::open(path)?;
        let handle_before = file_stamp_from_metadata(&file.metadata()?);
        if usize::try_from(handle_before.size).map_or(true, |size| size > max_bytes) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stable read exceeded its pre-authorized bound",
            )
            .into());
        }

        let mut bytes = retain_bytes.then(Vec::new);
        if let Some(bytes) = bytes.as_mut() {
            bytes
                .try_reserve_exact(handle_before.size as usize)
                .map_err(|_| std::io::Error::other("stable read reservation failed"))?;
        }
        let mut hasher = Sha256::new();
        let mut length = 0_u64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            length = length
                .checked_add(read as u64)
                .ok_or_else(|| std::io::Error::other("stable read length overflow"))?;
            if length > max_bytes as u64 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stable read exceeded its pre-authorized bound",
                )
                .into());
            }
            hasher.update(&buffer[..read]);
            if let Some(bytes) = bytes.as_mut() {
                bytes.extend_from_slice(&buffer[..read]);
            }
        }

        let handle_after = file_stamp_from_metadata(&file.metadata()?);
        let path_after = file_stamp_from_metadata(&std::fs::symlink_metadata(path)?);
        Ok(StableReadPass {
            bytes,
            length,
            hash: hasher.finalize().into(),
            handle_before,
            handle_after,
            path_after,
        })
    }
}

impl StableReadAccess for FilesystemStableReadAccess {
    fn first_pass(&self, path: &Path, max_bytes: usize) -> Result<StableReadPass, AccessFailure> {
        Self::read_pass(path, max_bytes, true)
    }

    fn second_pass(&self, path: &Path, max_bytes: usize) -> Result<StableReadPass, AccessFailure> {
        Self::read_pass(path, max_bytes, false)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StableReadOutcome {
    Accepted {
        bytes: Vec<u8>,
        hash: [u8; 32],
    },
    HardSkip {
        reason: HardSkipReason,
    },
    Unreadable {
        stage: crate::domain::AccessStage,
        /// The persisted kind ([`OsCause::stored_kind`]).
        kind: crate::domain::AccessErrorKind,
        /// The classified cause; in memory only.
        cause: OsCause,
    },
    UnstableDuringRead,
}

/// A failed pass: torn reads stay `UnstableDuringRead`, every other failure
/// is classified, recorded for health, and reported with its cause.
fn failed_pass(path: &Path, cause: OsCause) -> StableReadOutcome {
    if cause.kind() == std::io::ErrorKind::InvalidData {
        return StableReadOutcome::UnstableDuringRead;
    }
    crate::discovery::os_response::record_failure(path, &cause);
    StableReadOutcome::Unreadable {
        stage: crate::domain::AccessStage::FullRead,
        kind: cause.stored_kind(),
        cause,
    }
}

#[cfg(test)]
fn stable_read_with_access(
    path: &Path,
    scout_stamp: &crate::domain::FileStamp,
    limits: StableReadLimits,
    access: &impl StableReadAccess,
) -> StableReadOutcome {
    stable_read_with_budget(
        path,
        scout_stamp,
        limits,
        access,
        &crate::discovery::os_response::current_budget(),
    )
}

/// One stable read whose transient failures retry within `budget`, which the
/// caller shares across every file of one tool call (FR-020).
fn stable_read_with_budget(
    path: &Path,
    scout_stamp: &crate::domain::FileStamp,
    limits: StableReadLimits,
    access: &impl StableReadAccess,
    budget: &RetryBudget,
) -> StableReadOutcome {
    use crate::discovery::os_response::retry_transient;
    #[cfg(feature = "__test-internals")]
    if let Some((crate::discovery::ForcedAccess::UnstableRead, true)) =
        crate::discovery::forced_access(path)
    {
        return StableReadOutcome::UnstableDuringRead;
    }
    let Ok(max_bytes) = usize::try_from(scout_stamp.size) else {
        return StableReadOutcome::HardSkip {
            reason: HardSkipReason::PerFileCeiling,
        };
    };
    if scout_stamp.size > limits.per_file_bytes || scout_stamp.size > limits.inflight_bytes {
        return StableReadOutcome::HardSkip {
            reason: HardSkipReason::PerFileCeiling,
        };
    }

    let first = match retry_transient(budget, Some(path), || access.first_pass(path, max_bytes)) {
        Ok(first) => first,
        Err(cause) => return failed_pass(path, cause),
    };
    if &first.handle_before != scout_stamp
        || &first.handle_after != scout_stamp
        || &first.path_after != scout_stamp
    {
        return StableReadOutcome::UnstableDuringRead;
    }
    let Some(bytes) = first.bytes else {
        return StableReadOutcome::UnstableDuringRead;
    };
    if first.length != scout_stamp.size
        || usize::try_from(first.length).ok() != Some(bytes.len())
        || first.hash != crate::hash::digest(&bytes)
    {
        return StableReadOutcome::UnstableDuringRead;
    }

    let second = match retry_transient(budget, Some(path), || access.second_pass(path, max_bytes)) {
        Ok(second) => second,
        Err(cause) => return failed_pass(path, cause),
    };
    if &second.handle_before != scout_stamp
        || &second.handle_after != scout_stamp
        || &second.path_after != scout_stamp
        || second.length != first.length
        || second.hash != first.hash
    {
        return StableReadOutcome::UnstableDuringRead;
    }

    StableReadOutcome::Accepted {
        bytes,
        hash: first.hash,
    }
}

fn stable_read_with_retries(
    path: &Path,
    scout_stamp: &crate::domain::FileStamp,
    limits: StableReadLimits,
    access: &impl StableReadAccess,
) -> StableReadOutcome {
    stable_read_with_retries_in(
        &crate::discovery::os_response::current_budget(),
        path,
        scout_stamp,
        limits,
        access,
    )
}

/// [`stable_read_with_retries`] under the caller's shared retry budget.
fn stable_read_with_retries_in(
    budget: &RetryBudget,
    path: &Path,
    scout_stamp: &crate::domain::FileStamp,
    limits: StableReadLimits,
    access: &impl StableReadAccess,
) -> StableReadOutcome {
    const MAX_ATTEMPTS: usize = 3;

    for _ in 0..MAX_ATTEMPTS {
        let outcome = stable_read_with_budget(path, scout_stamp, limits, access, budget);
        if !matches!(outcome, StableReadOutcome::UnstableDuringRead) {
            return outcome;
        }
    }
    StableReadOutcome::UnstableDuringRead
}

pub(crate) fn stable_read_file(
    path: &Path,
    scout_stamp: &crate::domain::FileStamp,
) -> StableReadOutcome {
    stable_read_with_retries(
        path,
        scout_stamp,
        StableReadLimits {
            per_file_bytes: crate::domain::index::HARD_SKIP_BYTES,
            inflight_bytes: InflightByteBudget::from_env().total,
        },
        &FilesystemStableReadAccess,
    )
}

/// Per-file parse status stored in the index.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ParseStatus {
    /// File parsed successfully with no syntax errors.
    Parsed,
    /// File parsed but tree-sitter reported syntax errors; symbols were still extracted.
    PartialParse { warning: String },
    /// File could not be parsed at all; symbols list is empty but content bytes are stored.
    Failed { error: String },
}

/// A single indexed file — all data needed for query and display.
#[derive(Clone, Debug)]
pub struct IndexedFile {
    pub relative_path: String,
    pub language: LanguageId,
    pub classification: FileClassification,
    /// Raw file bytes stored in memory (LIDX-03 — zero disk I/O on read path).
    pub content: Vec<u8>,
    /// Symbols extracted by the parser.
    pub symbols: Vec<SymbolRecord>,
    pub parse_status: ParseStatus,
    pub parse_diagnostic: Option<ParseDiagnostic>,
    pub byte_len: u64,
    pub content_hash: String,
    /// Cross-references extracted by xref::extract_references (Phase 4).
    pub references: Vec<ReferenceRecord>,
    /// Import alias map for this file: alias -> original name.
    pub alias_map: HashMap<String, String>,
    /// Unix timestamp (seconds) of the file's mtime when it was last indexed.
    /// Used by the freshness guard to detect files that changed on disk after indexing.
    /// Zero means mtime was not recorded (indexed before this field was added).
    pub mtime_secs: u64,
    pub secrets: Option<Box<FileSecrets>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSecrets {
    pub unmasked: Box<[u8]>,
    pub masks: Box<[crate::knowledge::masking::MaskSpan]>,
}

/// When a file's disk content was last found equal to its indexed content by
/// hash (spec 036 FR-016). Held beside [`IndexedFile`] in memory only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedStamp {
    pub(crate) size: u64,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) content_hash: String,
    /// The filesystem's own "now" when the content was confirmed: the newest
    /// modification time it had shown this index (review M11), so a host
    /// clock that runs ahead of a network mount cannot widen the trust.
    pub(crate) filesystem_now: Option<SystemTime>,
}

/// A modification time closer than this to the filesystem's newest observed
/// modification time may hide a later same-second, same-size edit (git's racy
/// timestamp rule, measured on the filesystem's clock, not the host's).
/// Conservative constant until filesystems are probed.
pub(crate) const RACY_WINDOW: Duration = Duration::from_secs(2);

#[cfg(test)]
mod racy_rule_tests {
    use super::*;

    /// Review M11: a host clock far ahead of the filesystem's must not make
    /// a same-second stamp trusted; only the filesystem's own clock counts.
    #[test]
    fn trust_reads_the_filesystem_clock_not_the_host() {
        let fs_now = std::time::UNIX_EPOCH + Duration::from_secs(1_000);
        let stamp = |modified_secs: u64| VerifiedStamp {
            size: 4,
            modified: Some(std::time::UNIX_EPOCH + Duration::from_secs(modified_secs)),
            content_hash: "h".to_string(),
            filesystem_now: Some(fs_now),
        };
        // Same second as the filesystem's newest time: never trusted, however
        // late the host clock says it is.
        let same = stamp(1_000);
        assert!(!same.trusts(4, same.modified, "h"));
        // Control: modified well before the filesystem's newest time.
        let old = stamp(990);
        assert!(old.trusts(4, old.modified, "h"));
        // No filesystem time observed: never trusted.
        let unknown = VerifiedStamp {
            filesystem_now: None,
            ..old.clone()
        };
        assert!(!unknown.trusts(4, unknown.modified, "h"));
    }
}

/// Per-project filesystem clock state behind `observe_filesystem_time`.
#[derive(Default)]
struct FilesystemClock {
    /// Project generation the state below belongs to.
    generation: u64,
    /// Newest plausible modification time observed.
    high_water: Option<SystemTime>,
    /// When the last probe ran, and the modification time it read.
    probe: Option<(Instant, SystemTime)>,
}

/// How often the filesystem clock is re-probed; between probes it advances
/// with the monotonic clock.
const PROBE_REFRESH: Duration = Duration::from_secs(10);
/// Tolerance for a modification time just written past the last probe.
const PROBE_SLACK: Duration = Duration::from_secs(2);
/// The probe file in the project's state directory.
const FILESYSTEM_CLOCK_PROBE: &str = "filesystem-clock.probe";

impl VerifiedStamp {
    /// True when a stat equal to this stamp proves the content unchanged: the
    /// file was last modified well before its content was confirmed.
    pub(crate) fn trusts(&self, size: u64, modified: Option<SystemTime>, hash: &str) -> bool {
        self.size == size
            && self.modified == modified
            && self.content_hash == hash
            && modified
                .zip(self.filesystem_now)
                .is_some_and(|(modified, now)| modified + RACY_WINDOW < now)
    }
}

/// Identifies a single reference within a specific file.
/// Used as a value in `LiveIndex::reverse_index`.
#[derive(Clone, Debug)]
pub struct ReferenceLocation {
    /// Relative path of the file containing the reference.
    pub file_path: String,
    /// Index into `IndexedFile::references` for the specific `ReferenceRecord`.
    pub reference_idx: u32,
}

impl IndexedFile {
    pub fn from_parse_result(result: FileProcessingResult, content: Vec<u8>) -> Self {
        let parse_status = match &result.outcome {
            FileOutcome::Processed => ParseStatus::Parsed,
            FileOutcome::PartialParse { warning } => ParseStatus::PartialParse {
                warning: warning.clone(),
            },
            FileOutcome::Failed { error } => ParseStatus::Failed {
                error: error.clone(),
            },
        };

        // Destructure the result so we can consume references while borrowing symbols.
        let FileProcessingResult {
            relative_path,
            language,
            classification,
            outcome: _,
            parse_diagnostic,
            symbols,
            byte_len,
            content_hash,
            references: raw_references,
            alias_map,
        } = result;

        // Build a set of symbol byte ranges so we can filter definition-site hits
        // (Pitfall 1: a reference whose byte_range exactly matches a symbol's byte_range
        // is the definition itself — not a usage site).
        let symbol_byte_ranges: std::collections::HashSet<(u32, u32)> =
            symbols.iter().map(|s| s.byte_range).collect();

        // Assign enclosing_symbol_index for each reference and skip definition sites.
        let mut references: Vec<ReferenceRecord> = raw_references
            .into_iter()
            .filter(|r| !symbol_byte_ranges.contains(&r.byte_range))
            .collect();
        let lines: Vec<u32> = references.iter().map(|r| r.line_range.0).collect();
        let enclosing = crate::domain::index::find_enclosing_symbols(&symbols, &lines);
        for (r, idx) in references.iter_mut().zip(enclosing) {
            if r.enclosing_symbol_index.is_none() {
                r.enclosing_symbol_index = idx;
            }
        }

        IndexedFile {
            relative_path,
            language,
            classification,
            content,
            symbols,
            parse_status,
            parse_diagnostic,
            byte_len,
            content_hash,
            references,
            alias_map,
            mtime_secs: 0,
            secrets: None,
        }
    }

    pub fn from_admitted_bytes(
        root: Option<&Path>,
        relative_path: &str,
        real: Vec<u8>,
        parse: impl FnOnce(&[u8]) -> FileProcessingResult,
    ) -> Self {
        let masks = crate::knowledge::masking::compute_masks(root, relative_path, &real);
        Self::from_masked_parse(real, masks, parse)
    }

    fn from_masked_parse(
        real: Vec<u8>,
        masks: Vec<crate::knowledge::masking::MaskSpan>,
        parse: impl FnOnce(&[u8]) -> FileProcessingResult,
    ) -> Self {
        if masks.is_empty() {
            return Self::from_parse_result(parse(&real), real);
        }
        let masked = crate::knowledge::masking::apply_masks(&real, &masks);
        let mut file = Self::from_parse_result(parse(&masked), masked);
        file.content_hash = crate::hash::digest_hex(&real);
        file.secrets = Some(Box::new(FileSecrets {
            unmasked: real.into_boxed_slice(),
            masks: masks.into_boxed_slice(),
        }));
        file
    }

    pub fn real_bytes(&self) -> &[u8] {
        self.secrets
            .as_ref()
            .map_or(self.content.as_slice(), |secrets| &secrets.unmasked)
    }

    pub fn masks(&self) -> &[crate::knowledge::masking::MaskSpan] {
        self.secrets.as_ref().map_or(&[], |secrets| &secrets.masks)
    }

    pub(crate) fn with_masks(&self, masks: Vec<crate::knowledge::masking::MaskSpan>) -> Self {
        let (language, classification) = (self.language, self.classification);
        Self::from_masked_parse(self.real_bytes().to_vec(), masks, |bytes| {
            crate::parsing::process_file_with_classification(
                &self.relative_path,
                bytes,
                language,
                classification,
            )
        })
        .with_mtime(self.mtime_secs)
    }

    /// Set the mtime recorded at index time. Call after `from_parse_result` for
    /// callers that have the file metadata available.
    pub fn with_mtime(mut self, mtime_secs: u64) -> Self {
        self.mtime_secs = mtime_secs;
        self
    }
}

impl AsRef<IndexedFile> for IndexedFile {
    fn as_ref(&self) -> &IndexedFile {
        self
    }
}

/// Tracks parse failures during index loading for the circuit breaker.
pub struct CircuitBreakerState {
    total: AtomicUsize,
    failed: AtomicUsize,
    tripped: AtomicBool,
    /// Failure threshold as a fraction (e.g., 0.20 = 20%).
    threshold: f64,
    /// First few failure details (path, reason) for summary reporting.
    failure_details: Mutex<Vec<(String, String)>>,
}

impl Clone for CircuitBreakerState {
    fn clone(&self) -> Self {
        Self {
            total: AtomicUsize::new(self.total.load(Ordering::Relaxed)),
            failed: AtomicUsize::new(self.failed.load(Ordering::Relaxed)),
            tripped: AtomicBool::new(self.tripped.load(Ordering::Relaxed)),
            threshold: self.threshold,
            failure_details: Mutex::new(self.failure_details.lock().clone()),
        }
    }
}

impl CircuitBreakerState {
    /// Create with an explicit threshold (for testability).
    pub fn new(threshold: f64) -> Self {
        Self {
            total: AtomicUsize::new(0),
            failed: AtomicUsize::new(0),
            tripped: AtomicBool::new(false),
            threshold,
            failure_details: Mutex::new(Vec::new()),
        }
    }

    /// Create using the `SYMFORGE_CB_THRESHOLD` env var, defaulting to 0.20.
    pub fn from_env() -> Self {
        let threshold = std::env::var("SYMFORGE_CB_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.20);
        Self::new(threshold)
    }

    pub fn record_success(&self) {
        self.total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_failure(&self, path: &str, reason: &str) {
        self.total.fetch_add(1, Ordering::Relaxed);
        self.failed.fetch_add(1, Ordering::Relaxed);

        let mut details = self.failure_details.lock();
        if details.len() < 5 {
            details.push((path.to_string(), reason.to_string()));
        }
    }

    /// Returns `true` when the failure rate exceeds the threshold.
    ///
    /// IMPORTANT: returns `false` when fewer than 5 files have been processed
    /// (minimum-file guard prevents spurious trips on tiny repos).
    pub fn should_abort(&self) -> bool {
        let total = self.total.load(Ordering::Relaxed);
        if total < 5 {
            return false;
        }
        let failed = self.failed.load(Ordering::Relaxed);
        let rate = failed as f64 / total as f64;
        if rate > self.threshold {
            self.tripped.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::Relaxed)
    }

    /// One-line summary plus top failure details.
    pub fn summary(&self) -> String {
        let total = self.total.load(Ordering::Relaxed);
        let failed = self.failed.load(Ordering::Relaxed);
        let rate = if total > 0 {
            (failed as f64 / total as f64 * 100.0) as u32
        } else {
            0
        };

        let details = self.failure_details.lock();
        let top_failures: Vec<String> = details
            .iter()
            .take(3)
            .map(|(p, r)| format!("  - {p}: {r}"))
            .collect();

        let mut msg = format!(
            "circuit breaker tripped: {failed}/{total} files failed ({rate}% > {}%)",
            (self.threshold * 100.0) as u32
        );
        if !top_failures.is_empty() {
            msg.push_str("\nTop failures:\n");
            msg.push_str(&top_failures.join("\n"));
        }
        msg
    }
}

/// Overall state of the index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexState {
    /// Index was constructed with empty() — no files loaded yet.
    Empty,
    Loading,
    Ready,
    CircuitBreakerTripped {
        summary: String,
    },
}

/// Where the current in-memory index contents were sourced from.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IndexLoadSource {
    EmptyBootstrap,
    FreshLoad,
    SnapshotRestore,
}

impl IndexLoadSource {
    /// Stable wire spelling, shared by the `health` runtime line, the
    /// `symforge/project_evidence` `_meta` block, and `scripts/verify-tools.cjs`.
    ///
    /// Do NOT reintroduce `format!("{:?}", ..)` at any of those sites: the Debug
    /// spelling (`EmptyBootstrap`) and this one (`empty_bootstrap`) then drift
    /// apart across surfaces that are compared against each other.
    pub fn label(self) -> &'static str {
        match self {
            Self::EmptyBootstrap => "empty_bootstrap",
            Self::FreshLoad => "fresh_load",
            Self::SnapshotRestore => "snapshot_restore",
        }
    }
}

const SNAPSHOT_VERIFY_MISMATCH_PATH_LIMIT: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotVerifyReport {
    pub mismatch_count: usize,
    pub mismatched_paths: Vec<String>,
    /// Why the mismatches exist, in words an agent can act on. `None` when
    /// nothing needed explaining.
    pub reason: Option<String>,
    /// Restored paths the verify could not reconcile, with why. Their rows
    /// are withheld from every query lane, their catalog entries stay, and a
    /// direct request is refused with the reason. A later successful re-read
    /// of the path through the canonical single-file seam releases it.
    pub unverified: Arc<BTreeMap<String, String>>,
    /// Why discovering new files failed, with the project root elided. Files
    /// added since the snapshot may then be missing; no path stands for them.
    pub discovery_error: Option<String>,
}

impl SnapshotVerifyReport {
    pub fn from_mismatched_paths(mut paths: Vec<String>) -> Self {
        paths.sort();
        paths.dedup();
        let mismatch_count = paths.len();
        paths.truncate(SNAPSHOT_VERIFY_MISMATCH_PATH_LIMIT);
        Self {
            mismatch_count,
            mismatched_paths: paths,
            reason: None,
            unverified: Arc::default(),
            discovery_error: None,
        }
    }

    pub fn with_reason(mut self, reason: String) -> Self {
        if !reason.is_empty() {
            self.reason = Some(reason);
        }
        self
    }

    pub fn with_unverified(mut self, unverified: BTreeMap<String, String>) -> Self {
        self.unverified = Arc::new(unverified);
        self
    }

    pub fn with_discovery_error(mut self, discovery_error: Option<String>) -> Self {
        self.discovery_error = discovery_error;
        self
    }

    pub fn empty() -> Self {
        Self {
            mismatch_count: 0,
            mismatched_paths: Vec::new(),
            reason: None,
            unverified: Arc::default(),
            discovery_error: None,
        }
    }

    /// Whether this verify found anything it could not vouch for.
    pub fn has_mismatches(&self) -> bool {
        self.mismatch_count > 0 || self.discovery_error.is_some()
    }

    /// Settle one withheld path. It leaves the unverified set, the mismatch
    /// count and the listed paths together, so status never reports a count
    /// that disagrees with what is withheld.
    fn drop_unverified(&mut self, path: &str) -> bool {
        if !self.unverified.contains_key(path) {
            return false;
        }
        Arc::make_mut(&mut self.unverified).remove(path);
        self.mismatch_count = self.mismatch_count.saturating_sub(1);
        self.mismatched_paths
            .retain(|mismatched| mismatched != path);
        true
    }

    pub fn omitted_path_count(&self) -> usize {
        self.mismatch_count
            .saturating_sub(self.mismatched_paths.len())
    }
}

/// How a snapshot verify resolves: its report, and for every path it could
/// not reconcile, the restored row the stat pass saw. Only a row still
/// identical to that one is withheld; a row another writer republished since
/// is that writer's, and current.
pub(crate) struct SnapshotVerifyCompletion {
    pub report: SnapshotVerifyReport,
    pub restored_rows: Vec<(String, Option<Arc<IndexedFile>>)>,
}

impl From<SnapshotVerifyReport> for SnapshotVerifyCompletion {
    fn from(report: SnapshotVerifyReport) -> Self {
        Self {
            report,
            restored_rows: Vec::new(),
        }
    }
}

const SNAPSHOT_VERIFY_PHASE_STAT_PASS: u8 = 0;
const SNAPSHOT_VERIFY_PHASE_REVERIFY: u8 = 1;
const SNAPSHOT_VERIFY_PHASE_PUBLISH: u8 = 2;
const SNAPSHOT_VERIFY_PHASE_SPOT_CHECK: u8 = 3;

/// Live progress of a running snapshot verification.
///
/// Shared, not copied: every clone of the published index points at the same
/// counters, so the verify reports progress without minting a publication per
/// step. On a large repository one publication costs minutes, which is the
/// very thing this progress exists to explain.
#[derive(Clone, Debug)]
pub struct SnapshotVerifyProgress(Arc<SnapshotVerifyCounters>);

#[derive(Debug)]
struct SnapshotVerifyCounters {
    started_at: SystemTime,
    restored_files: usize,
    phase: std::sync::atomic::AtomicU8,
    total: AtomicUsize,
    processed: AtomicUsize,
}

impl PartialEq for SnapshotVerifyProgress {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SnapshotVerifyProgress {}

impl SnapshotVerifyProgress {
    pub fn started(started_at: SystemTime, restored_files: usize) -> Self {
        Self(Arc::new(SnapshotVerifyCounters {
            started_at,
            restored_files,
            phase: std::sync::atomic::AtomicU8::new(SNAPSHOT_VERIFY_PHASE_STAT_PASS),
            total: AtomicUsize::new(0),
            processed: AtomicUsize::new(0),
        }))
    }

    pub fn started_at(&self) -> SystemTime {
        self.0.started_at
    }

    /// End of the stat pass: the spot check re-reads `total` restored files.
    pub fn start_spot_check(&self, total: usize) {
        self.0.total.store(total, Ordering::Release);
        self.0.processed.store(0, Ordering::Release);
        self.0
            .phase
            .store(SNAPSHOT_VERIFY_PHASE_SPOT_CHECK, Ordering::Release);
    }

    /// End of the spot check: the verify now re-reads `total` files.
    pub fn start_reverify(&self, total: usize) {
        self.0.processed.store(0, Ordering::Release);
        self.0.total.store(total, Ordering::Release);
        self.0
            .phase
            .store(SNAPSHOT_VERIFY_PHASE_REVERIFY, Ordering::Release);
    }

    pub fn add_processed(&self, files: usize) {
        self.0.processed.fetch_add(files, Ordering::AcqRel);
    }

    pub fn enter_publish(&self) {
        self.0
            .phase
            .store(SNAPSHOT_VERIFY_PHASE_PUBLISH, Ordering::Release);
    }

    /// One-line `key=value` rendering shared by health, status, and the
    /// loading guard, so every surface reports the same phase and counts.
    pub fn describe(&self) -> String {
        let elapsed = self
            .0
            .started_at
            .elapsed()
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let restored = self.0.restored_files;
        let processed = self.0.processed.load(Ordering::Acquire);
        let total = self.0.total.load(Ordering::Acquire);
        match self.0.phase.load(Ordering::Acquire) {
            SNAPSHOT_VERIFY_PHASE_STAT_PASS => {
                format!("phase=stat_pass restored_files={restored} elapsed={elapsed}s")
            }
            SNAPSHOT_VERIFY_PHASE_SPOT_CHECK => format!(
                "phase=spot_check processed={processed}/{total} restored_files={restored} \
                 elapsed={elapsed}s"
            ),
            SNAPSHOT_VERIFY_PHASE_REVERIFY => format!(
                "phase=reverify processed={processed}/{total} restored_files={restored} \
                 elapsed={elapsed}s"
            ),
            _ => format!(
                "phase=publish processed={processed}/{total} restored_files={restored} \
                 elapsed={elapsed}s"
            ),
        }
    }
}

/// Reconciliation status after restoring from a persisted snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotVerifyState {
    NotNeeded,
    Pending,
    Running(SnapshotVerifyProgress),
    Completed(SnapshotVerifyReport),
    /// The verify died before it could resolve. Nothing it proved is known,
    /// so the restored rows stay hidden and the index reports degraded until
    /// a rebuild from source (`index_folder`) replaces them.
    Failed(SnapshotVerifyReport),
}

impl SnapshotVerifyState {
    pub fn completed_without_mismatches() -> Self {
        Self::Completed(SnapshotVerifyReport::empty())
    }

    pub fn completed_with_mismatches(paths: Vec<String>) -> Self {
        Self::Completed(SnapshotVerifyReport::from_mismatched_paths(paths))
    }
}

/// Compact published status label for handle-level state consumers.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PublishedIndexStatus {
    Empty,
    Loading,
    Ready,
    Degraded,
}

/// Lightweight published state captured from the live index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedIndexState {
    pub generation: u64,
    pub status: PublishedIndexStatus,
    pub degraded_summary: Option<String>,
    pub file_count: usize,
    pub parsed_count: usize,
    pub partial_parse_count: usize,
    pub unexpected_partial_parse_count: usize,
    pub expected_vendor_partial_parse_count: usize,
    /// SF-STRESS-009: counts of partial parses heuristically (path-based) bucketed
    /// as machine-generated, test-fixture, or template-DSL noise. Carried across
    /// the daemon-proxy boundary so proxied health reports the same buckets.
    pub expected_generated_partial_parse_count: usize,
    pub expected_test_fixture_partial_parse_count: usize,
    pub expected_template_dsl_partial_parse_count: usize,
    /// SF-004: count of partial parses excused as a framework template grammar
    /// limitation (Angular `@if`/`@for`/... in `.html`). Carried across the
    /// daemon-proxy boundary so proxied health reports the same third bucket.
    pub expected_framework_partial_parse_count: usize,
    /// SF-003: count of partial parses excused as a host-language grammar
    /// limitation (TypeScript `import('mod').Member[]` import-type arrays).
    /// Carried across the daemon-proxy boundary so proxied health reports the
    /// same bucket and the registry total stays in sync with the header.
    pub expected_language_partial_parse_count: usize,
    pub failed_count: usize,
    pub partial_parse_files: Vec<String>,
    pub unexpected_partial_parse_files: Vec<String>,
    pub expected_vendor_partial_parse_files: Vec<String>,
    /// SF-STRESS-009: bounded lists of the heuristic generated/test-fixture/
    /// template-DSL partial-parse buckets.
    pub expected_generated_partial_parse_files: Vec<String>,
    pub expected_test_fixture_partial_parse_files: Vec<String>,
    pub expected_template_dsl_partial_parse_files: Vec<String>,
    /// SF-004: bounded list of framework-template partial-parse files.
    pub expected_framework_partial_parse_files: Vec<String>,
    /// SF-003: bounded list of host-language-limitation partial-parse files.
    pub expected_language_partial_parse_files: Vec<String>,
    pub failed_files: Vec<(String, String)>,
    pub symbol_count: usize,
    pub loaded_at_system: SystemTime,
    pub load_duration: Duration,
    pub load_source: IndexLoadSource,
    pub snapshot_verify_state: SnapshotVerifyState,
    pub is_empty: bool,
    /// Admission tier counts: (Tier1 indexed, Tier2 metadata-only, Tier3 hard-skipped).
    pub tier_counts: (usize, usize, usize),
    /// Reason the index is empty at startup (LocalEmpty branch). Surfaced as
    /// a banner in `health` output. `None` when the index has files.
    pub local_empty_reason: Option<String>,
    /// SF-009: count of Tier-1 indexed files that are NOT git-tracked AND NOT
    /// gitignored. Carried across the daemon-proxy boundary (no serde) so
    /// proxied health reports the same "indexed untracked files: N" surfacing.
    /// Fails open to `0` (see `HealthStats::untracked_indexed`).
    pub untracked_indexed: usize,
    /// Normalized filesystem root the published index was built from. `None`
    /// for an empty bootstrap index. Read by `SymForgeServer::ensure_local_index`
    /// to detect a project switch (root mismatch) and force a fresh reload, so
    /// no caller must remember to call `reset_to_empty` to avoid serving a stale
    /// project. Always populated via [`normalize_root`] for stable comparison.
    pub indexed_root: Option<PathBuf>,
}

/// One immutable externally observable repository generation.
///
/// Gate E grows this core bundle with source identity, canonical manifest, and
/// code-signal metadata. Live content, health, and outline already share this
/// single publication root so readers cannot observe mixed swaps.
pub struct CodeSignalsSnapshot {
    pub state: super::git_temporal::GitTemporalState,
    pub temporal: Arc<super::git_temporal::GitTemporalIndex>,
    pub computed_for_content_generation: u64,
    pub computed_for_source_version: SourceVersion,
    pub coverage: Arc<HistoryCoverage>,
}

pub struct PublishedGeneration {
    pub publication_generation: u64,
    pub content_generation: u64,
    pub project_generation: u64,
    pub source: Option<Arc<SourceIdentity>>,
    pub source_version: Option<Arc<SourceVersion>>,
    pub freshness: Arc<FreshnessStatus>,
    /// The scout plan published with `freshness`. A reader judging what this
    /// publication may have missed (`freshen::observed_publication`) pairs the
    /// two from one generation, without the writer lock.
    pub scout_plan: Option<Arc<discovery::ScoutPlan>>,
    pub manifest: Option<Arc<RepositoryManifest>>,
    pub code_signals: Arc<CodeSignalsSnapshot>,
    pub bridge: Arc<KnowledgeBridge>,
    pub authority: Arc<KnowledgeAuthorityView>,
    pub live: Arc<LiveIndex>,
    pub health: Arc<PublishedIndexState>,
    pub outline: Arc<RepoOutlineView>,
    /// Issue #876: `live`'s memory figures, counted at most once per
    /// generation. Every construction starts it empty (`OnceLock::new()`); a
    /// generation is immutable once built, so the count can never go stale.
    pub memory_counts: std::sync::OnceLock<IndexMemoryCounts>,
    /// Code Mode's refused and withheld paths for `live`, built at most once
    /// per generation for the same reason as `memory_counts`.
    pub code_mode_withheld: std::sync::OnceLock<super::search::CodeModeWithheld>,
}

/// What one published index holds, counted from its file map and trigram index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexMemoryCounts {
    pub files: usize,
    pub content_bytes: usize,
    pub references: usize,
    pub trigram_entries: usize,
}

impl IndexMemoryCounts {
    pub(crate) fn count(index: &LiveIndex) -> Self {
        let (content_bytes, references) =
            index.files.values().fold((0, 0), |(bytes, refs), file| {
                (bytes + file.content.len(), refs + file.references.len())
            });
        Self {
            files: index.files.len(),
            content_bytes,
            references,
            trigram_entries: index.trigram_index.posting_count(),
        }
    }
}

impl PublishedGeneration {
    /// This generation's memory figures: counted on first request, then read.
    pub fn memory_counts(&self) -> IndexMemoryCounts {
        *self
            .memory_counts
            .get_or_init(|| IndexMemoryCounts::count(&self.live))
    }

    pub fn source_response_envelope(&self) -> Option<SourceResponseEnvelope> {
        let manifest = self.manifest.as_ref()?;
        Some(SourceResponseEnvelope {
            source: self.source.as_ref()?.as_ref().clone(),
            source_version: self.source_version.as_ref()?.as_ref().clone(),
            publication_generation: self.publication_generation,
            content_generation: self.content_generation,
            freshness: self.freshness.as_ref().clone(),
            manifest_digest: manifest.digest.clone(),
            coverage: manifest.coverage,
        })
    }
}

pub struct PublishedSourceSet {
    pub registry_generation: u64,
    pub current_source_id: SourceId,
    pub sources: BTreeMap<SourceId, Arc<PublishedGeneration>>,
}

impl PublishedSourceSet {
    pub fn current_generation(&self) -> Arc<PublishedGeneration> {
        Arc::clone(
            self.sources
                .get(&self.current_source_id)
                .expect("published source set must contain its current source"),
        )
    }

    /// Build the next source set after a P0 (current-worktree) publish.
    ///
    /// Preserves every P1 ref/worktree lane, replaces only the current lane,
    /// and bumps `registry_generation`. If the current source identity changed
    /// (e.g. branch/working-tree switch) the prior current lane is dropped so it
    /// is not stranded as a phantom lane. This mirrors the P1 lane discipline in
    /// `publish_ref_source`: a publish only ever rewrites its own source entry.
    fn next_after_current_publish(
        &self,
        current_source_id: SourceId,
        current_generation: Arc<PublishedGeneration>,
    ) -> PublishedSourceSet {
        let mut sources = self.sources.clone();
        if self.current_source_id != current_source_id {
            sources.remove(&self.current_source_id);
        }
        sources.insert(current_source_id.clone(), current_generation);
        PublishedSourceSet {
            registry_generation: self.registry_generation.saturating_add(1),
            current_source_id,
            sources,
        }
    }
}

fn unbound_source_id() -> SourceId {
    SourceId::new("symforge:unbound-source")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicationFence {
    pub publication_generation: u64,
    pub content_generation: u64,
    pub project_generation: u64,
}

impl PublicationFence {
    pub(crate) fn from_published(published: &PublishedGeneration) -> Self {
        Self {
            publication_generation: published.publication_generation,
            content_generation: published.content_generation,
            project_generation: published.project_generation,
        }
    }
}

pub(crate) struct IndexedFilePublicationReceipt {
    pub published: Arc<PublishedGeneration>,
    pub snapshot_created: bool,
}

/// Outcome of a fenced single-file removal. Only `Removed` published.
pub(crate) enum FencedRemoval {
    /// The path was held (parsed file, manifest row, or scout entry) and its
    /// removal published; the receipt is the winning publication.
    Removed(Arc<PublishedGeneration>),
    /// Confirmed under the write lock: nothing holds this path — no parsed
    /// file, no manifest row, no scout entry. There is no removal to publish;
    /// publishing anyway would mint a new publication out of a failed
    /// observation (the D14 defect).
    NothingHeld,
    /// A fence rejected the removal (stale generation/publication, changed
    /// scout base, recreated path, or a poisoned mutation). Nothing published.
    Rejected,
}

pub(crate) enum ScopedRemovalResult {
    Removed,
    NothingHeld,
    Rejected,
    NotExcluded,
    ProofFailed(String),
}

/// One path the snapshot verify re-read off-lock, ready for a batch publish.
pub(crate) struct SnapshotVerifiedFile {
    pub path: String,
    pub scouted: crate::domain::ScoutedEntry,
    pub admission: SnapshotVerifiedAdmission,
    /// Content hash of the row the stat pass saw; `None` when it held no row.
    pub base_hash: Option<String>,
}

impl SnapshotVerifiedFile {
    /// Content bytes this prepared row will hold once published.
    pub(crate) fn resident_bytes(&self) -> usize {
        match &self.admission {
            SnapshotVerifiedAdmission::Indexed { file, .. } => file.content.len(),
            SnapshotVerifiedAdmission::Terminal(_) => 0,
        }
    }
}

pub(crate) enum SnapshotVerifiedAdmission {
    Indexed {
        file: Box<IndexedFile>,
        targets: crate::domain::IndexTargets,
    },
    /// Metadata-only or hard-skip: no resident row, only the catalog entry.
    Terminal(FileDisposition),
}

/// What one snapshot-verify publication did, path by path.
#[derive(Debug, Default)]
pub(crate) struct SnapshotVerifyBatchReceipt {
    pub removed: Vec<String>,
    pub indexed: Vec<String>,
    pub terminal: Vec<String>,
    /// Terminal admissions that matched what the index already held.
    pub unchanged: Vec<String>,
    /// Rows another writer republished after the stat pass: already newer.
    pub superseded: Vec<String>,
    /// Paths the disk moved since they were prepared; for the canonical seam.
    pub refused: Vec<String>,
    /// The verify state was resolved in this same publication.
    pub completed: bool,
}

/// Test-only fault injection: the next `update_file` of this path panics once,
/// after inserting the row and before updating its indices, standing in for
/// any panic that leaves a row half applied.
#[cfg(test)]
pub(crate) fn snapshot_verify_test_panic_path() -> &'static parking_lot::Mutex<Option<String>> {
    static PATH: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);
    &PATH
}

/// Progress may only move a verification that has not resolved yet.
fn verify_in_flight(state: &SnapshotVerifyState) -> bool {
    matches!(
        state,
        SnapshotVerifyState::Pending | SnapshotVerifyState::Running(_)
    )
}

/// Whether the file still has the size and mtime it was read at.
#[cfg(any(not(feature = "embed"), test))]
#[cfg(any(test, not(any(feature = "server", feature = "embed"))))]
fn snapshot_verified_stamp_matches(scouted: &crate::domain::ScoutedEntry) -> bool {
    let Some(path) = scouted.absolute_path.as_deref() else {
        return false;
    };
    std::fs::metadata(path).is_ok_and(|meta| {
        meta.len() == scouted.stamp.size && meta.modified().ok() == scouted.stamp.modified_hint
    })
}

pub struct PreparedKnowledgeBridge {
    fence: PublicationFence,
    bridge: Arc<KnowledgeBridge>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorityPublicationFence {
    pub publication: PublicationFence,
    pub source: Option<SourceIdentity>,
    pub source_version: Option<SourceVersion>,
}

/// Exact repository state a background git-temporal computation is allowed to
/// describe. Publication-only refreshes do not invalidate the work, while any
/// content, source identity, or source-version movement does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitTemporalPublicationFence {
    pub project_generation: u64,
    pub content_generation: u64,
    pub source: Option<SourceIdentity>,
    pub source_version: Option<SourceVersion>,
}

pub struct PreparedKnowledgeAuthority {
    fence: AuthorityPublicationFence,
    authority: Arc<KnowledgeAuthorityView>,
}

struct PreparedDeferredKnowledge {
    fence: PublicationFence,
    bridge: Arc<KnowledgeBridge>,
    authority: Arc<KnowledgeAuthorityView>,
}

#[cfg(test)]
struct ColdKnowledgeFillGate {
    open: Mutex<bool>,
    cv: Condvar,
}

#[cfg(test)]
fn cold_knowledge_fill_gate() -> &'static ColdKnowledgeFillGate {
    static GATE: OnceLock<ColdKnowledgeFillGate> = OnceLock::new();
    GATE.get_or_init(|| ColdKnowledgeFillGate {
        open: Mutex::new(true),
        cv: Condvar::new(),
    })
}

/// Test hook: hold the cold-publish filler before it builds cards.
#[cfg(test)]
fn hold_cold_knowledge_fill_gate() {
    *cold_knowledge_fill_gate().open.lock() = false;
}

#[cfg(test)]
fn release_cold_knowledge_fill_gate() {
    let gate = cold_knowledge_fill_gate();
    *gate.open.lock() = true;
    gate.cv.notify_all();
}

fn wait_for_cold_knowledge_fill_gate() {
    #[cfg(test)]
    {
        let gate = cold_knowledge_fill_gate();
        let mut open = gate.open.lock();
        while !*open {
            gate.cv.wait(&mut open);
        }
    }
}

fn spawn_deferred_knowledge_publication(handle: &Arc<SharedIndexHandle>) {
    spawn_deferred_knowledge_publication_inner(handle, false);
}

/// `write_locked` is set when the caller already holds `write_mutex`. Thread
/// spawn failure then installs partial coverage without locking again:
/// `parking_lot::Mutex` is not reentrant, and the cold publish runs inside
/// that lock.
fn spawn_deferred_knowledge_publication_inner(handle: &Arc<SharedIndexHandle>, write_locked: bool) {
    if !matches!(
        handle.published_generation().bridge.coverage,
        DerivedCoverage::Loading
    ) {
        return;
    }
    let background = Arc::clone(handle);
    if let Err(error) = std::thread::Builder::new()
        .name("symforge-knowledge-bridge".to_string())
        .spawn(move || {
            let filled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                fill_deferred_knowledge_bridge(&background);
            }));
            if filled.is_err() {
                error!("knowledge bridge publication panicked; leaving partial coverage");
                background.abandon_loading_knowledge_as_partial();
            }
        })
    {
        error!(%error, "failed to spawn knowledge bridge publication");
        if write_locked {
            handle.abandon_loading_knowledge_as_partial_locked();
        } else {
            handle.abandon_loading_knowledge_as_partial();
        }
    }
}

fn fill_deferred_knowledge_bridge(handle: &SharedIndexHandle) {
    wait_for_cold_knowledge_fill_gate();
    for _ in 0..4 {
        let published = handle.published_generation();
        if !matches!(published.bridge.coverage, DerivedCoverage::Loading) {
            return;
        }
        let Some(source) = published.source.as_deref() else {
            handle.abandon_loading_knowledge_as_partial();
            return;
        };
        let fence = PublicationFence::from_published(&published);
        let bridge_phase = Instant::now();
        let bridge = Arc::new(build_knowledge_bridge(
            &published.live,
            source,
            published.content_generation,
            &BridgeLimits::default(),
        ));
        let bridge_elapsed = bridge_phase.elapsed();
        let cards = bridge.cards.len();
        let authority_phase = Instant::now();
        let authority = build_published_authority(
            &published.live,
            published.source.as_deref(),
            published.source_version.as_deref(),
            published.content_generation,
            &bridge,
            &published.code_signals,
            published.manifest.as_deref(),
        );
        let authority_elapsed = authority_phase.elapsed();
        if handle.publish_deferred_knowledge(PreparedDeferredKnowledge {
            fence,
            bridge,
            authority,
        }) {
            info!(
                "publication/knowledge bridge ({} cards) in {:?}",
                cards, bridge_elapsed
            );
            info!("publication/authority in {:?}", authority_elapsed);
            return;
        }
    }
    if matches!(
        handle.published_generation().bridge.coverage,
        DerivedCoverage::Loading
    ) {
        error!("deferred knowledge bridge publication did not install; leaving partial coverage");
        handle.abandon_loading_knowledge_as_partial();
    }
}

fn capture_published_manifest(
    live: &LiveIndex,
    scout_plan: Option<&discovery::ScoutPlan>,
) -> Option<Arc<RepositoryManifest>> {
    let Some(root) = live.indexed_root.as_deref() else {
        // An empty bootstrap index legitimately has no root yet. A POPULATED one
        // publishing without a root is the unbound-knowledge defect: the manifest,
        // source identity, source version and knowledge bridge are all silently
        // dropped downstream, and the receipt prints `source=unknown`.
        if !live.is_empty {
            if live.load_source() == IndexLoadSource::EmptyBootstrap {
                // A bootstrap placeholder admitting a file before a root is bound
                // is already modelled by `index_state()` (health_view.rs), which
                // reports Loading or Empty rather than Ready, so no answer is
                // served off this generation. It fires on every publication in
                // that window — measured at ~10 per healthy cold start — so
                // warning here would train the reader to ignore the level that
                // carries the real defect below.
                //
                // Deliberately NOT called "transient": `EmptyBootstrap` alone
                // cannot tell a load that is coming from one that already failed
                // (`main`'s cold-start reload logs that failure on its error
                // branch; this site cannot see it).
                // Claiming transience here would assert something this function
                // never observed.
                debug!(
                    files = live.files.len(),
                    local_empty_reason = live.local_empty_reason().is_some(),
                    "bootstrap placeholder published with no indexed_root; guarded as not-Ready"
                );
            } else {
                warn!(
                    files = live.files.len(),
                    load_source = live.load_source().label(),
                    "publishing a non-empty index with no indexed_root; source identity unbound"
                );
            }
        }
        return None;
    };
    let canonical_root = match dunce::canonicalize(root) {
        Ok(canonical_root) => canonical_root,
        Err(error) => {
            warn!(
                root = %root.display(),
                %error,
                "failed to canonicalize the indexed root; publishing without source identity"
            );
            return None;
        }
    };
    let project_id = crate::discovery::project_id_for_canonical_root(&canonical_root);
    let captured = match super::persist::capture_repository_source(&canonical_root, &project_id) {
        Ok(captured) => captured,
        Err(error) => {
            warn!(%error, "failed to capture published source identity");
            return None;
        }
    };
    let coverage = scout_plan.map_or_else(
        || {
            // No scout plan means no reconcile sweep has run, so no path
            // can be settled yet.
            if manifest_requires_degraded_coverage(live, &HashSet::new()) {
                CoverageStatus::Degraded
            } else {
                CoverageStatus::Complete
            }
        },
        |plan| plan.coverage,
    );
    let issues = scout_plan
        .map(|plan| plan.issues.clone())
        .unwrap_or_default();
    let usage = scout_plan
        .map(|plan| plan.usage)
        .unwrap_or_else(|| ManifestResourceUsage {
            catalog_entries: live.manifest_entries.len() as u64,
            catalog_metadata_bytes: serde_json::to_vec(&live.manifest_entries)
                .map(|bytes| bytes.len() as u64)
                .unwrap_or_default(),
            admitted_content_bytes: live.files.values().map(|file| file.byte_len).sum(),
        });
    match RepositoryManifest::new(
        1,
        1,
        crate::knowledge::SECRET_POLICY_VERSION,
        captured.source,
        captured.source_version,
        coverage,
        live.manifest_entries.clone(),
        issues,
        usage,
    ) {
        Ok(manifest) => Some(Arc::new(manifest)),
        Err(error) => {
            warn!(%error, "failed to build canonical published manifest");
            None
        }
    }
}

fn capture_history_coverage(
    live: &LiveIndex,
    temporal_state: &super::git_temporal::GitTemporalState,
) -> Arc<HistoryCoverage> {
    let Some(root) = live.indexed_root.as_deref() else {
        return Arc::new(HistoryCoverage {
            complete_to_root: false,
            limitations: vec![HistoryLimit::Unavailable],
        });
    };
    let mut coverage = super::persist::capture_history_coverage(root);
    let mut add_limit = |limit| {
        if !coverage.limitations.contains(&limit) {
            coverage.limitations.push(limit);
        }
    };
    match temporal_state {
        super::git_temporal::GitTemporalState::Ready => {
            // The shipped temporal index intentionally analyzes a bounded
            // commit/time window and does not follow renames across paths.
            add_limit(HistoryLimit::WindowLimited);
            add_limit(HistoryLimit::RenameFollowLimited);
        }
        super::git_temporal::GitTemporalState::Pending
        | super::git_temporal::GitTemporalState::Computing
        | super::git_temporal::GitTemporalState::Unavailable(_) => {
            add_limit(HistoryLimit::Unavailable);
        }
    }
    coverage.complete_to_root = false;
    Arc::new(coverage)
}

fn build_published_authority(
    live: &LiveIndex,
    source: Option<&SourceIdentity>,
    source_version: Option<&SourceVersion>,
    content_generation: u64,
    bridge: &KnowledgeBridge,
    code_signals: &CodeSignalsSnapshot,
    manifest: Option<&RepositoryManifest>,
) -> Arc<KnowledgeAuthorityView> {
    // Retaining publishes (verify completion, freshness) clone a loading
    // bridge. Building authority from it walks every knowledge file and would
    // put that cost back on the Ready path, and an empty complete ledger
    // would claim the bridge had been read.
    if matches!(bridge.coverage, DerivedCoverage::Loading) {
        return Arc::new(KnowledgeAuthorityView::loading(content_generation));
    }
    let (Some(source), Some(source_version)) = (source, source_version) else {
        return Arc::new(KnowledgeAuthorityView::default());
    };
    let temporal =
        AuthorityTemporalIndex::from_components(live, Some(source_version), code_signals);
    Arc::new(build_knowledge_authority(
        live,
        source,
        source_version,
        content_generation,
        bridge,
        &temporal,
        manifest.map_or(crate::knowledge::SECRET_POLICY_VERSION, |manifest| {
            manifest.secret_policy_version
        }),
        &AuthorityLimits::default(),
    ))
}

/// The previous generation's authority, shared or restamped, when a full
/// build over this publication would equal it; `None` means build.
///
/// A build reads the live index (the knowledge files' targets, content,
/// hashes, symbols and mtimes, and the `.symforge-knowledge.toml` policy, which
/// may name any file), the bridge, the source and source version, the code
/// signals, the secret policy version and the content generation. `bridge`
/// must already be the previous bridge or carried from it, and `code_only`
/// is whether [`code_only_changes`] held between the two indices. Then, with the
/// source, source version, code signals and secret policy unchanged, no policy
/// file, and every changed file code-only, every input but the generation is
/// the same. A carried bridge may hold recomputed code anchors
/// ([`carry_knowledge_bridge`]); a build reads a code anchor only for its id,
/// to match `relevant_code_changes`, which [`AuthorityTemporalIndex`] leaves
/// empty, so those anchors do not reach the authority.
fn carried_authority(
    previous: &PublishedGeneration,
    code_only: bool,
    bridge: &KnowledgeBridge,
    source_version: Option<&SourceVersion>,
    code_signals: &Arc<CodeSignalsSnapshot>,
    manifest: Option<&RepositoryManifest>,
    content_generation: u64,
) -> Option<Arc<KnowledgeAuthorityView>> {
    const POLICY_PATH: &str = ".symforge-knowledge.toml";
    let secret_policy = |manifest: Option<&RepositoryManifest>| {
        manifest.map_or(crate::knowledge::SECRET_POLICY_VERSION, |manifest| {
            manifest.secret_policy_version
        })
    };
    let reusable = bridge.referenced_symbols.is_some()
        && previous.bridge.referenced_symbols.is_some()
        && !matches!(previous.authority.coverage, DerivedCoverage::Loading)
        && previous.authority.content_generation == previous.content_generation
        && previous.authority.source.is_some()
        && previous.authority.source.as_ref() == previous.source.as_deref()
        && previous.source_version.is_some()
        && previous.source_version.as_deref() == source_version
        && Arc::ptr_eq(&previous.code_signals, code_signals)
        && secret_policy(previous.manifest.as_deref()) == secret_policy(manifest)
        // `code_only` admits no added path, so no policy file can appear.
        && code_only
        && !previous.live.files.contains_key(POLICY_PATH);
    if !reusable {
        return None;
    }
    if previous.authority.content_generation == content_generation {
        return Some(Arc::clone(&previous.authority));
    }
    Some(Arc::new(restamped_authority(
        &previous.authority,
        content_generation,
    )))
}

/// The in-memory index: file contents and parsed symbols for all discovered files.
#[derive(Clone)]
pub struct LiveIndex {
    /// Keyed by `relative_path` (forward-slash normalized).
    pub(crate) files: HashMap<String, Arc<IndexedFile>>,
    pub(crate) loaded_at: Instant,
    /// Wall-clock time when index was last loaded. Used by what_changed tool.
    pub(crate) loaded_at_system: SystemTime,
    /// Full in-memory build span: scout through admission+parse, trigram,
    /// store setup, and derived-index rebuild. Does NOT include publication
    /// (`new_with_scout_plan_and_code_signals` — manifest + bridge +
    /// authority), which runs after this value is stamped and logs its own
    /// span. Before 2026-08-03 this stopped at admission+parse and
    /// under-reported the build by 60-65% on this repo.
    pub(crate) load_duration: Duration,
    pub(crate) cb_state: CircuitBreakerState,
    /// True when constructed with empty() and reload() has not been called.
    pub(crate) is_empty: bool,
    /// Provenance for the current live contents.
    pub(crate) load_source: IndexLoadSource,
    /// Snapshot reconciliation status for snapshot-restored indices.
    pub(crate) snapshot_verify_state: SnapshotVerifyState,
    /// Repo-level reverse index: reference name -> all locations in the index.
    /// Updated incrementally on single-file mutations (update_file, remove_file);
    /// rebuilt from scratch on bulk operations (load, reload, snapshot restore).
    pub(crate) reverse_index: HashMap<String, Vec<ReferenceLocation>>,
    pub(crate) callable_values: super::callable_values::CallableValueIndex,
    /// Secondary path index: lowercase basename -> sorted matching relative paths.
    pub(crate) files_by_basename: HashMap<String, Vec<String>>,
    /// Secondary path index: lowercase directory component -> sorted matching relative paths.
    pub(crate) files_by_dir_component: HashMap<String, Vec<String>>,
    /// Trigram search index for file-level text search acceleration.
    pub(crate) trigram_index: super::trigram::TrigramIndex,
    /// Keep noise classification separate from hierarchical source admission.
    pub(crate) gitignore: Option<Arc<discovery::IndexIgnore>>,
    /// Canonical catalog/disposition state for the current live generation.
    ///
    /// This is the runtime `RepositoryManifest.entries` lane. Gate E wraps it in
    /// the fully versioned manifest/publication bundle; until then it already is
    /// the sole disposition authority. Legacy `SkippedFile` responses are
    /// projected from these entries and are never stored independently.
    pub(crate) manifest_entries: Vec<CatalogEntry>,
    /// Per-workspace co-change store, present when policy warms it or when
    /// lazy policy finds an existing store at startup.
    pub(crate) coupling_store: Option<Arc<super::coupling::CouplingStore>>,
    /// Reason this index started empty, if any. Set at construction time by
    /// the startup-plan branch; surfaced in `health` output as an actionable
    /// banner. `None` when the index has files or after a reload.
    pub(crate) local_empty_reason: Arc<parking_lot::RwLock<Option<String>>>,
    /// Normalized filesystem root this index was built from, recorded so a
    /// changed target root can invalidate a stale in-memory index without any
    /// caller having to remember to call `reset_to_empty`. `None` for an empty
    /// bootstrap index (no root has been loaded yet). Populated via
    /// [`normalize_root`] on full load and reload so comparisons are stable
    /// across `\\?\` prefixes, trailing separators, and separator/case
    /// differences. See `SymForgeServer::ensure_local_index`.
    pub(crate) indexed_root: Option<PathBuf>,
    pub(crate) restore_unproven_paths: Vec<String>,
}

/// Lightweight snapshot of a symbol for pre-update diffing in `analyze_file_impact`.
///
/// Stored in [`SharedIndexHandle::pre_update_snapshots`] so the impact tool can
/// compare against the state *before* the watcher or edit tools re-indexed.
#[derive(Clone, Debug)]
pub struct PreUpdateSnapshot {
    pub content: Vec<u8>,
    pub symbols: Vec<PreUpdateSymbol>,
}

pub(crate) enum PreUpdateCommit {
    Taken,
    WriterBusy,
    ProjectMoved,
    Missing,
    Superseded,
}

/// A published file and the matching pre-update snapshot, borrowed without
/// consuming the snapshot. The replacement fence travels with the clone so a
/// receiver can commit it only after its work succeeds.
pub(crate) enum PublishedContentPeek {
    WriterBusy,
    NotPublished,
    Superseded,
    ProjectMoved,
    Published {
        published: Arc<PublishedGeneration>,
        pre_update: Option<(PreUpdateSnapshot, PublicationFence)>,
    },
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImpactPublishPoint {
    BeforeSettle,
    AfterSettle,
}

#[cfg(test)]
type TestImpactPublishGate = (usize, ImpactPublishPoint, Box<dyn FnOnce() + Send>);

#[cfg(test)]
static TEST_IMPACT_PUBLISH_GATES: std::sync::Mutex<Vec<TestImpactPublishGate>> =
    std::sync::Mutex::new(Vec::new());

/// Removes any gate of this index that no publication reached.
#[cfg(test)]
pub(crate) struct TestImpactPublishGateGuard(usize);

#[cfg(test)]
impl Drop for TestImpactPublishGateGuard {
    fn drop(&mut self) {
        TEST_IMPACT_PUBLISH_GATES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(handle, ..)| *handle != self.0);
    }
}

/// Runs `gate` once, inside the next publication of `shared`, while it holds
/// the path registry.
#[cfg(test)]
pub(crate) fn set_test_impact_publish_gate(
    shared: &SharedIndex,
    point: ImpactPublishPoint,
    gate: Box<dyn FnOnce() + Send>,
) -> TestImpactPublishGateGuard {
    let handle = Arc::as_ptr(shared) as usize;
    TEST_IMPACT_PUBLISH_GATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((handle, point, gate));
    TestImpactPublishGateGuard(handle)
}

#[cfg(test)]
fn run_test_impact_publish_gate(handle: &SharedIndexHandle, point: ImpactPublishPoint) {
    let handle = std::ptr::from_ref(handle) as usize;
    let gate = {
        let mut gates = TEST_IMPACT_PUBLISH_GATES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gates
            .iter()
            .position(|(of, at, _)| *of == handle && *at == point)
            .map(|index| gates.remove(index).2)
    };
    if let Some(gate) = gate {
        gate();
    }
}

pub(crate) struct ImpactPathTicket {
    path: String,
    expires_at: Instant,
    observation: OnceLock<ImpactPathObservation>,
}

struct ImpactPathVersions {
    versions: HashMap<String, Weak<AtomicU64>>,
    pending: mpsc::Receiver<Option<Weak<ImpactPathTicket>>>,
}

/// Path version at hook entry, retained only while a request or its note exists.
#[derive(Clone, Debug)]
pub(crate) struct ImpactPathObservation {
    version: Arc<AtomicU64>,
    observed_version: u64,
    observed_hash: Option<String>,
}

impl PartialEq for ImpactPathObservation {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.version, &other.version)
            && self.observed_version == other.observed_version
            && self.observed_hash == other.observed_hash
    }
}

impl Eq for ImpactPathObservation {}

impl ImpactPathObservation {
    fn expected_version(&self, hash: &str) -> u64 {
        self.observed_version + u64::from(self.observed_hash.as_deref() != Some(hash))
    }

    pub(crate) fn is_superseded(&self, hash: &str) -> bool {
        self.version.load(Ordering::Acquire) > self.expected_version(hash)
    }
}

#[derive(Clone, Debug)]
struct StoredPreUpdateSnapshot {
    snapshot: PreUpdateSnapshot,
    /// Exact publication that installed the replacement content.
    replacement: PublicationFence,
}

fn pre_update_snapshot(existing: &IndexedFile) -> PreUpdateSnapshot {
    PreUpdateSnapshot {
        content: existing.content.clone(),
        symbols: existing
            .symbols
            .iter()
            .map(|symbol| PreUpdateSymbol {
                name: symbol.name.clone(),
                kind: symbol.kind.to_string(),
                line_range: symbol.line_range,
                byte_range: symbol.byte_range,
            })
            .collect(),
    }
}

/// Compare the published inputs to file impact, including symbols on a reparse
/// of the same content. Shared rows need no symbol comparison.
fn impact_file_changed(before: Option<&IndexedFile>, after: Option<&IndexedFile>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => {
            !std::ptr::eq(before, after)
                && (before.content_hash != after.content_hash || before.symbols != after.symbols)
        }
        (None, None) => false,
        _ => true,
    }
}

/// What a full reload does with the per-file `analyze_file_impact` baselines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreUpdateRetention {
    /// A retarget or reset: the baselines belong to the previous project.
    Clear,
    /// A refresh of the same bound tree: keep the watcher's per-file rule.
    RecordChangedFiles,
}

/// The slot updates [`SharedIndexHandle::update_file`] and the watcher's
/// removals would have made for every file a full reload replaced: the prior
/// image of changed file impact inputs, and a cleared slot for a removed or
/// newly admitted file. Untouched files are absent, so their slots survive.
fn changed_file_baselines(
    previous: &LiveIndex,
    next: &LiveIndex,
) -> Vec<(String, Option<PreUpdateSnapshot>)> {
    let mut baselines: Vec<_> = next
        .all_files()
        .filter_map(|(path, file)| match previous.get_file(path) {
            Some(prior) if !impact_file_changed(Some(prior), Some(file)) => None,
            Some(prior) => Some((path.clone(), Some(pre_update_snapshot(prior)))),
            None => Some((path.clone(), None)),
        })
        .collect();
    baselines.extend(
        previous
            .all_files()
            .filter(|(path, _)| next.get_file(path).is_none())
            .map(|(path, _)| (path.clone(), None)),
    );
    baselines
}

#[derive(Clone, Debug)]
pub struct PreUpdateSymbol {
    pub name: String,
    pub kind: String,
    pub line_range: (u32, u32),
    pub byte_range: (u32, u32),
}

pub(crate) const CATCHING_UP: &str = "Index catching up: ";

/// Central shared handle for the live in-memory index.
///
/// Uses `ArcSwap` for lock-free concurrent reads. Readers load an `Arc<LiveIndex>` snapshot
/// without blocking; writers serialize through `write_mutex`, clone-mutate-swap the live
/// index, then atomically publish derived state. A failed mutation is simply discarded —
/// readers never observe a partially-mutated index.
///
/// `published_state` and `git_temporal` also use `ArcSwap` for contention-free
/// reads (previously `RwLock<Arc<T>>`).
pub struct SharedIndexHandle {
    pub(crate) reload_progress: ReloadProgressSink,
    live: ArcSwap<LiveIndex>,
    published_source_set: ArcSwap<PublishedSourceSet>,
    /// Typed owner for every durable per-project side store associated with
    /// the currently published project generation.
    project_state_dir: ArcSwapOption<ProjectStateDir>,
    /// Resolved state/control subtrees that are outside the active source
    /// generation even when their names are not universally reserved.
    source_exclusions: ArcSwap<discovery::SourceExclusions>,
    /// Immutable metadata-first catalog that authorized the current execution
    /// generation. `None` only for an empty/snapshot compatibility bootstrap.
    scout_plan: ArcSwapOption<discovery::ScoutPlan>,
    /// Typed freshness is kept beside the live/scout generation until Gate E
    /// folds both into the final single publication bundle.
    freshness_status: ArcSwap<FreshnessStatus>,
    /// The number of root outages so far, and the project generation whose root
    /// was lost in the last one. Freshness reports `ReconciliationPending` until
    /// a complete sweep clears the generation.
    root_unreachable: Mutex<(u64, Option<u64>)>,
    /// Serializes writers — only one mutation in flight at a time.
    write_mutex: Mutex<()>,
    /// Serializes the MCP `analyze_file_impact` path. Watcher publications and
    /// hook impact answers do not take it: a hook answer stores the symbols of
    /// the published content it checked, after that publication.
    impact_mutex: tokio::sync::Mutex<()>,
    publications: tokio::sync::watch::Sender<u64>,
    published_state: ArcSwap<PublishedIndexState>,
    /// Publish-versioning counter for `PublishedIndexState`; bumped on every publish.
    next_generation: AtomicU64,
    /// Project-identity counter for fencing stale watcher mutations; bumped only on reload.
    project_generation: AtomicU64,
    /// Project generation that was last produced by an explicit index_folder reset.
    last_reset_project_generation: AtomicU64,
    /// Physical-root anchor (dev+ino) this handle was indexed under. Reload
    /// consults the live object; a mismatch means same-path physical
    /// replacement and freshness must not return to Current without explicit
    /// transition.
    admitted_root: AtomicU64,
    /// Physical anchor (dev+ino) captured at load. Compared only on reload.
    admitted_physical_anchor: parking_lot::Mutex<
        Option<crate::live_index::index_lifecycle::physical_root::PhysicalRootAnchor>,
    >,
    /// Set when reload observes same-path physical replacement. One-way for the
    /// life of this handle so a later clean reload cannot silently return to
    /// Current without an explicit new-incarnation transition.
    physical_replacement_latched: std::sync::atomic::AtomicBool,
    /// Telemetry counter for fenced mutations rejected due to stale project generation.
    rejected_stale_mutations: AtomicU64,
    /// Paths a watcher batch or sweep has seen change and not yet published,
    /// each with the project generation it was seen under.
    pending_changes: Mutex<HashMap<String, u64>>,
    /// SF-ADOPT-01: consecutive reconcile sweeps each `Unreadable` manifest
    /// path has survived, tagged with the project generation they were counted
    /// under. In memory only: after a restart a path re-settles.
    unreadable_sweeps: Mutex<(u64, HashMap<crate::domain::CatalogPath, u32>)>,
    /// Spec 036 FR-016: files whose disk content was last compared by hash,
    /// tagged with the project generation. In memory only, never in a
    /// snapshot, so a restored file has no entry and is hashed on first use.
    verified_by_content: Mutex<(u64, HashMap<String, VerifiedStamp>)>,
    /// The filesystem's own clock for the racy-content rule (review M11,
    /// round 3 item 2): a probe of the project's state directory and the
    /// newest plausible modification time seen, both reset with the project.
    filesystem_clock: Mutex<FilesystemClock>,
    /// Id of the watcher reconcile sweep in progress (0: none). A sweep may
    /// publish its plan once per retry attempt; the unreadable count advances
    /// only on the first publication of each sweep.
    active_reconcile_sweep: AtomicU64,
    /// Last sweep id the unreadable count advanced for.
    counted_reconcile_sweep: AtomicU64,
    next_reconcile_sweep: AtomicU64,
    /// Git temporal intelligence — independently swapped side-table with
    /// per-file churn, ownership, and co-change data. Populated asynchronously
    /// after index load/reload completes.
    git_temporal: ArcSwap<super::git_temporal::GitTemporalIndex>,
    /// One running git-temporal computation plus one replaceable latest
    /// request. This bounds background work during watcher bursts.
    pub(super) git_temporal_jobs: Mutex<super::git_temporal::GitTemporalJobQueue>,
    /// Pre-update file snapshots: saved automatically by `update_file` before
    /// the index entry is replaced. Consumed (take) by `analyze_file_impact` to
    /// compute accurate diffs even when the watcher re-indexes before the hook fires.
    pre_update_snapshots: Mutex<HashMap<String, StoredPreUpdateSnapshot>>,
    impact_path_versions: Mutex<ImpactPathVersions>,
    pending_impact_paths: mpsc::Sender<Option<Weak<ImpactPathTicket>>>,
    /// Single-flights P1 local-ref/worktree reconcile. A reconcile pass reads the
    /// latest git topology, so two overlapping passes are redundant AND unsafe: the
    /// older pass's deletion step, working from a stale `local_branch_refs`
    /// snapshot, could cross-delete a lane the newer pass just published. We
    /// `try_lock` (never block — reconcile must never stall P0): if a pass is
    /// already running, a second caller skips, because the running pass already
    /// reflects the newest refs.
    ref_reconcile_lock: Mutex<()>,
    /// Set when this handle lives in an `Arc`, so a cold publish can own a
    /// clone on the bridge thread. Stack-allocated test handles leave it empty
    /// and build that bridge inline.
    self_weak: OnceLock<Weak<SharedIndexHandle>>,
    /// Armed by the session-open and local cold-start paths. Consumed by the
    /// first content publish that leaves the empty bootstrap, which installs a
    /// Loading knowledge bridge instead of building it before code-tool Ready.
    defer_cold_knowledge: AtomicBool,
}

/// Write guard that republishes lightweight handle state when mutated data is released.
///
/// Holds an owned clone of the `LiveIndex`. On drop, if any mutation occurred (via
/// `DerefMut`), the modified index is swapped into the `ArcSwap` and published state
/// is refreshed. If no mutation occurred, the clone is simply discarded.
pub struct SharedIndexWriteGuard<'a> {
    handle: &'a SharedIndexHandle,
    _mutex: MutexGuard<'a, ()>,
    index: Option<LiveIndex>,
    dirty: bool,
}

/// Whether `path` was admitted or re-indexed on the live root after
/// `watermark` was captured at reload candidate-build start.
fn live_path_changed_since_reload_watermark(
    watermark: &LiveIndex,
    file: &IndexedFile,
    path: &str,
) -> bool {
    watermark
        .files
        .get(path)
        .is_none_or(|before| before.content_hash != file.content_hash)
}

/// Prefer carrying post-watermark live admissions that are absent from the
/// disk-built candidate; refuse the reload when a post-watermark live mutation
/// would be overwritten by a stale candidate copy of the same path.
fn merge_post_watermark_live_admissions(
    watermark: &LiveIndex,
    current: &LiveIndex,
    candidate: &mut LiveIndex,
) -> anyhow::Result<()> {
    for (path, file) in &current.files {
        if !live_path_changed_since_reload_watermark(watermark, file, path) {
            continue;
        }
        if candidate.files.contains_key(path) {
            if candidate
                .files
                .get(path)
                .is_some_and(|existing| existing.content_hash != file.content_hash)
            {
                anyhow::bail!(
                    "reload refused: live mutation for '{path}' during candidate build \
                     conflicts with the disk-built candidate"
                );
            }
            continue;
        }
        let path_owned = path.clone();
        let file_clone = (**file).clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            candidate.update_file(path_owned, file_clone);
        }));
        if result.is_err() {
            anyhow::bail!(
                "reload refused: failed to carry live mutation for '{path}' into candidate"
            );
        }
    }
    Ok(())
}

/// The embedded worker's whole-tree refresh keeps a file it could not read at
/// its last indexed record, as the watcher's terminal-disposition publication
/// does (`retains_last_valid_content`): the manifest entry still says the file
/// is unreadable, and an answer that cites the record is compared with the
/// disk, which names the file (spec 036 FR-018). Dropping the record would
/// silently take the file's rows out of every answer.
fn retain_unreadable_records(current: &LiveIndex, candidate: &mut LiveIndex) -> anyhow::Result<()> {
    let unreadable: Vec<String> = candidate
        .manifest_entries
        .iter()
        .filter(|entry| {
            matches!(
                entry.disposition,
                FileDisposition::Unreadable { .. } | FileDisposition::UnstableDuringRead
            )
        })
        .filter_map(|entry| entry.path.normalized_utf8.clone())
        .filter(|path| !candidate.files.contains_key(path))
        .collect();
    for path in unreadable {
        let Some(file) = current.files.get(&path) else {
            continue;
        };
        let file = (**file).clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            candidate.update_file_with_manifest(path.clone(), file, false);
        }));
        if result.is_err() {
            anyhow::bail!("reload refused: failed to keep the last record of unreadable '{path}'");
        }
    }
    Ok(())
}

/// Whether every indexed source path from `watermark` is absent on disk under
/// `root`. Witnesses delete+recreate (path-vanish→new) without consulting mtime.
fn indexed_tree_absent_from_disk(watermark: &LiveIndex, root: &Path) -> bool {
    !watermark.files.is_empty()
        && watermark
            .files
            .keys()
            .all(|relative| !root.join(relative).exists())
}

impl SharedIndexHandle {
    pub fn new(index: LiveIndex) -> Self {
        Self::new_with_scout_plan(index, None)
    }

    fn new_with_scout_plan(
        index: LiveIndex,
        scout_plan: Option<Arc<discovery::ScoutPlan>>,
    ) -> Self {
        Self::new_with_scout_plan_and_code_signals(index, scout_plan, None, false)
    }

    fn new_with_scout_plan_and_code_signals(
        index: LiveIndex,
        scout_plan: Option<Arc<discovery::ScoutPlan>>,
        code_signals: Option<CodeSignalsSnapshot>,
        defer_knowledge_bridge: bool,
    ) -> Self {
        // Publication is a real startup phase, not an Arc wrap: manifest
        // capture, the knowledge bridge, and published authority all walk the
        // whole index. Measured at 12.4s of a 40s debug serve start on this
        // repo — logged here because it runs AFTER "LiveIndex loaded" and
        // would otherwise be the silent span between that line and serving.
        let publication_started = Instant::now();
        let manifest = capture_published_manifest(&index, scout_plan.as_deref());
        info!(
            "publication/manifest in {:?}",
            publication_started.elapsed()
        );
        let source = manifest
            .as_ref()
            .map(|manifest| Arc::new(manifest.source.clone()));
        let source_version = manifest
            .as_ref()
            .map(|manifest| Arc::new(manifest.source_version.clone()));
        let code_signals = Arc::new(code_signals.unwrap_or_else(|| {
            let temporal = Arc::new(super::git_temporal::GitTemporalIndex::pending());
            let coverage = capture_history_coverage(&index, &temporal.state);
            CodeSignalsSnapshot {
                state: temporal.state.clone(),
                temporal,
                computed_for_content_generation: 0,
                computed_for_source_version: source_version.as_deref().cloned().unwrap_or(
                    SourceVersion {
                        branch: None,
                        commit: None,
                        working_tree: WorkingTreeState::Unknown,
                    },
                ),
                coverage,
            }
        }));
        let temporal = Arc::clone(&code_signals.temporal);
        let admitted_root = index
            .indexed_root
            .as_deref()
            .map(crate::live_index::index_lifecycle::activation::project_source_authority)
            .map(|authority| authority.admission_root().as_u64())
            .unwrap_or(0);
        let admitted_physical_anchor = index.indexed_root.as_deref().and_then(
            crate::live_index::index_lifecycle::physical_root::PhysicalRootAnchor::observe,
        );
        let freshness_status = if scout_plan
            .as_deref()
            .is_some_and(|plan| plan.coverage == crate::domain::CoverageStatus::Degraded)
        {
            FreshnessStatus::Degraded {
                last_valid_content_generation: 0,
                reason_codes: vec![FreshnessReason::ReconciliationPending],
            }
        } else if index.is_empty
            || !matches!(index.snapshot_verify_state, SnapshotVerifyState::NotNeeded)
        {
            FreshnessStatus::Verifying
        } else {
            FreshnessStatus::Current
        };
        // Publication is the single largest startup phase on BOTH paths --
        // measured 3.09s/1.88s cold and 2.05s/1.80s warm, against trigram
        // 452ms and serve runtime construction 43ms on the same warm start.
        // It was reported only as one aggregate number, so split it: the
        // knowledge bridge rebuilds thousands of cards and forward links from
        // scratch every start and is the prime suspect, but three of the four
        // causes this backlog proposed for other phases turned out wrong, so
        // name each component rather than assume.
        let phase = Instant::now();
        let published_state = Arc::new(PublishedIndexState::capture(0, &index));
        info!("publication/state capture in {:?}", phase.elapsed());

        let phase = Instant::now();
        let published_repo_outline = Arc::new(index.capture_repo_outline_view());
        info!("publication/repo outline in {:?}", phase.elapsed());

        let phase = Instant::now();
        // Restart-restore defers the bridge: it is the multi-second stage
        // before verify can start, and verify is what gates code-tool Ready.
        // The placeholder coverage is Loading, never Complete-with-zero-cards.
        let defer_bridge = defer_knowledge_bridge && source.is_some();
        let bridge = if defer_bridge {
            Arc::new(KnowledgeBridge::loading())
        } else {
            source
                .as_deref()
                .map(|source| {
                    Arc::new(build_knowledge_bridge(
                        &index,
                        source,
                        0,
                        &BridgeLimits::default(),
                    ))
                })
                .unwrap_or_else(|| Arc::new(KnowledgeBridge::default()))
        };
        if defer_bridge {
            info!("publication/knowledge bridge deferred (loading)");
        } else {
            info!(
                "publication/knowledge bridge ({} cards) in {:?}",
                bridge.cards.len(),
                phase.elapsed()
            );
        }

        let phase = Instant::now();
        let authority = if defer_bridge {
            Arc::new(KnowledgeAuthorityView::loading(0))
        } else {
            build_published_authority(
                &index,
                source.as_deref(),
                source_version.as_deref(),
                0,
                &bridge,
                &code_signals,
                manifest.as_deref(),
            )
        };
        if defer_bridge {
            info!("publication/authority deferred with the knowledge bridge");
        } else {
            info!("publication/authority in {:?}", phase.elapsed());
        }
        let live = Arc::new(index);
        let published_generation = Arc::new(PublishedGeneration {
            publication_generation: 0,
            content_generation: 0,
            project_generation: 0,
            source: source.clone(),
            source_version,
            freshness: Arc::new(freshness_status.clone()),
            scout_plan: scout_plan.clone(),
            manifest,
            code_signals,
            bridge,
            authority,
            live: Arc::clone(&live),
            health: Arc::clone(&published_state),
            outline: Arc::clone(&published_repo_outline),
            memory_counts: std::sync::OnceLock::new(),
            code_mode_withheld: std::sync::OnceLock::new(),
        });
        let current_source_id = source
            .as_ref()
            .map(|source| source.source_id.clone())
            .unwrap_or_else(unbound_source_id);
        let mut sources = BTreeMap::new();
        sources.insert(current_source_id.clone(), published_generation);
        let published_source_set = Arc::new(PublishedSourceSet {
            registry_generation: 0,
            current_source_id,
            sources,
        });
        if defer_bridge {
            info!(
                "index publication (manifest; knowledge bridge deferred) in {:?}",
                publication_started.elapsed()
            );
        } else {
            info!(
                "index publication (manifest + bridge + authority) in {:?}",
                publication_started.elapsed()
            );
        }
        let (pending_impact_paths, pending) = mpsc::channel();
        Self {
            reload_progress: ReloadProgressSink::default(),
            live: ArcSwap::new(live),
            published_source_set: ArcSwap::new(published_source_set),
            project_state_dir: ArcSwapOption::empty(),
            source_exclusions: ArcSwap::new(Arc::new(discovery::SourceExclusions::default())),
            scout_plan: ArcSwapOption::new(scout_plan),
            freshness_status: ArcSwap::new(Arc::new(freshness_status)),
            root_unreachable: Mutex::new((0, None)),
            write_mutex: Mutex::new(()),
            impact_mutex: tokio::sync::Mutex::new(()),
            publications: tokio::sync::watch::Sender::new(0),
            published_state: ArcSwap::new(published_state),
            next_generation: AtomicU64::new(1),
            project_generation: AtomicU64::new(0),
            last_reset_project_generation: AtomicU64::new(0),
            admitted_root: AtomicU64::new(admitted_root),
            admitted_physical_anchor: Mutex::new(admitted_physical_anchor),
            physical_replacement_latched: AtomicBool::new(false),
            rejected_stale_mutations: AtomicU64::new(0),
            pending_changes: Mutex::new(HashMap::new()),
            unreadable_sweeps: Mutex::new((0, HashMap::new())),
            verified_by_content: Mutex::new((0, HashMap::new())),
            filesystem_clock: Mutex::new(FilesystemClock::default()),
            active_reconcile_sweep: AtomicU64::new(0),
            counted_reconcile_sweep: AtomicU64::new(0),
            next_reconcile_sweep: AtomicU64::new(1),
            git_temporal: ArcSwap::new(temporal),
            git_temporal_jobs: Mutex::new(super::git_temporal::GitTemporalJobQueue::default()),
            pre_update_snapshots: Mutex::new(HashMap::new()),
            impact_path_versions: Mutex::new(ImpactPathVersions {
                versions: HashMap::new(),
                pending,
            }),
            pending_impact_paths,
            ref_reconcile_lock: Mutex::new(()),
            self_weak: OnceLock::new(),
            defer_cold_knowledge: AtomicBool::new(false),
        }
    }

    /// Acquire the single-flight guard for a P1 ref/worktree reconcile pass.
    ///
    /// Returns `None` when a pass is already in flight — the caller must SKIP
    /// rather than block, because the running pass already reflects the newest
    /// git refs (finding F). The guard is held for the whole reconcile.
    pub(crate) fn try_lock_ref_reconcile(&self) -> Option<MutexGuard<'_, ()>> {
        self.ref_reconcile_lock.try_lock()
    }

    /// Build a full published bundle for one local Git ref source (Gate L L-G07).
    ///
    /// Models the current-lane bundle in `new_with_scout_plan_and_code_signals`,
    /// but for a `SourceLocation::GitRef` source assembled from Git blobs rather
    /// than a filesystem walk. Temporal signals are `Pending` (a ref source has no
    /// resident working tree to walk); the manifest, bridge, and authority are the
    /// same builders the current lane uses, so a ref document links only to ref
    /// code of its own source identity.
    ///
    /// Per-source generations (L-R06/L-R13): `publication_generation` is drawn from
    /// the same monotonic `next_generation` dispenser the P0 path uses, so an
    /// all-source envelope can observe a ref lane republish. `content_generation`
    /// advances only when THIS lane's tip commit actually moves (it is carried
    /// forward unchanged for an identical-tip republish). Building this bundle never
    /// mutates the P0 current lane's own `PublishedGeneration`, which
    /// `publish_ref_source` leaves byte-identical, so P0 generations stay put.
    pub(crate) fn build_ref_source_generation(
        &self,
        index: LiveIndex,
        repository_id: crate::domain::index::RepositoryId,
        ref_name: &str,
        tip_commit: &str,
        scout_coverage: crate::domain::CoverageStatus,
    ) -> Arc<PublishedGeneration> {
        let source_id = crate::domain::index::SourceId::new(format!(
            "symforge:git-ref:{}:{ref_name}",
            repository_id.as_str()
        ));

        // Monotonic publication ticket from the shared dispenser — the same atomic
        // the P0 swap path pulls from — so this lane's publication_generation is
        // meaningful and strictly advances on every republish (L-R06).
        let publication_generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        // content_generation advances only when this lane's tip moved. We read the
        // currently-published lane for this exact source id and compare its recorded
        // commit; an identical-tip republish carries the same content generation.
        // ponytail: best-effort read outside publish_ref_source's writer lock; a
        // reconcile pass is single-flighted (see `try_lock_ref_reconcile`) and a
        // ref lane is not republished concurrently with itself, so the TOCTOU window
        // cannot double-count. Fold this read under the writer lock if that changes.
        let content_generation = {
            let published = self.published_source_set.load_full();
            match published.sources.get(&source_id) {
                Some(previous) => {
                    let previous_tip = previous
                        .source_version
                        .as_ref()
                        .and_then(|version| version.commit.as_deref());
                    if previous_tip == Some(tip_commit) {
                        previous.content_generation
                    } else {
                        previous.content_generation.saturating_add(1)
                    }
                }
                None => 1,
            }
        };

        let source = Arc::new(SourceIdentity {
            repository_id,
            source_id,
            location: crate::domain::index::SourceLocation::GitRef {
                name: ref_name.to_string(),
            },
        });
        let source_version = Arc::new(SourceVersion {
            branch: Some(ref_name.to_string()),
            commit: Some(tip_commit.to_string()),
            working_tree: WorkingTreeState::NotApplicable,
        });

        let temporal = Arc::new(super::git_temporal::GitTemporalIndex::pending());
        let coverage = capture_history_coverage(&index, &temporal.state);
        let code_signals = Arc::new(CodeSignalsSnapshot {
            state: temporal.state.clone(),
            temporal,
            computed_for_content_generation: content_generation,
            computed_for_source_version: (*source_version).clone(),
            coverage,
        });

        // ponytail: ref-lane manifest carries indexed-file usage only; withheld/
        // catalog-only entries are not enumerated (empty `entries`). No Gate L
        // contract requires P1 manifest catalog-entry parity — L-R06 (tasks.md)
        // scopes the all-source envelope to per-source generation/digest/coverage/
        // review-hash, which the generations above satisfy. Populate from the
        // `LocalRefCatalog` (incl. its withheld routing decisions) if a future
        // contract requires ref-lane catalog parity.
        let usage = ManifestResourceUsage {
            catalog_entries: index.files.len() as u64,
            catalog_metadata_bytes: 0,
            admitted_content_bytes: index.files.values().map(|file| file.byte_len).sum(),
        };
        let manifest = RepositoryManifest::new(
            1,
            1,
            crate::knowledge::SECRET_POLICY_VERSION,
            (*source).clone(),
            (*source_version).clone(),
            scout_coverage,
            Vec::new(),
            Vec::new(),
            usage,
        )
        .ok()
        .map(Arc::new);

        let freshness = if index.is_empty {
            FreshnessStatus::Verifying
        } else {
            FreshnessStatus::Current
        };
        let published_state =
            Arc::new(PublishedIndexState::capture(publication_generation, &index));
        let outline = Arc::new(index.capture_repo_outline_view());
        let bridge = Arc::new(build_knowledge_bridge(
            &index,
            &source,
            content_generation,
            &BridgeLimits::default(),
        ));
        let authority = build_published_authority(
            &index,
            Some(&source),
            Some(&source_version),
            content_generation,
            &bridge,
            &code_signals,
            manifest.as_deref(),
        );
        let live = Arc::new(index);
        Arc::new(PublishedGeneration {
            publication_generation,
            content_generation,
            project_generation: 0,
            source: Some(source),
            source_version: Some(source_version),
            freshness: Arc::new(freshness),
            scout_plan: None,
            manifest,
            code_signals,
            bridge,
            authority,
            live,
            health: published_state,
            outline,
            memory_counts: std::sync::OnceLock::new(),
            code_mode_withheld: std::sync::OnceLock::new(),
        })
    }

    /// Reconcile one local-ref (P1) source bundle into the published source set.
    ///
    /// Copies the current source map under the single publication writer lock,
    /// inserts or replaces ONLY this ref lane, bumps `registry_generation`, and
    /// swaps once. The current worktree (P0) bundle is left byte-identical, so a
    /// P1 add/update/remove never advances the current source's publication,
    /// content, or project generation (L-R12/L-R13).
    pub(crate) fn publish_ref_source(&self, generation: Arc<PublishedGeneration>) {
        let source_id = generation
            .source
            .as_ref()
            .expect("ref-source generation carries a source identity")
            .source_id
            .clone();
        let _guard = self.write_mutex.lock();
        let current = self.published_source_set.load_full();
        let mut sources = current.sources.clone();
        sources.insert(source_id, generation);
        self.published_source_set
            .store(Arc::new(PublishedSourceSet {
                registry_generation: current.registry_generation.saturating_add(1),
                current_source_id: current.current_source_id.clone(),
                sources,
            }));
    }

    /// Remove one local-ref (P1) source lane from the published source set.
    ///
    /// Same discipline as `publish_ref_source`: copy under the writer lock, remove
    /// only the named lane, bump `registry_generation`, swap once. The current
    /// source lane cannot be removed. Returns whether a lane was removed.
    ///
    /// Production caller: `reconcile_local_ref_topology` (L-G05/L-R03), which
    /// invalidates the lane of a deleted or newly-checked-out branch.
    pub(crate) fn remove_ref_source(&self, source_id: &crate::domain::index::SourceId) -> bool {
        let _guard = self.write_mutex.lock();
        let current = self.published_source_set.load_full();
        if source_id == &current.current_source_id || !current.sources.contains_key(source_id) {
            return false;
        }
        let mut sources = current.sources.clone();
        sources.remove(source_id);
        self.published_source_set
            .store(Arc::new(PublishedSourceSet {
                registry_generation: current.registry_generation.saturating_add(1),
                current_source_id: current.current_source_id.clone(),
                sources,
            }));
        true
    }

    pub fn shared(index: LiveIndex) -> Arc<Self> {
        Self::share_handle(Self::new(index))
    }

    fn share_handle(handle: Self) -> Arc<Self> {
        let shared = Arc::new(handle);
        let _ = shared.self_weak.set(Arc::downgrade(&shared));
        shared
    }

    /// The next content publish that leaves the empty bootstrap installs a
    /// Loading knowledge bridge and fills it off the code-tool Ready path.
    ///
    /// Session-open and the local cold start arm this. Other reloads, including
    /// `index_folder` on an already-loaded project, keep the synchronous bridge.
    pub(crate) fn arm_deferred_cold_knowledge(&self) {
        self.defer_cold_knowledge.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn shared_deferring_knowledge_bridge(index: LiveIndex) -> Arc<Self> {
        let handle = Self::new_with_scout_plan_and_code_signals(index, None, None, true);
        let shared = Arc::new(handle);
        spawn_deferred_knowledge_publication(&shared);
        shared
    }

    #[cfg(test)]
    pub(crate) fn shared_with_code_signals(
        index: LiveIndex,
        code_signals: CodeSignalsSnapshot,
    ) -> Arc<Self> {
        Arc::new(Self::new_with_scout_plan_and_code_signals(
            index,
            None,
            Some(code_signals),
            false,
        ))
    }

    /// Snapshot restore: publish code-index state now and fill the knowledge
    /// bridge off the Ready path. Health and knowledge tools stay on Loading
    /// coverage until that fill publishes.
    pub(crate) fn shared_restored_with_source_exclusions_and_code_signals(
        index: LiveIndex,
        source_exclusions: discovery::SourceExclusions,
        code_signals: CodeSignalsSnapshot,
    ) -> Arc<Self> {
        Self::shared_with_source_exclusions_and_code_signals_inner(
            index,
            source_exclusions,
            code_signals,
            true,
        )
    }

    fn shared_with_source_exclusions_and_code_signals_inner(
        index: LiveIndex,
        source_exclusions: discovery::SourceExclusions,
        code_signals: CodeSignalsSnapshot,
        defer_knowledge_bridge: bool,
    ) -> Arc<Self> {
        let handle = Self::new_with_scout_plan_and_code_signals(
            index,
            None,
            Some(code_signals),
            defer_knowledge_bridge,
        );
        handle.source_exclusions.store(Arc::new(source_exclusions));
        let shared = Arc::new(handle);
        if defer_knowledge_bridge {
            spawn_deferred_knowledge_publication(&shared);
        }
        shared
    }

    fn shared_with_scout_plan(
        index: LiveIndex,
        scout_plan: discovery::ScoutPlan,
        source_exclusions: discovery::SourceExclusions,
    ) -> Arc<Self> {
        let handle = Self::new_with_scout_plan(index, Some(Arc::new(scout_plan)));
        handle.source_exclusions.store(Arc::new(source_exclusions));
        Arc::new(handle)
    }

    pub fn shared_for_state_placement(
        index: LiveIndex,
        root: &Path,
        state_placement: &StatePlacement,
    ) -> Arc<Self> {
        let handle = Self::new(index);
        handle
            .source_exclusions
            .store(Arc::new(discovery::SourceExclusions::for_state_placement(
                root,
                state_placement,
            )));
        handle
            .project_state_dir
            .store(state_placement.directory().cloned().map(Arc::new));
        Arc::new(handle)
    }

    /// Snapshot restore for the stdio/serve placement. The knowledge bridge
    /// fills after the handle is returned.
    pub(crate) fn shared_restored_for_state_placement_with_code_signals(
        index: LiveIndex,
        root: &Path,
        state_placement: &StatePlacement,
        code_signals: CodeSignalsSnapshot,
    ) -> Arc<Self> {
        Self::shared_for_state_placement_with_code_signals_inner(
            index,
            root,
            state_placement,
            code_signals,
            true,
        )
    }

    fn shared_for_state_placement_with_code_signals_inner(
        index: LiveIndex,
        root: &Path,
        state_placement: &StatePlacement,
        code_signals: CodeSignalsSnapshot,
        defer_knowledge_bridge: bool,
    ) -> Arc<Self> {
        let handle = Self::new_with_scout_plan_and_code_signals(
            index,
            None,
            Some(code_signals),
            defer_knowledge_bridge,
        );
        handle
            .source_exclusions
            .store(Arc::new(discovery::SourceExclusions::for_state_placement(
                root,
                state_placement,
            )));
        handle
            .project_state_dir
            .store(state_placement.directory().cloned().map(Arc::new));
        let shared = Arc::new(handle);
        if defer_knowledge_bridge {
            spawn_deferred_knowledge_publication(&shared);
        }
        shared
    }

    #[must_use]
    pub fn project_state_dir(&self) -> Option<Arc<ProjectStateDir>> {
        self.project_state_dir.load_full()
    }

    /// Freeze a bound project's root and state placement across one external
    /// staged write. The caller must already hold its sorted per-path locks;
    /// reload publishes a new binding under this same writer mutex. The closure
    /// must finish its source permit before it returns and must not call an
    /// index mutation, which would reacquire this mutex.
    #[cfg(feature = "server")]
    pub(crate) fn with_bound_write_binding<R>(
        &self,
        operation: impl FnOnce(&Path, Option<&ProjectStateDir>, u64) -> R,
    ) -> Option<R> {
        let _guard = self.write_mutex.lock();
        let live = self.live.load_full();
        let root = live.indexed_root.as_deref()?;
        let state_dir = self.project_state_dir.load_full();
        let generation = self.project_generation.load(Ordering::Acquire);
        Some(operation(root, state_dir.as_deref(), generation))
    }

    /// Read the bound root/state placement/generation without taking the
    /// writer mutex. Publication clones the live index under that mutex, so a
    /// read-only caller that only needs the authority must not queue behind it.
    pub(crate) fn with_bound_read_binding<R>(
        &self,
        operation: impl FnOnce(&Path, Option<&ProjectStateDir>, u64) -> R,
    ) -> Option<R> {
        let live = self.live.load_full();
        let root = live.indexed_root.as_deref()?;
        let state_dir = self.project_state_dir.load_full();
        let generation = self.project_generation.load(Ordering::Acquire);
        Some(operation(root, state_dir.as_deref(), generation))
    }

    #[must_use]
    pub fn scout_plan(&self) -> Option<Arc<discovery::ScoutPlan>> {
        self.scout_plan.load_full()
    }

    #[must_use]
    pub(crate) fn source_exclusions(&self) -> Arc<discovery::SourceExclusions> {
        self.source_exclusions.load_full()
    }

    /// Recompute freshness reasons owned by live observation, scout
    /// reconciliation, and snapshot verification. Unrelated reasons (watcher
    /// availability, capacity, derived publication) are retained verbatim. A
    /// pending snapshot verification remains `Verifying` after transient
    /// failures heal; recovery must never silently authorize an unverified
    /// snapshot.
    ///
    /// Must be called while holding `write_mutex` and before publishing `live`.
    fn recompute_freshness_locked(
        &self,
        live: &LiveIndex,
        scout_plan: Option<&discovery::ScoutPlan>,
    ) -> bool {
        let current = self.freshness_status.load_full();
        let (last_valid_content_generation, reason_codes) = match current.as_ref() {
            FreshnessStatus::Degraded {
                last_valid_content_generation,
                reason_codes,
            } => (*last_valid_content_generation, reason_codes.as_slice()),
            FreshnessStatus::Current | FreshnessStatus::Verifying => (
                self.published_generation().content_generation,
                &[] as &[FreshnessReason],
            ),
        };

        let observation_failed = live.manifest_entries.iter().any(|entry| {
            matches!(
                entry.disposition,
                FileDisposition::Unreadable { .. } | FileDisposition::UnstableDuringRead
            )
        });
        let reconciliation_pending = self.root_outage().is_some()
            || scout_plan
                .is_some_and(|plan| plan.coverage == crate::domain::CoverageStatus::Degraded);
        let snapshot_verification_failed =
            matches!(
                &live.snapshot_verify_state,
                SnapshotVerifyState::Completed(report) if report.has_mismatches()
            ) || matches!(live.snapshot_verify_state, SnapshotVerifyState::Failed(_));
        let mut next_reasons = Vec::new();
        for reason in reason_codes.iter().copied().filter(|reason| {
            !matches!(
                reason,
                FreshnessReason::ObservationFailed
                    | FreshnessReason::ReconciliationPending
                    | FreshnessReason::SnapshotVerificationFailed
            )
        }) {
            if !next_reasons.contains(&reason) {
                next_reasons.push(reason);
            }
        }
        if observation_failed && !next_reasons.contains(&FreshnessReason::ObservationFailed) {
            next_reasons.push(FreshnessReason::ObservationFailed);
        }
        if reconciliation_pending && !next_reasons.contains(&FreshnessReason::ReconciliationPending)
        {
            next_reasons.push(FreshnessReason::ReconciliationPending);
        }
        if snapshot_verification_failed
            && !next_reasons.contains(&FreshnessReason::SnapshotVerificationFailed)
        {
            next_reasons.push(FreshnessReason::SnapshotVerificationFailed);
        }

        let next = if next_reasons.is_empty() {
            if matches!(
                live.snapshot_verify_state,
                SnapshotVerifyState::Pending | SnapshotVerifyState::Running(_)
            ) {
                FreshnessStatus::Verifying
            } else {
                FreshnessStatus::Current
            }
        } else {
            FreshnessStatus::Degraded {
                last_valid_content_generation,
                reason_codes: next_reasons,
            }
        };
        if &next != current.as_ref() {
            self.freshness_status.store(Arc::new(next));
            true
        } else {
            false
        }
    }

    fn scout_plan_with_entry_locked(
        &self,
        entry: crate::domain::ScoutedEntry,
        live: &LiveIndex,
    ) -> anyhow::Result<Option<Arc<discovery::ScoutPlan>>> {
        self.forget_readable_unreadable_counts_locked(live);
        let Some(current) = self.scout_plan.load_full() else {
            return Ok(None);
        };
        let mut plan = (*current).clone();
        let entry_changed = match plan
            .entries
            .iter()
            .position(|existing| existing.path == entry.path)
        {
            Some(position) if same_scouted_file(&plan.entries[position], &entry) => false,
            Some(position) => {
                plan.entries[position] = entry;
                true
            }
            None => {
                plan.entries.push(entry);
                true
            }
        };
        discovery::refresh_scout_plan(&mut plan)?;
        if manifest_requires_degraded_coverage(live, &self.settled_unreadable_paths()) {
            plan.coverage = crate::domain::CoverageStatus::Degraded;
        }
        if !entry_changed && plan.coverage == current.coverage {
            return Ok(None);
        }
        Ok(Some(Arc::new(plan)))
    }

    fn scout_plan_holds_entry_locked(
        &self,
        entry: &crate::domain::ScoutedEntry,
        live: &LiveIndex,
    ) -> bool {
        self.forget_readable_unreadable_counts_locked(live);
        let Some(current) = self.scout_plan.load_full() else {
            return true;
        };
        let held = current
            .entries
            .iter()
            .find(|existing| existing.path == entry.path)
            .is_some_and(|existing| same_scouted_file(existing, entry));
        if !held {
            return false;
        }
        let degraded_required = discovery::observation_degrades_coverage(&current)
            || manifest_requires_degraded_coverage(live, &self.settled_unreadable_paths());
        degraded_required == (current.coverage == crate::domain::CoverageStatus::Degraded)
    }

    fn scout_plan_without_path_locked(
        &self,
        path: &str,
    ) -> anyhow::Result<Option<Arc<discovery::ScoutPlan>>> {
        let Some(current) = self.scout_plan.load_full() else {
            return Ok(None);
        };
        let mut plan = (*current).clone();
        let entry_count = plan.entries.len();
        plan.entries
            .retain(|entry| entry.path.normalized_utf8.as_deref() != Some(path));
        if plan.entries.len() == entry_count {
            return Ok(None);
        }
        discovery::refresh_scout_plan(&mut plan)?;
        Ok(Some(Arc::new(plan)))
    }

    pub(crate) fn publish_reconciled_scout_plan_at_generation(
        &self,
        baseline: Option<&discovery::ScoutPlan>,
        mut scout_plan: discovery::ScoutPlan,
        expected_gen: u64,
    ) -> bool {
        let _wg = self.write_mutex.lock();
        let current_gen = self.project_generation.load(Ordering::Acquire);
        if current_gen != expected_gen {
            self.rejected_stale_mutations
                .fetch_add(1, Ordering::Relaxed);
            tracing::trace!(
                expected_gen,
                current_gen,
                "rejecting stale scout-plan publication"
            );
            return false;
        }

        if let Some(current) = self.scout_plan.load_full() {
            let baseline_entries: HashMap<crate::domain::CatalogPath, crate::domain::ScoutedEntry> =
                baseline
                    .map(|plan| {
                        plan.entries
                            .iter()
                            .cloned()
                            .map(|entry| (entry.path.clone(), entry))
                            .collect()
                    })
                    .unwrap_or_default();
            let current_entries: HashMap<crate::domain::CatalogPath, crate::domain::ScoutedEntry> =
                current
                    .entries
                    .iter()
                    .cloned()
                    .map(|entry| (entry.path.clone(), entry))
                    .collect();
            let mut fresh_entries: HashMap<
                crate::domain::CatalogPath,
                crate::domain::ScoutedEntry,
            > = scout_plan
                .entries
                .drain(..)
                .map(|entry| (entry.path.clone(), entry))
                .collect();
            let changed_paths: HashSet<crate::domain::CatalogPath> = baseline_entries
                .keys()
                .chain(current_entries.keys())
                .cloned()
                .collect();

            for path in changed_paths {
                if current_entries.get(&path) == baseline_entries.get(&path) {
                    continue;
                }
                match current_entries.get(&path) {
                    Some(entry) => {
                        fresh_entries.insert(path, entry.clone());
                    }
                    None => {
                        fresh_entries.remove(&path);
                    }
                }
            }
            scout_plan.entries = fresh_entries.into_values().collect();
        }
        if let Err(error) = discovery::refresh_scout_plan(&mut scout_plan) {
            tracing::error!(%error, "failed to refresh reconciled scout-plan accounting");
            return false;
        }
        // The only place a sweep is counted: one full reconcile rescout.
        self.record_unreadable_sweep_locked(&self.live.load_full(), current_gen);
        if manifest_requires_degraded_coverage(
            &self.live.load_full(),
            &self.settled_unreadable_paths(),
        ) {
            scout_plan.coverage = crate::domain::CoverageStatus::Degraded;
        }
        let live = self.live.load_full();
        let scout_plan = Arc::new(scout_plan);
        let current_scout_plan = self.scout_plan.load_full();
        let scout_plan_changed = match current_scout_plan.as_deref() {
            Some(current) => {
                current.coverage != scout_plan.coverage
                    || current.entries != scout_plan.entries
                    || current.issues != scout_plan.issues
                    || current.usage != scout_plan.usage
            }
            None => true,
        };
        self.scout_plan.store(Some(Arc::clone(&scout_plan)));
        // A latched observer gap is deliberately NOT retired here. This lane
        // runs on every full reconcile sweep -- `watcher::run_watcher_with_stop`
        // publishes a reconciled plan per periodic, overflow and post-verify
        // sweep (never per file event), and its coverage is `Complete` in the
        // steady state -- so retiring on it clears the latch at the first
        // sweep after any handoff, whether or not the missed window was
        // ever recovered. That is not a latch, and
        // `observer_replacement_gap_is_latched_as_non_current` fails on it.
        //
        // Nor would a full rebuild serve: a file created and deleted inside the
        // gap leaves no trace in present state, so no amount of re-walking can
        // prove it was not missed. Retirement belongs to the observer handoff
        // that can prove a successor's coverage began before the predecessor's
        // ended; until that exists the honest answer stays Degraded.
        let freshness_changed = self.recompute_freshness_locked(&live, Some(&scout_plan));
        if scout_plan_changed || freshness_changed {
            // The scout plan and freshness are part of the published trust
            // bundle. Republish only when that bundle changed; an unchanged
            // periodic reconcile must not mint a generation forever.
            self.swap_and_publish_retaining_content((*live).clone());
        }
        true
    }

    /// Count one reconcile sweep for every manifest path still `Unreadable`;
    /// a path that became readable (or left the manifest) restarts at zero,
    /// as does everything when the project generation moved.
    fn record_unreadable_sweep_locked(&self, live: &LiveIndex, project_generation: u64) {
        // Retry attempts inside one watcher sweep are the same sweep.
        let sweep = self.active_reconcile_sweep.load(Ordering::Acquire);
        if sweep != 0 && self.counted_reconcile_sweep.swap(sweep, Ordering::AcqRel) == sweep {
            return;
        }
        let mut guard = self.unreadable_sweeps.lock();
        let (generation, sweeps) = &mut *guard;
        if *generation != project_generation {
            *generation = project_generation;
            sweeps.clear();
        }
        let unreadable: HashSet<&crate::domain::CatalogPath> = live
            .manifest_entries
            .iter()
            .filter(|entry| matches!(entry.disposition, FileDisposition::Unreadable { .. }))
            .map(|entry| &entry.path)
            .collect();
        sweeps.retain(|path, _| unreadable.contains(path));
        for path in unreadable {
            let count = sweeps.entry(path.clone()).or_insert(0);
            *count = count.saturating_add(1);
        }
    }

    /// A path that stopped being `Unreadable` (read again, or removed) loses
    /// its consecutive count at once, so a later unreadable spell starts from
    /// zero instead of settling immediately. Counts only drop here.
    fn forget_readable_unreadable_counts_locked(&self, live: &LiveIndex) {
        let unreadable: HashSet<&crate::domain::CatalogPath> = live
            .manifest_entries
            .iter()
            .filter(|entry| matches!(entry.disposition, FileDisposition::Unreadable { .. }))
            .map(|entry| &entry.path)
            .collect();
        self.unreadable_sweeps
            .lock()
            .1
            .retain(|path, _| unreadable.contains(path));
    }

    /// Mark the start of one watcher reconcile sweep; until the guard drops,
    /// every plan publication counts as that single sweep.
    pub(crate) fn begin_reconcile_sweep(&self) -> ReconcileSweepGuard<'_> {
        let id = self.next_reconcile_sweep.fetch_add(1, Ordering::AcqRel);
        self.active_reconcile_sweep.store(id, Ordering::Release);
        ReconcileSweepGuard { handle: self }
    }

    /// Unreadable paths whose sweep counter, under the current project
    /// generation, was observed at or above [`UNREADABLE_SETTLE_SWEEPS`].
    pub(crate) fn settled_unreadable_paths(&self) -> HashSet<crate::domain::CatalogPath> {
        let current_gen = self.project_generation.load(Ordering::Acquire);
        let guard = self.unreadable_sweeps.lock();
        if guard.0 != current_gen {
            return HashSet::new();
        }
        guard
            .1
            .iter()
            .filter(|(_, sweeps)| **sweeps >= UNREADABLE_SETTLE_SWEEPS)
            .map(|(path, _)| path.clone())
            .collect()
    }

    pub(crate) fn terminal_dispositions(
        &self,
    ) -> Arc<Vec<(String, crate::domain::FileDisposition)>> {
        // T046: re-rooted on the published bundle. This was the ONLY lock-free
        // reader of the raw `live` field, which `swap_and_publish` stores four
        // lines before `published_source_set` — so a caller pairing this with
        // any bundle-derived accessor could see new content against the old
        // publication. Off the bundle, the pair is coherent by construction.
        Arc::new(
            self.published_generation()
                .live
                .manifest_entries
                .iter()
                .map(|entry| {
                    (
                        scouted_catalog_path(&entry.path).to_string(),
                        entry.disposition.clone(),
                    )
                })
                .collect(),
        )
    }

    #[must_use]
    pub fn freshness_status(&self) -> Arc<FreshnessStatus> {
        Arc::clone(&self.published_generation().freshness)
    }

    /// Latch an observer-replacement gap as a durable freshness reason.
    ///
    /// A gap is a HISTORICAL fact: for some window no observer covered this
    /// root, so a change could have landed unseen. Freshness is otherwise a
    /// pure function of present state, which is why a later publication that
    /// happens to look clean used to rederive `Current` with nothing having
    /// proved the missed window was recovered.
    ///
    /// `WatcherUnavailable` is the carrier because
    /// [`Self::recompute_freshness_locked`] already retains it verbatim rather
    /// than rederiving it, so the latch survives every ordinary republication.
    /// The latch is one-way for this handle; no current lane can prove the
    /// missed window was recovered.
    ///
    /// Unfenced. Use this ONLY from a caller that already excludes a
    /// concurrent retarget -- today that is `ProjectSlot::reload_with`, which
    /// holds the slot's mutation lock across the whole abort/rebuild window.
    /// Every caller that cannot exclude one (a watcher incarnation that may
    /// have been superseded) must use
    /// [`Self::latch_observer_gap_at_generation`] instead, or it will degrade
    /// the project that replaced it -- and `WatcherUnavailable` makes sidecar
    /// reads answer 503.
    pub(crate) fn latch_observer_gap(&self) {
        let _wg = self.write_mutex.lock();
        self.latch_observer_gap_locked();
    }

    /// Test door: latch the observer gap so an integration test can hold an
    /// index that reports lost observations (spec 036, FR-017).
    #[cfg(feature = "__test-internals")]
    #[doc(hidden)]
    pub fn latch_observer_gap_for_tests(&self) {
        self.latch_observer_gap();
    }

    /// The stamp under which `relative_path`'s disk content was last found equal
    /// to the indexed content by hash, for this project generation.
    pub(crate) fn verified_stamp(&self, relative_path: &str) -> Option<VerifiedStamp> {
        let generation = self.current_project_generation();
        let table = self.verified_by_content.lock();
        (table.0 == generation)
            .then(|| table.1.get(relative_path).cloned())
            .flatten()
    }

    /// Fold one observed modification time into the filesystem clock and
    /// return the newest plausible time seen for this project (round 3 item
    /// 2). A modification time later than the filesystem's "now" (an archive
    /// stamped in the future) is ignored, so it can never make the racy
    /// window look passed for other files. "Now" is a probe of the
    /// filesystem's own clock; without one, the host clock bounds what is
    /// plausible, and the racy "now" stays the newest plausible time seen,
    /// so a stamp inside the window is never trusted.
    pub(crate) fn observe_filesystem_time(
        &self,
        modified: Option<SystemTime>,
    ) -> Option<SystemTime> {
        let generation = self.current_project_generation();
        let now = self
            .filesystem_now(generation)
            .unwrap_or_else(SystemTime::now);
        let mut clock = self.filesystem_clock.lock();
        if clock.generation != generation {
            *clock = FilesystemClock {
                generation,
                ..FilesystemClock::default()
            };
        }
        if let Some(modified) = modified.filter(|modified| *modified <= now + PROBE_SLACK) {
            clock.high_water = Some(clock.high_water.map_or(modified, |high| high.max(modified)));
        }
        clock.high_water.map(|high| high.min(now))
    }

    /// The filesystem's current time, from the modification time of a file
    /// this process writes in the project's state directory, refreshed at
    /// most every [`PROBE_REFRESH`]; between probes it advances by the
    /// monotonic clock. `None` without a state directory or when the write
    /// fails.
    fn filesystem_now(&self, generation: u64) -> Option<SystemTime> {
        {
            let clock = self.filesystem_clock.lock();
            if clock.generation == generation
                && let Some((taken, at)) = clock.probe
                && taken.elapsed() < PROBE_REFRESH
            {
                return Some(at + taken.elapsed());
            }
        }
        // The probe's I/O runs without the lock.
        let state_dir = self.project_state_dir()?;
        let probe = state_dir.as_path().join(FILESYSTEM_CLOCK_PROBE);
        std::fs::write(&probe, b"").ok()?;
        let at = std::fs::metadata(&probe).ok()?.modified().ok()?;
        let taken = Instant::now();
        let mut clock = self.filesystem_clock.lock();
        if clock.generation != generation {
            *clock = FilesystemClock {
                generation,
                ..FilesystemClock::default()
            };
        }
        clock.probe = Some((taken, at));
        Some(at)
    }

    /// Drop the content stamp of a path that was removed.
    pub(crate) fn forget_verified_stamp(&self, relative_path: &str) {
        self.verified_by_content.lock().1.remove(relative_path);
    }

    /// Remember that `relative_path` was compared by content under `stamp`.
    pub(crate) fn record_verified_stamp(&self, relative_path: &str, stamp: VerifiedStamp) {
        let generation = self.current_project_generation();
        let mut table = self.verified_by_content.lock();
        if table.0 != generation {
            *table = (generation, HashMap::new());
        }
        table.1.insert(relative_path.to_string(), stamp);
    }

    /// Latch only if the publication still carries `expected_project_generation`.
    ///
    /// Returns whether the latch committed. A refusal is not an error: it
    /// means this caller's incarnation no longer serves the published root, so
    /// its gap is not this project's gap.
    pub(crate) fn latch_observer_gap_at_generation(
        &self,
        expected_project_generation: u64,
    ) -> bool {
        let _wg = self.write_mutex.lock();
        if self.published_generation().project_generation != expected_project_generation {
            return false;
        }
        self.latch_observer_gap_locked();
        true
    }

    /// The outage the published root is marked with, if any. Each pause has its
    /// own number.
    pub(crate) fn root_outage(&self) -> Option<u64> {
        let (outage, generation) = *self.root_unreachable.lock();
        (generation == Some(self.project_generation.load(Ordering::Acquire))).then_some(outage)
    }

    /// Publish that the root of `expected_project_generation` cannot be reached.
    /// Unlike the observer gap this is reversible.
    pub(crate) fn mark_root_unreachable_at_generation(&self, expected_project_generation: u64) {
        let _wg = self.write_mutex.lock();
        if self.project_generation.load(Ordering::Acquire) != expected_project_generation {
            return;
        }
        let already_marked = self.root_outage().is_some();
        {
            let mut mark = self.root_unreachable.lock();
            *mark = (mark.0 + 1, Some(expected_project_generation));
        }
        if !already_marked {
            self.publish_root_mark_locked();
        }
    }

    /// A complete sweep that started after `outage` ended saw the whole root.
    pub(crate) fn clear_root_outage(&self, outage: u64) {
        let _wg = self.write_mutex.lock();
        if self.root_outage() == Some(outage) {
            self.root_unreachable.lock().1 = None;
            self.publish_root_mark_locked();
        }
    }

    fn publish_root_mark_locked(&self) {
        let live = (*self.live.load_full()).clone();
        let scout_plan = self.scout_plan.load_full();
        self.recompute_freshness_locked(&live, scout_plan.as_deref());
        self.swap_and_publish_retaining_content(live);
    }

    fn latch_observer_gap_locked(&self) {
        let current = self.freshness_status.load_full();
        let (last_valid, mut reasons) = match current.as_ref() {
            FreshnessStatus::Degraded {
                last_valid_content_generation,
                reason_codes,
            } => (*last_valid_content_generation, reason_codes.clone()),
            FreshnessStatus::Current | FreshnessStatus::Verifying => {
                (self.published_generation().content_generation, Vec::new())
            }
        };
        if reasons.contains(&FreshnessReason::WatcherUnavailable) {
            return;
        }
        reasons.push(FreshnessReason::WatcherUnavailable);
        self.freshness_status
            .store(Arc::new(FreshnessStatus::Degraded {
                last_valid_content_generation: last_valid,
                reason_codes: reasons,
            }));
        let live = (*self.live.load_full()).clone();
        self.swap_and_publish_retaining_content(live);
    }

    pub(crate) fn set_freshness_status(&self, status: FreshnessStatus) {
        let _wg = self.write_mutex.lock();
        self.freshness_status.store(Arc::new(status));
        let live = (*self.live.load_full()).clone();
        self.swap_and_publish_retaining_content(live);
    }

    /// Lock-free read: returns a guard that derefs to `&LiveIndex`.
    ///
    /// The returned guard holds a snapshot of the index at the time of the call.
    /// Concurrent writes do not affect the snapshot — they swap in a new `Arc`
    /// that subsequent `read()` calls will see.
    pub fn read(&self) -> Arc<LiveIndex> {
        Arc::clone(&self.published_generation().live)
    }

    /// Single-flight impact analyses that share this index and its sidecar
    /// baseline cache. Watcher updates remain generation/publication fenced.
    pub(crate) async fn lock_impact_analysis(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.impact_mutex.lock().await
    }

    /// [`Self::lock_impact_analysis`] for synchronous callers: `None` while
    /// another impact analysis holds it.
    #[cfg(feature = "embed")]
    pub(crate) fn try_lock_impact_analysis(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        self.impact_mutex.try_lock().ok()
    }

    pub fn published_generation(&self) -> Arc<PublishedGeneration> {
        self.published_source_set.load_full().current_generation()
    }

    pub(crate) fn subscribe_publications(&self) -> tokio::sync::watch::Receiver<u64> {
        self.publications.subscribe()
    }

    pub(crate) fn queue_impact_path_observation(
        &self,
        path: &str,
        expires_at: Instant,
    ) -> Arc<ImpactPathTicket> {
        let ticket = Arc::new(ImpactPathTicket {
            path: path.to_owned(),
            expires_at,
            observation: OnceLock::new(),
        });
        self.pending_impact_paths
            .send(Some(Arc::downgrade(&ticket)))
            .expect("the index owns the impact registration receiver");
        ticket
    }

    pub(crate) fn finish_impact_path_observation(
        &self,
        ticket: &ImpactPathTicket,
    ) -> Option<ImpactPathObservation> {
        let mut paths = self.impact_path_versions.lock();
        if ticket.observation.get().is_none() {
            paths
                .versions
                .retain(|_, version| version.strong_count() != 0);
            self.settle_pending_impact_paths(&mut paths, &self.published_generation());
        }
        if Instant::now() >= ticket.expires_at {
            return None;
        }
        Some(
            ticket
                .observation
                .get()
                .expect("the queued impact ticket precedes this worker's marker")
                .clone(),
        )
    }

    fn settle_pending_impact_paths(
        &self,
        paths: &mut ImpactPathVersions,
        published: &PublishedGeneration,
    ) {
        // The sender never waits for the registry lock. With the sole receiver
        // under that lock, the marker cuts a finite batch: any later tickets
        // for a publisher's batch will be settled against the new publication.
        self.pending_impact_paths
            .send(None)
            .expect("the index owns the impact registration receiver");
        while let Some(ticket) = paths
            .pending
            .try_recv()
            .expect("the receiver can read through its queued marker")
        {
            let Some(ticket) = ticket.upgrade() else {
                continue;
            };
            if Instant::now() >= ticket.expires_at {
                continue;
            }
            let version = paths
                .versions
                .get(&ticket.path)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| {
                    let version = Arc::new(AtomicU64::new(0));
                    paths
                        .versions
                        .insert(ticket.path.clone(), Arc::downgrade(&version));
                    version
                });
            ticket
                .observation
                .set(ImpactPathObservation {
                    observed_version: version.load(Ordering::Relaxed),
                    observed_hash: published
                        .live
                        .files
                        .get(&ticket.path)
                        .map(|file| file.content_hash.clone()),
                    version,
                })
                .expect("each impact ticket is queued and settled once");
        }
    }

    /// Read the current published file and clone its pre-update snapshot while
    /// holding the same writer lock. This leaves
    /// the slot available until a receiving handler conditionally commits it.
    pub(crate) fn peek_pre_update_for_published_content(
        &self,
        path: &str,
        expected_gen: u64,
        content_hash: &str,
        observation: Option<&ImpactPathObservation>,
        wait: Duration,
    ) -> PublishedContentPeek {
        let Some(_wg) = self.write_mutex.try_lock_for(wait) else {
            return PublishedContentPeek::WriterBusy;
        };
        if self.project_generation.load(Ordering::Acquire) != expected_gen {
            return PublishedContentPeek::ProjectMoved;
        }
        let published = self.published_generation();
        if observation.is_some_and(|observation| observation.is_superseded(content_hash)) {
            return PublishedContentPeek::Superseded;
        }
        if published
            .live
            .files
            .get(path)
            .is_none_or(|file| file.content_hash != content_hash)
        {
            return PublishedContentPeek::NotPublished;
        }
        let pre_update = self
            .pre_update_snapshots
            .lock()
            .get(path)
            .map(|stored| (stored.snapshot.clone(), stored.replacement));
        PublishedContentPeek::Published {
            published,
            pre_update,
        }
    }

    pub fn published_source_set(&self) -> Arc<PublishedSourceSet> {
        self.published_source_set.load_full()
    }

    pub fn publication_fence(&self) -> PublicationFence {
        let published = self.published_generation();
        PublicationFence {
            publication_generation: published.publication_generation,
            content_generation: published.content_generation,
            project_generation: published.project_generation,
        }
    }

    pub fn matches_publication_fence(&self, expected: PublicationFence) -> bool {
        self.publication_fence() == expected
    }

    pub fn prepare_bridge_rebuild(&self) -> PreparedKnowledgeBridge {
        let published = self.published_generation();
        let fence = PublicationFence {
            publication_generation: published.publication_generation,
            content_generation: published.content_generation,
            project_generation: published.project_generation,
        };
        let bridge = published
            .source
            .as_deref()
            .map(|source| {
                Arc::new(build_knowledge_bridge(
                    &published.live,
                    source,
                    published.content_generation,
                    &BridgeLimits::default(),
                ))
            })
            .unwrap_or_else(|| Arc::new(KnowledgeBridge::default()));
        PreparedKnowledgeBridge { fence, bridge }
    }

    pub fn publish_prepared_bridge(&self, prepared: PreparedKnowledgeBridge) -> bool {
        let _write_guard = self.write_mutex.lock();
        let previous_source_set = self.published_source_set.load_full();
        let previous = previous_source_set.current_generation();
        let current_fence = PublicationFence {
            publication_generation: previous.publication_generation,
            content_generation: previous.content_generation,
            project_generation: previous.project_generation,
        };
        if current_fence != prepared.fence {
            self.rejected_stale_mutations.fetch_add(1, Ordering::AcqRel);
            return false;
        }

        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let authority = build_published_authority(
            &previous.live,
            previous.source.as_deref(),
            previous.source_version.as_deref(),
            previous.content_generation,
            &prepared.bridge,
            &previous.code_signals,
            previous.manifest.as_deref(),
        );
        let published_generation = Arc::new(PublishedGeneration {
            publication_generation: generation,
            content_generation: previous.content_generation,
            project_generation: previous.project_generation,
            source: previous.source.clone(),
            source_version: previous.source_version.clone(),
            freshness: Arc::clone(&previous.freshness),
            scout_plan: previous.scout_plan.clone(),
            manifest: previous.manifest.clone(),
            code_signals: Arc::clone(&previous.code_signals),
            bridge: prepared.bridge,
            authority,
            live: Arc::clone(&previous.live),
            health: Arc::clone(&previous.health),
            outline: Arc::clone(&previous.outline),
            memory_counts: std::sync::OnceLock::new(),
            code_mode_withheld: std::sync::OnceLock::new(),
        });
        self.published_source_set
            .store(Arc::new(previous_source_set.next_after_current_publish(
                previous_source_set.current_source_id.clone(),
                published_generation,
            )));
        true
    }

    pub fn prepare_authority_rebuild(&self) -> PreparedKnowledgeAuthority {
        let published = self.published_generation();
        let fence = AuthorityPublicationFence {
            publication: PublicationFence {
                publication_generation: published.publication_generation,
                content_generation: published.content_generation,
                project_generation: published.project_generation,
            },
            source: published.source.as_deref().cloned(),
            source_version: published.source_version.as_deref().cloned(),
        };
        let authority = build_published_authority(
            &published.live,
            published.source.as_deref(),
            published.source_version.as_deref(),
            published.content_generation,
            &published.bridge,
            &published.code_signals,
            published.manifest.as_deref(),
        );
        PreparedKnowledgeAuthority { fence, authority }
    }

    pub fn publish_prepared_authority(&self, prepared: PreparedKnowledgeAuthority) -> bool {
        let _write_guard = self.write_mutex.lock();
        let previous_source_set = self.published_source_set.load_full();
        let previous = previous_source_set.current_generation();
        let current_fence = AuthorityPublicationFence {
            publication: PublicationFence {
                publication_generation: previous.publication_generation,
                content_generation: previous.content_generation,
                project_generation: previous.project_generation,
            },
            source: previous.source.as_deref().cloned(),
            source_version: previous.source_version.as_deref().cloned(),
        };
        if current_fence != prepared.fence {
            self.rejected_stale_mutations.fetch_add(1, Ordering::AcqRel);
            return false;
        }

        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let published_generation = Arc::new(PublishedGeneration {
            publication_generation: generation,
            content_generation: previous.content_generation,
            project_generation: previous.project_generation,
            source: previous.source.clone(),
            source_version: previous.source_version.clone(),
            freshness: Arc::clone(&previous.freshness),
            scout_plan: previous.scout_plan.clone(),
            manifest: previous.manifest.clone(),
            code_signals: Arc::clone(&previous.code_signals),
            bridge: Arc::clone(&previous.bridge),
            authority: prepared.authority,
            live: Arc::clone(&previous.live),
            health: Arc::clone(&previous.health),
            outline: Arc::clone(&previous.outline),
            memory_counts: std::sync::OnceLock::new(),
            code_mode_withheld: std::sync::OnceLock::new(),
        });
        self.published_source_set
            .store(Arc::new(previous_source_set.next_after_current_publish(
                previous_source_set.current_source_id.clone(),
                published_generation,
            )));
        true
    }

    /// Install a background-built bridge over a still-loading placeholder.
    ///
    /// Retaining publishes (verify, freshness) may advance
    /// `publication_generation` while cloning the placeholder. That is not a
    /// content change, so the prepared bridge is still the one for this
    /// generation. A content publish builds its own bridge and clears Loading;
    /// this install then refuses.
    fn publish_deferred_knowledge(&self, prepared: PreparedDeferredKnowledge) -> bool {
        let _write_guard = self.write_mutex.lock();
        let previous_source_set = self.published_source_set.load_full();
        let previous = previous_source_set.current_generation();
        if !matches!(previous.bridge.coverage, DerivedCoverage::Loading) {
            return false;
        }
        if previous.content_generation != prepared.fence.content_generation
            || previous.project_generation != prepared.fence.project_generation
        {
            self.rejected_stale_mutations.fetch_add(1, Ordering::AcqRel);
            return false;
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let published_generation = Arc::new(PublishedGeneration {
            publication_generation: generation,
            content_generation: previous.content_generation,
            project_generation: previous.project_generation,
            source: previous.source.clone(),
            source_version: previous.source_version.clone(),
            freshness: Arc::clone(&previous.freshness),
            scout_plan: previous.scout_plan.clone(),
            manifest: previous.manifest.clone(),
            code_signals: Arc::clone(&previous.code_signals),
            bridge: prepared.bridge,
            authority: prepared.authority,
            live: Arc::clone(&previous.live),
            health: Arc::clone(&previous.health),
            outline: Arc::clone(&previous.outline),
            memory_counts: std::sync::OnceLock::new(),
            code_mode_withheld: std::sync::OnceLock::new(),
        });
        self.published_source_set
            .store(Arc::new(previous_source_set.next_after_current_publish(
                previous_source_set.current_source_id.clone(),
                published_generation,
            )));
        true
    }

    /// Block until the placeholder bridge is replaced.
    ///
    /// Used by curation recovery when a replay directory actually needs the
    /// ledger. The no-replay startup path does not call this, so it does not
    /// sit on Ready.
    pub(crate) fn wait_until_knowledge_bridge_published(&self) {
        while matches!(
            self.published_generation().bridge.coverage,
            DerivedCoverage::Loading
        ) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The filler panicked or could not be spawned. Leave partial coverage so
    /// waiters unblock and nobody reads the placeholder as a complete bridge.
    fn abandon_loading_knowledge_as_partial(&self) {
        let _write_guard = self.write_mutex.lock();
        self.abandon_loading_knowledge_as_partial_locked();
    }

    fn abandon_loading_knowledge_as_partial_locked(&self) {
        // ponytail: one synthetic card breach stands in for a failed build.
        // Upgrade path: a typed Unavailable coverage if callers need to
        // distinguish "budget truncated" from "publication failed".
        let partial = DerivedCoverage::Truncated {
            breaches: vec![LimitBreach {
                kind: DerivedLimitKind::Cards,
                omitted: 1,
            }],
        };
        let previous_source_set = self.published_source_set.load_full();
        let previous = previous_source_set.current_generation();
        if !matches!(previous.bridge.coverage, DerivedCoverage::Loading) {
            return;
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let mut authority = (*previous.authority).clone();
        authority.coverage = partial.clone();
        authority.curation_eligible = false;
        let published_generation = Arc::new(PublishedGeneration {
            publication_generation: generation,
            content_generation: previous.content_generation,
            project_generation: previous.project_generation,
            source: previous.source.clone(),
            source_version: previous.source_version.clone(),
            freshness: Arc::clone(&previous.freshness),
            scout_plan: previous.scout_plan.clone(),
            manifest: previous.manifest.clone(),
            code_signals: Arc::clone(&previous.code_signals),
            bridge: Arc::new(KnowledgeBridge {
                coverage: partial,
                ..KnowledgeBridge::default()
            }),
            authority: Arc::new(authority),
            live: Arc::clone(&previous.live),
            health: Arc::clone(&previous.health),
            outline: Arc::clone(&previous.outline),
            memory_counts: std::sync::OnceLock::new(),
            code_mode_withheld: std::sync::OnceLock::new(),
        });
        self.published_source_set
            .store(Arc::new(previous_source_set.next_after_current_publish(
                previous_source_set.current_source_id.clone(),
                published_generation,
            )));
    }

    #[cfg(all(test, feature = "server"))]
    pub(crate) fn install_loading_knowledge_for_test(&self) {
        let _write_guard = self.write_mutex.lock();
        let previous_source_set = self.published_source_set.load_full();
        let previous = previous_source_set.current_generation();
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let published_generation = Arc::new(PublishedGeneration {
            publication_generation: generation,
            content_generation: previous.content_generation,
            project_generation: previous.project_generation,
            source: previous.source.clone(),
            source_version: previous.source_version.clone(),
            freshness: Arc::clone(&previous.freshness),
            scout_plan: previous.scout_plan.clone(),
            manifest: previous.manifest.clone(),
            code_signals: Arc::clone(&previous.code_signals),
            bridge: Arc::new(KnowledgeBridge::loading()),
            authority: Arc::new(KnowledgeAuthorityView::loading(previous.content_generation)),
            live: Arc::clone(&previous.live),
            health: Arc::clone(&previous.health),
            outline: Arc::clone(&previous.outline),
            memory_counts: std::sync::OnceLock::new(),
            code_mode_withheld: std::sync::OnceLock::new(),
        });
        self.published_source_set
            .store(Arc::new(previous_source_set.next_after_current_publish(
                previous_source_set.current_source_id.clone(),
                published_generation,
            )));
    }

    pub fn refresh_source_metadata(&self) -> bool {
        let _write_guard = self.write_mutex.lock();
        let previous = self.published_generation();
        let live = self.live.load_full();
        let scout_plan = self.scout_plan.load_full();
        let candidate = capture_published_manifest(&live, scout_plan.as_deref());
        let candidate_source = candidate.as_ref().map(|manifest| &manifest.source);
        let candidate_version = candidate.as_ref().map(|manifest| &manifest.source_version);
        if candidate_source == previous.source.as_deref()
            && candidate_version == previous.source_version.as_deref()
        {
            return false;
        }
        self.swap_and_publish_retaining_content((*live).clone());
        true
    }

    /// Capture the exact content/source version a git-temporal result will
    /// describe. Refresh first so bytes-identical commits and branch movement
    /// are fenced even when the filesystem watcher has no content event.
    pub fn git_temporal_publication_fence(&self) -> GitTemporalPublicationFence {
        self.refresh_source_metadata();
        let published = self.published_generation();
        GitTemporalPublicationFence {
            project_generation: published.project_generation,
            content_generation: published.content_generation,
            source: published.source.as_deref().cloned(),
            source_version: published.source_version.as_deref().cloned(),
        }
    }

    /// Acquire exclusive write access. The returned guard holds an owned clone
    /// of the current `LiveIndex`. Mutations via `DerefMut` mark the guard
    /// dirty; on drop the modified index is swapped in and published.
    pub fn write(&self) -> SharedIndexWriteGuard<'_> {
        let mutex = self.write_mutex.lock();
        let snapshot = (*self.live.load_full()).clone();
        SharedIndexWriteGuard {
            handle: self,
            _mutex: mutex,
            index: Some(snapshot),
            dirty: false,
        }
    }

    /// Lock-free read of the published state snapshot.
    pub fn published_state(&self) -> Arc<PublishedIndexState> {
        Arc::clone(&self.published_generation().health)
    }

    /// Lock-free read of the published repo outline.
    pub fn published_repo_outline(&self) -> Arc<RepoOutlineView> {
        Arc::clone(&self.published_generation().outline)
    }

    pub(crate) fn mark_pending<'a>(
        &self,
        generation: u64,
        paths: impl IntoIterator<Item = &'a str>,
    ) {
        let mut pending = self.pending_changes.lock();
        pending.extend(paths.into_iter().map(|path| (path.to_owned(), generation)));
    }

    pub(crate) fn settle_pending(&self, path: &str) {
        self.pending_changes.lock().remove(path);
    }

    pub(crate) fn pending_paths(&self) -> Vec<String> {
        let current = self.current_project_generation();
        let mut pending = self.pending_changes.lock();
        pending.retain(|_, generation| *generation == current);
        pending.keys().cloned().collect()
    }

    pub(crate) fn pending_note(&self) -> Option<String> {
        Self::pending_note_for(self.pending_paths().len())
    }

    pub(crate) fn pending_note_for(count: usize) -> Option<String> {
        (count > 0).then(|| {
            format!(
                "{CATCHING_UP}{count} changed path(s) not yet published; answers may miss them."
            )
        })
    }

    pub fn current_project_generation(&self) -> u64 {
        self.project_generation.load(Ordering::Acquire)
    }

    pub fn current_reset_project_generation(&self) -> Option<u64> {
        match self.last_reset_project_generation.load(Ordering::Acquire) {
            0 => None,
            generation => Some(generation),
        }
    }

    pub fn mark_index_folder_reset(&self) -> u64 {
        let generation = self.current_project_generation();
        self.last_reset_project_generation
            .store(generation, Ordering::Release);
        generation
    }

    #[allow(dead_code)]
    pub fn current_rejected_stale_mutations(&self) -> u64 {
        self.rejected_stale_mutations.load(Ordering::Relaxed)
    }

    pub(crate) fn note_rejected_stale_mutation(&self) {
        self.rejected_stale_mutations
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn reload(&self, root: &Path) -> anyhow::Result<()> {
        self.reload_for_binding(root, None)
    }

    /// Reload while explicitly controlling whether source-local project state
    /// is eligible for this binding.
    pub(crate) fn reload_for_binding(
        &self,
        root: &Path,
        project_state_dir: Option<ProjectStateDir>,
    ) -> anyhow::Result<()> {
        self.reload_for_binding_with_exclusions(
            root,
            project_state_dir,
            discovery::SourceExclusions::default(),
        )
    }

    pub fn reload_for_state_placement(
        &self,
        root: &Path,
        state_placement: &StatePlacement,
    ) -> anyhow::Result<()> {
        self.reload_for_binding_with_exclusions(
            root,
            state_placement.directory().cloned(),
            discovery::SourceExclusions::for_state_placement(root, state_placement),
        )
    }

    pub(crate) fn reload_for_binding_with_exclusions(
        &self,
        root: &Path,
        project_state_dir: Option<ProjectStateDir>,
        source_exclusions: discovery::SourceExclusions,
    ) -> anyhow::Result<()> {
        self.reload_for_binding_with_exclusions_cancellation(
            root,
            project_state_dir,
            source_exclusions,
            None,
            PreUpdateRetention::Clear,
        )
    }

    /// Reload for an embedded source while allowing its close path to abandon
    /// the unpublished candidate. Other callers retain the non-cancellable
    /// wrapper above so daemon and watcher semantics are unchanged.
    pub(crate) fn reload_for_binding_with_exclusions_cancellable(
        &self,
        root: &Path,
        project_state_dir: Option<ProjectStateDir>,
        source_exclusions: discovery::SourceExclusions,
        cancel: &AtomicBool,
    ) -> anyhow::Result<()> {
        self.reload_for_binding_with_exclusions_cancellation(
            root,
            project_state_dir,
            source_exclusions,
            Some(cancel),
            PreUpdateRetention::Clear,
        )
    }

    /// The embedded worker's refresh of its OWN bound tree. It reloads the whole
    /// tree where MCP's watcher re-indexes one file through [`Self::update_file`],
    /// so it records the same per-file baseline the watcher would: every file
    /// whose indexed bytes changed keeps its prior image for
    /// `analyze_file_impact`, a removed or newly admitted file drops its slot,
    /// and an untouched file keeps whatever baseline it already held. A
    /// physically replaced root clears them all, as a retarget does.
    pub(crate) fn refresh_bound_tree_cancellable(
        &self,
        root: &Path,
        project_state_dir: Option<ProjectStateDir>,
        source_exclusions: discovery::SourceExclusions,
        cancel: &AtomicBool,
    ) -> anyhow::Result<()> {
        self.reload_for_binding_with_exclusions_cancellation(
            root,
            project_state_dir,
            source_exclusions,
            Some(cancel),
            PreUpdateRetention::RecordChangedFiles,
        )
    }

    fn reload_for_binding_with_exclusions_cancellation(
        &self,
        root: &Path,
        project_state_dir: Option<ProjectStateDir>,
        source_exclusions: discovery::SourceExclusions,
        cancel: Option<&AtomicBool>,
        retention: PreUpdateRetention,
    ) -> anyhow::Result<()> {
        check_reload_cancelled(cancel)?;
        // Watermark the published live root before the out-of-lock candidate
        // build so observer admissions that land during the window can be
        // carried into the candidate or fail the reload closed.
        let watermark_live = self.live.load_full();
        // Build new index data OUTSIDE the write lock (file I/O + parsing).
        // Only the final swap acquires the mutex, reducing block time from
        // seconds (full I/O) to milliseconds (in-memory index rebuild).
        let mut data = LiveIndex::build_reload_data_for_binding_with_exclusions_cancellable(
            root,
            project_state_dir.as_ref(),
            &source_exclusions,
            cancel,
            (watermark_live.index_state() == IndexState::Loading
                || retention == PreUpdateRetention::RecordChangedFiles)
                .then_some(&self.reload_progress),
        )?;
        check_reload_cancelled(cancel)?;
        let admitted_anchor = *self.admitted_physical_anchor.lock();
        // Ada A: physical replacement = dev+ino anchor change or path-vanish
        // only — no mtime tripwire, no admitted-boundary refresh (reject B).
        let path_vanish_replacement =
            crate::live_index::index_lifecycle::activation::project_source_authority_path_vanish_pending(
                root,
            ) || indexed_tree_absent_from_disk(&watermark_live, root);
        crate::live_index::index_lifecycle::activation::evict_project_source_authority_if_anchor_changed(
            root,
            admitted_anchor,
        );
        let authority =
            crate::live_index::index_lifecycle::activation::project_source_authority(root);
        let anchor_replacement = admitted_anchor.is_some()
            && admitted_anchor
                != crate::live_index::index_lifecycle::physical_root::PhysicalRootAnchor::observe(
                    root,
                );
        let admission_identity_mismatch =
            crate::live_index::index_lifecycle::physical_root::PhysicalRootIdentity::from_stored(
                self.admitted_root.load(Ordering::Acquire),
            )
            .is_some_and(|admitted| admitted != authority.admission_root());
        let observed_replacement =
            anchor_replacement || path_vanish_replacement || admission_identity_mismatch;
        if observed_replacement {
            self.physical_replacement_latched
                .store(true, Ordering::Release);
        }
        let physical_replacement =
            observed_replacement || self.physical_replacement_latched.load(Ordering::Acquire);
        let scout_plan = Arc::clone(&data.scout_plan);
        let is_degraded = matches!(scout_plan.coverage, crate::domain::CoverageStatus::Degraded);
        let dismissals = std::mem::take(&mut data.dismissals);
        let mut live = LiveIndex::from_reload_data(data);
        // Deterministic test observation point: the replacement is built but the
        // write lock is not yet held, so the live index remains mutable.
        #[cfg(test)]
        reload_outside_lock::fire();
        let _wg = self.write_mutex.lock();
        check_reload_cancelled(cancel)?;
        let current_live = self.live.load_full();
        merge_post_watermark_live_admissions(&watermark_live, &current_live, &mut live)?;
        // Not gated on the replacement latch: the latch keeps freshness off
        // Current for the life of the handle, and a candidate manifest that
        // lists a path as unreadable has itself just observed that file on
        // disk. Dropping its record would take the file's rows out of every
        // answer with no caveat; kept, an answer that cites it is compared
        // with the disk, which names it (FR-018).
        if matches!(retention, PreUpdateRetention::RecordChangedFiles) {
            retain_unreadable_records(&current_live, &mut live)?;
        }
        self.source_exclusions.store(Arc::new(source_exclusions));
        self.scout_plan.store(Some(scout_plan));
        // A latched observer gap outlives a reload. This rebuild proves present
        // state; it does not prove the missed window was recovered, and the two
        // are not the same claim. Carrying it forward is the whole difference
        // between "the tree looks clean now" and "nothing was lost".
        //
        // Nothing retires the latch. No lane reachable from here can prove a
        // change that landed unseen was recovered -- a file created and
        // deleted inside the gap leaves no trace to rebuild from -- so the
        // latch is one-way for the life of this handle.
        let latched_gap = matches!(
            self.freshness_status.load_full().as_ref(),
            FreshnessStatus::Degraded { reason_codes, .. }
                if reason_codes.contains(&FreshnessReason::WatcherUnavailable)
        );
        let mut reason_codes = Vec::new();
        if (is_degraded || physical_replacement)
            && !reason_codes.contains(&FreshnessReason::ReconciliationPending)
        {
            reason_codes.push(FreshnessReason::ReconciliationPending);
        }
        if latched_gap {
            reason_codes.push(FreshnessReason::WatcherUnavailable);
        }
        self.freshness_status
            .store(Arc::new(if reason_codes.is_empty() {
                FreshnessStatus::Current
            } else {
                FreshnessStatus::Degraded {
                    last_valid_content_generation: self.published_generation().content_generation,
                    reason_codes,
                }
            }));
        self.project_state_dir
            .store(project_state_dir.map(Arc::new));
        self.project_generation.fetch_add(1, Ordering::AcqRel);
        // Deterministic test observation point: the generation has advanced but
        // the previous root is still published (no-op in release).
        #[cfg(test)]
        reload_mid_commit::fire();
        // Path-keyed pre-update snapshots belong to the previous project
        // generation. Clear them under the same writer lock as the retarget so
        // a late impact request cannot consume a replacement project's state.
        // Only a replacement THIS reload observed retires the baselines. The
        // latch outlives it to keep freshness honest; on a later reload of
        // the tree now present the baselines describe that tree.
        let baselines = match retention {
            PreUpdateRetention::RecordChangedFiles if !observed_replacement => {
                Some(changed_file_baselines(&current_live, &live))
            }
            _ => {
                self.pre_update_snapshots.lock().clear();
                None
            }
        };
        self.swap_and_publish(live);
        if let Some(baselines) = baselines {
            let replacement = self.publication_fence();
            for (path, snapshot) in baselines {
                self.record_pre_update_snapshot_for_publication(&path, snapshot, None, replacement);
            }
        }
        // Recorded only now that these verdicts are installed: every early
        // return above (cancel, merge refusal) keeps the old index and its
        // held dismissal state.
        crate::knowledge::secret_dismissals::set_held_dismissals(root, dismissals);
        self.last_reset_project_generation
            .store(0, Ordering::Release);
        Ok(())
    }

    pub(crate) fn is_source_excluded(&self, relative_path: &Path) -> bool {
        self.source_exclusions
            .load()
            .excludes_relative(relative_path)
    }

    fn record_pre_update_snapshot_for_publication(
        &self,
        path: &str,
        snapshot: Option<PreUpdateSnapshot>,
        previous: Option<&IndexedFile>,
        replacement: PublicationFence,
    ) -> bool {
        let mut snapshots = self.pre_update_snapshots.lock();
        // Keep the existing baseline and fence when the impact inputs are
        // unchanged. An explicit update can still fill an empty slot.
        if previous.is_some() && snapshots.contains_key(path) {
            let published = self.published_generation();
            let after = published.live.files.get(path).map(|file| file.as_ref());
            if !impact_file_changed(previous, after) {
                return false;
            }
        }
        let snapshot_created = snapshot.is_some();
        if let Some(snapshot) = snapshot {
            snapshots.insert(
                path.to_string(),
                StoredPreUpdateSnapshot {
                    snapshot,
                    replacement,
                },
            );
        } else {
            // A path can be removed/demoted and later re-admitted without a
            // pre-state in the current lifetime. Do not let an older lifetime's
            // baseline survive that successful publication.
            snapshots.remove(path);
        }
        snapshot_created
    }

    /// Drop all indexed state and publish a fresh empty index.
    ///
    /// Used to invalidate a stale in-process index after the project has been
    /// switched out-of-band (e.g. a daemon-proxy `index_folder` rebinds the
    /// shared session to a new workspace). Bumps `project_generation` so any
    /// in-flight watcher mutations carrying the old generation are fenced, and
    /// clears any captured pre-update symbol snapshots so they cannot leak into
    /// a later impact diff for the wrong project.
    ///
    /// After this returns, `published_state().file_count == 0`, so the next
    /// local-fallback path (`ensure_local_index`) reloads from the current
    /// repo root instead of serving the previous project.
    pub fn reset_to_empty(&self) {
        let _wg = self.write_mutex.lock();
        self.source_exclusions
            .store(Arc::new(discovery::SourceExclusions::default()));
        self.scout_plan.store(None);
        self.freshness_status
            .store(Arc::new(FreshnessStatus::Verifying));
        self.project_generation.fetch_add(1, Ordering::AcqRel);
        self.swap_and_publish(LiveIndex::empty_live_index());
        self.last_reset_project_generation
            .store(0, Ordering::Release);
        self.pre_update_snapshots.lock().clear();
    }

    pub fn update_file(&self, path: String, file: IndexedFile) {
        let _wg = self.write_mutex.lock();
        let current = self.live.load_full();
        let path_clone = path.clone();
        // Capture pre-update symbols so analyze_file_impact can diff correctly
        // even when the watcher re-indexes before the hook fires.
        let previous = current.get_file(&path);
        let pre_update = previous.map(pre_update_snapshot);
        let mut live = (*current).clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            live.update_file(path, file);
        }));
        match result {
            Ok(()) => {
                self.swap_and_publish(live);
                let replacement = self.publication_fence();
                self.record_pre_update_snapshot_for_publication(
                    &path_clone,
                    pre_update,
                    previous,
                    replacement,
                );
            }
            Err(panic_info) => {
                // Clone-mutate-swap means the original index is untouched on panic —
                // no repair needed, just log and discard the failed clone.
                let msg = panic_info
                    .downcast_ref::<String>()
                    .map(|s| s.as_str())
                    .or_else(|| panic_info.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown");
                tracing::error!(
                    "index mutation panicked for '{}': {} — original index preserved",
                    path_clone,
                    msg
                );
            }
        }
    }

    pub fn update_file_at_generation(
        &self,
        path: &str,
        file: IndexedFile,
        expected_gen: u64,
    ) -> bool {
        let _wg = self.write_mutex.lock();
        let current_gen = self.project_generation.load(Ordering::Acquire);
        if current_gen != expected_gen {
            self.rejected_stale_mutations
                .fetch_add(1, Ordering::Relaxed);
            tracing::trace!(
                path,
                expected_gen,
                current_gen,
                "rejecting stale indexed-file update"
            );
            return false;
        }

        let current = self.live.load_full();
        // Capture pre-update symbols so analyze_file_impact can diff correctly
        // even when the watcher re-indexes before the hook fires.
        let previous = current.get_file(path);
        let pre_update = previous.map(pre_update_snapshot);
        let mut live = (*current).clone();
        let path_owned = path.to_string();
        let path_clone = path_owned.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            live.update_file(path_owned, file);
        }));
        match result {
            Ok(()) => {
                self.swap_and_publish(live);
                let replacement = self.publication_fence();
                self.record_pre_update_snapshot_for_publication(
                    &path_clone,
                    pre_update,
                    previous,
                    replacement,
                );
            }
            Err(panic_info) => {
                // Clone-mutate-swap means the original index is untouched on panic —
                // no repair needed, just log and discard the failed clone.
                let msg = panic_info
                    .downcast_ref::<String>()
                    .map(|s| s.as_str())
                    .or_else(|| panic_info.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown");
                tracing::error!(
                    "index mutation panicked for '{}': {} — original index preserved",
                    path_clone,
                    msg
                );
            }
        }
        true
    }

    /// Publish one admitted file across the content, derived-index, catalog,
    /// and terminal-disposition lanes under one generation fence.
    pub(crate) fn publish_indexed_file_at_generation(
        &self,
        path: &str,
        file: IndexedFile,
        scouted: crate::domain::ScoutedEntry,
        targets: crate::domain::IndexTargets,
        expected_gen: u64,
        expected_index_state_generation: u64,
    ) -> Option<IndexedFilePublicationReceipt> {
        let _wg = self.write_mutex.lock();
        let current_gen = self.project_generation.load(Ordering::Acquire);
        if current_gen != expected_gen {
            self.rejected_stale_mutations
                .fetch_add(1, Ordering::Relaxed);
            tracing::trace!(
                path,
                expected_gen,
                current_gen,
                "rejecting stale indexed-file publication"
            );
            return None;
        }
        let current_index_state_generation = self.published_state.load().generation;
        if current_index_state_generation != expected_index_state_generation {
            tracing::trace!(
                path,
                expected_index_state_generation,
                current_index_state_generation,
                "rejecting indexed-file publication prepared from a stale source bundle"
            );
            return None;
        }

        let current = self.live.load_full();
        let previous = current.get_file(path);
        let pre_update = previous.map(pre_update_snapshot);

        let parse_status = match &file.parse_status {
            ParseStatus::Parsed => crate::domain::index::ParseStatus::Parsed,
            ParseStatus::PartialParse { .. } => crate::domain::index::ParseStatus::PartialParse,
            ParseStatus::Failed { .. } => crate::domain::index::ParseStatus::Failed,
        };
        let disposition = FileDisposition::Indexed {
            targets,
            parse_status,
        };
        let manifest_entry =
            catalog_entry_from_scout(&scouted, disposition, Some(file.content_hash.clone()));
        let mut live = (*current).clone();
        let path_owned = path.to_string();
        let path_for_log = path_owned.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            live.update_file(path_owned, file);
            live.upsert_manifest_entry(manifest_entry);
        }));
        if let Err(panic_info) = result {
            let msg = panic_info
                .downcast_ref::<String>()
                .map(|message| message.as_str())
                .or_else(|| panic_info.downcast_ref::<&str>().copied())
                .unwrap_or("unknown");
            tracing::error!(
                "indexed-file publication panicked for '{}': {} — original index preserved",
                path_for_log,
                msg
            );
            return None;
        }

        let updated_scout_plan = match self.scout_plan_with_entry_locked(scouted, &live) {
            Ok(plan) => plan,
            Err(error) => {
                tracing::error!(path, %error, "failed to refresh indexed-file scout plan");
                return None;
            }
        };

        if let Some(plan) = updated_scout_plan {
            self.scout_plan.store(Some(plan));
        }
        let scout_plan = self.scout_plan.load_full();
        self.recompute_freshness_locked(&live, scout_plan.as_deref());
        self.swap_and_publish(live);
        let published = self.published_generation();
        let replacement = PublicationFence::from_published(&published);
        let snapshot_created = self.record_pre_update_snapshot_for_publication(
            path,
            pre_update,
            previous,
            replacement,
        );
        Some(IndexedFilePublicationReceipt {
            published,
            snapshot_created,
        })
    }

    /// Update only the stored mtime for a file without re-parsing.
    ///
    /// Used by the watcher when a file's content hash matches but its mtime has
    /// drifted (e.g., after `git rebase` or `touch`). Without this, the
    /// reconciliation loop detects the mtime difference and re-checks the file
    /// on every sweep, causing an infinite stale → hash-skip → stale loop.
    pub fn touch_mtime(&self, path: &str, new_mtime: u64) {
        let _wg = self.write_mutex.lock();
        let current = self.live.load_full();
        if let Some(file) = current.files.get(path)
            && file.mtime_secs != new_mtime
        {
            let mut live = (*current).clone();
            let mut updated = (**live.files.get(path).unwrap()).clone();
            updated.mtime_secs = new_mtime;
            live.files.insert(path.to_string(), Arc::new(updated));
            self.swap_and_publish_retaining_content(live);
        }
    }

    pub fn touch_mtime_at_generation(&self, path: &str, new_mtime: u64, expected_gen: u64) -> bool {
        let _wg = self.write_mutex.lock();
        let current_gen = self.project_generation.load(Ordering::Acquire);
        if current_gen != expected_gen {
            self.rejected_stale_mutations
                .fetch_add(1, Ordering::Relaxed);
            tracing::trace!(
                path,
                expected_gen,
                current_gen,
                "rejecting stale mtime touch"
            );
            return false;
        }

        let current = self.live.load_full();
        if let Some(file) = current.files.get(path)
            && file.mtime_secs != new_mtime
        {
            let mut live = (*current).clone();
            let mut updated = (**live.files.get(path).unwrap()).clone();
            updated.mtime_secs = new_mtime;
            live.files.insert(path.to_string(), Arc::new(updated));
            self.swap_and_publish_retaining_content(live);
        }
        true
    }

    pub(crate) fn publish_hash_skip_at_generation(
        &self,
        path: &str,
        new_mtime: u64,
        scouted: crate::domain::ScoutedEntry,
        targets: crate::domain::IndexTargets,
        expected_gen: u64,
        expected_index_state_generation: u64,
    ) -> Option<Arc<PublishedGeneration>> {
        let _wg = self.write_mutex.lock();
        let current_gen = self.project_generation.load(Ordering::Acquire);
        if current_gen != expected_gen {
            self.rejected_stale_mutations
                .fetch_add(1, Ordering::Relaxed);
            tracing::trace!(
                path,
                expected_gen,
                current_gen,
                "rejecting stale hash-skip publication"
            );
            return None;
        }
        let current_index_state_generation = self.published_state.load().generation;
        if current_index_state_generation != expected_index_state_generation {
            tracing::trace!(
                path,
                expected_index_state_generation,
                current_index_state_generation,
                "rejecting hash-skip prepared from a stale source bundle"
            );
            return None;
        }

        let current = self.live.load_full();
        let file = current.files.get(path)?;
        let live_changed = file.mtime_secs != new_mtime && new_mtime != 0;
        let parse_status = match &file.parse_status {
            ParseStatus::Parsed => crate::domain::index::ParseStatus::Parsed,
            ParseStatus::PartialParse { .. } => crate::domain::index::ParseStatus::PartialParse,
            ParseStatus::Failed { .. } => crate::domain::index::ParseStatus::Failed,
        };
        let indexed_disposition = FileDisposition::Indexed {
            targets,
            parse_status,
        };
        let manifest_entry = catalog_entry_from_scout(
            &scouted,
            indexed_disposition,
            Some(file.content_hash.clone()),
        );
        let manifest_changed = !current
            .manifest_entries
            .iter()
            .any(|entry| entry == &manifest_entry);
        if !live_changed
            && !manifest_changed
            && self.scout_plan_holds_entry_locked(&scouted, &current)
        {
            return Some(self.published_generation());
        }
        let mut live = (*current).clone();
        if live_changed {
            let mut updated = (**file).clone();
            updated.mtime_secs = new_mtime;
            live.files.insert(path.to_string(), Arc::new(updated));
        }
        if manifest_changed {
            live.upsert_manifest_entry(manifest_entry);
        }
        let updated_scout_plan = match self.scout_plan_with_entry_locked(scouted, &live) {
            Ok(plan) => plan,
            Err(error) => {
                tracing::error!(path, %error, "failed to refresh hash-skip scout plan");
                return None;
            }
        };
        if !live_changed && updated_scout_plan.is_none() && !manifest_changed {
            return Some(self.published_generation());
        }
        if let Some(plan) = updated_scout_plan {
            self.scout_plan.store(Some(plan));
        }
        let scout_plan = self.scout_plan.load_full();
        self.recompute_freshness_locked(&live, scout_plan.as_deref());
        self.swap_and_publish(live);
        Some(self.published_generation())
    }

    pub fn add_file(&self, path: String, file: IndexedFile) {
        let _wg = self.write_mutex.lock();
        let current = self.live.load_full();
        let previous = current.get_file(&path);
        let pre_update = previous.map(pre_update_snapshot);
        let mut live = (*current).clone();
        let path_clone = path.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            live.add_file(path, file);
        }));
        match result {
            Ok(()) => {
                self.swap_and_publish(live);
                let replacement = self.publication_fence();
                self.record_pre_update_snapshot_for_publication(
                    &path_clone,
                    pre_update,
                    previous,
                    replacement,
                );
            }
            Err(panic_info) => {
                let msg = panic_info
                    .downcast_ref::<String>()
                    .map(|s| s.as_str())
                    .or_else(|| panic_info.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown");
                tracing::error!(
                    "index add panicked for '{}': {} — original index preserved",
                    path_clone,
                    msg
                );
            }
        }
    }

    pub fn remove_file(&self, path: &str) {
        let _wg = self.write_mutex.lock();
        let mut live = (*self.live.load_full()).clone();
        let path_owned = path.to_string();
        let mut removed = false;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            removed = live.remove_file(path);
        }));
        match result {
            Ok(()) => {
                // T038 round-1 repair (same rule as `remove_file_with_fences`):
                // a path nothing held has no removal to publish — a vacuous
                // publish moves the content generation over identical bytes,
                // falsely superseding every CCR handle and repeat-read entry.
                if !removed {
                    return;
                }
                self.swap_and_publish(live);
                self.pre_update_snapshots.lock().remove(path);
            }
            Err(panic_info) => {
                let msg = panic_info
                    .downcast_ref::<String>()
                    .map(|s| s.as_str())
                    .or_else(|| panic_info.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown");
                tracing::error!(
                    "index remove panicked for '{}': {} — original index preserved",
                    path_owned,
                    msg
                );
            }
        }
    }

    pub fn remove_file_at_generation(&self, path: &str, expected_gen: u64) -> bool {
        matches!(
            self.remove_file_outcome_at_generation(path, expected_gen),
            FencedRemoval::Removed(_)
        )
    }

    /// Typed variant of [`Self::remove_file_at_generation`] for callers that
    /// must distinguish a published removal from a fence-held no-op
    /// (`NothingHeld`) — e.g. the embed facade, whose contract reports both as
    /// applied but may only OBSERVE the removal that actually happened.
    pub(crate) fn remove_file_outcome_at_generation(
        &self,
        path: &str,
        expected_gen: u64,
    ) -> FencedRemoval {
        self.remove_file_with_fences(path, expected_gen, None, None, None, None)
    }

    pub fn remove_file_at_publication_fence(&self, path: &str, expected: PublicationFence) -> bool {
        matches!(
            self.remove_file_at_publication_fence_with_receipt(path, expected),
            FencedRemoval::Removed(_)
        )
    }

    pub(crate) fn remove_file_at_publication_fence_with_receipt(
        &self,
        path: &str,
        expected: PublicationFence,
    ) -> FencedRemoval {
        self.remove_file_with_fences(
            path,
            expected.project_generation,
            None,
            Some(expected),
            None,
            None,
        )
    }

    pub(crate) fn remove_file_if_absent_at_publication_fence_with_receipt(
        &self,
        path: &str,
        absolute_path: &Path,
        expected: PublicationFence,
    ) -> FencedRemoval {
        // The observation fence contributes project identity, but an unrelated
        // same-project publication must not pin a confirmed deletion forever.
        // Re-checking filesystem absence under `write_mutex` is the path-local
        // fence: it rejects a delete/recreate race without coupling this path to
        // publications for other files.
        self.remove_file_with_fences(
            path,
            expected.project_generation,
            None,
            None,
            Some(absolute_path),
            None,
        )
    }

    /// Recheck policy under the writer lock, alongside the prior scout entry.
    pub(crate) fn remove_file_if_absent_or_excluded_at_generation(
        &self,
        path: &str,
        expected_entry: &crate::domain::ScoutedEntry,
        expected_gen: u64,
        is_excluded: impl Fn() -> Result<bool, String>,
    ) -> ScopedRemovalResult {
        let proof = std::cell::RefCell::new(None);
        let removal = {
            let prove = || {
                let result = is_excluded();
                *proof.borrow_mut() = Some(result.clone());
                result
            };
            self.remove_file_with_fences(
                path,
                expected_gen,
                Some(expected_entry),
                None,
                expected_entry.absolute_path.as_deref(),
                Some(&prove),
            )
        };
        match removal {
            FencedRemoval::Removed(_) => ScopedRemovalResult::Removed,
            FencedRemoval::NothingHeld => ScopedRemovalResult::NothingHeld,
            FencedRemoval::Rejected => match proof.into_inner() {
                Some(Ok(false)) => ScopedRemovalResult::NotExcluded,
                Some(Err(error)) => ScopedRemovalResult::ProofFailed(error),
                _ => ScopedRemovalResult::Rejected,
            },
        }
    }

    fn remove_file_with_fences(
        &self,
        path: &str,
        expected_gen: u64,
        expected_scout_entry: Option<&crate::domain::ScoutedEntry>,
        expected_publication: Option<PublicationFence>,
        expected_absent_path: Option<&Path>,
        is_excluded: Option<&dyn Fn() -> Result<bool, String>>,
    ) -> FencedRemoval {
        let _wg = self.write_mutex.lock();
        let current_gen = self.project_generation.load(Ordering::Acquire);
        if current_gen != expected_gen {
            self.rejected_stale_mutations
                .fetch_add(1, Ordering::Relaxed);
            tracing::trace!(
                path,
                expected_gen,
                current_gen,
                "rejecting stale file removal"
            );
            return FencedRemoval::Rejected;
        }
        if let Some(expected_publication) = expected_publication {
            let current_publication = self.publication_fence();
            if current_publication != expected_publication {
                tracing::trace!(
                    path,
                    ?expected_publication,
                    ?current_publication,
                    "rejecting stale file removal publication"
                );
                return FencedRemoval::Rejected;
            }
        }
        if let Some(expected_scout_entry) = expected_scout_entry {
            let current_plan = self.scout_plan.load_full();
            let current_entry = current_plan.as_ref().and_then(|plan| {
                plan.entries
                    .iter()
                    .find(|entry| entry.path == expected_scout_entry.path)
            });
            if current_entry != Some(expected_scout_entry) {
                tracing::trace!(
                    path,
                    "rejecting file removal because its scouted base changed"
                );
                return FencedRemoval::Rejected;
            }
        }
        let needs_exclusion = if let Some(absolute_path) = expected_absent_path {
            match std::fs::symlink_metadata(absolute_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let live = self.live.load();
                    if let Some(root) = live.indexed_root.as_deref()
                        && std::fs::metadata(root).is_err()
                    {
                        tracing::trace!(
                            path,
                            "rejecting file removal because the project root is unreachable"
                        );
                        return FencedRemoval::Rejected;
                    }
                    false
                }
                Ok(metadata) => {
                    !(expected_scout_entry.is_some() && is_excluded.is_some())
                        || metadata.file_type().is_file()
                }
                Err(error) => {
                    tracing::trace!(
                        path,
                        %error,
                        "rejecting file removal because absence could not be confirmed"
                    );
                    return FencedRemoval::Rejected;
                }
            }
        } else {
            is_excluded.is_some()
        };
        if needs_exclusion {
            match is_excluded.map(|prove| prove()) {
                Some(Ok(true)) => {}
                Some(Ok(false)) => {
                    tracing::trace!(path, "file exclusion was not proven");
                    return FencedRemoval::Rejected;
                }
                Some(Err(error)) => {
                    tracing::trace!(path, %error, "file exclusion proof failed");
                    return FencedRemoval::Rejected;
                }
                None => return FencedRemoval::Rejected,
            }
        }
        let mut live = (*self.live.load_full()).clone();
        let path_owned = path.to_string();
        let (mut released, mut removed_content) = (false, false);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            released = live.release_unverified(path);
            removed_content = live.remove_file(path);
        }));
        if let Err(panic_info) = result {
            let msg = panic_info
                .downcast_ref::<String>()
                .map(|s| s.as_str())
                .or_else(|| panic_info.downcast_ref::<&str>().copied())
                .unwrap_or("unknown");
            tracing::error!(
                "index remove panicked for '{}': {} — original index preserved",
                path_owned,
                msg
            );
            return FencedRemoval::Rejected;
        }

        let updated_scout_plan = match self.scout_plan_without_path_locked(path) {
            Ok(plan) => plan,
            Err(error) => {
                tracing::error!(path, %error, "failed to refresh scout plan after removal");
                return FencedRemoval::Rejected;
            }
        };

        // D14 fence: `remove_file` and the scout reconciliation are the two
        // components that KNOW whether this path was held anywhere (parsed
        // file, manifest row, scout entry). When neither removed anything,
        // there is no removal to publish — publishing anyway would mint a new
        // publication out of a failed observation.
        let content_changed = removed_content || updated_scout_plan.is_some();
        if !released && !content_changed {
            return FencedRemoval::NothingHeld;
        }

        if let Some(plan) = updated_scout_plan {
            self.scout_plan.store(Some(plan));
        }
        let scout_plan = self.scout_plan.load_full();
        self.recompute_freshness_locked(&live, scout_plan.as_deref());
        // Releasing a withheld record alone changes no content.
        if content_changed {
            self.swap_and_publish(live);
        } else {
            self.swap_and_publish_retaining_content(live);
        }
        self.pre_update_snapshots.lock().remove(path);
        FencedRemoval::Removed(self.published_generation())
    }

    /// Publish one metadata-terminal observation under the same generation
    /// fence and writer boundary as the compatibility live-index projection.
    pub(crate) fn publish_terminal_disposition_at_generation(
        &self,
        path: &str,
        scouted: crate::domain::ScoutedEntry,
        disposition: crate::domain::FileDisposition,
        expected_gen: u64,
        expected_index_state_generation: u64,
    ) -> Option<Arc<PublishedGeneration>> {
        let _wg = self.write_mutex.lock();
        let current_gen = self.project_generation.load(Ordering::Acquire);
        if current_gen != expected_gen {
            self.rejected_stale_mutations
                .fetch_add(1, Ordering::Relaxed);
            tracing::trace!(
                path,
                expected_gen,
                current_gen,
                "rejecting stale terminal disposition"
            );
            return None;
        }
        let current_index_state_generation = self.published_state.load().generation;
        if current_index_state_generation != expected_index_state_generation {
            tracing::trace!(
                path,
                expected_index_state_generation,
                current_index_state_generation,
                "rejecting terminal disposition prepared from a stale source bundle"
            );
            return None;
        }
        let manifest_entry = catalog_entry_from_scout(&scouted, disposition.clone(), None);
        let current = self.live.load_full();
        let retains_last_valid_content = matches!(
            &disposition,
            crate::domain::FileDisposition::Unreadable { .. }
                | crate::domain::FileDisposition::UnstableDuringRead
        );
        // Re-observing the disposition already published (a file that stays
        // unreadable sweep after sweep) changes nothing, so it must not mint
        // a generation. The current bundle already reflects this observation.
        let already_published = current
            .manifest_entries
            .iter()
            .any(|entry| entry == &manifest_entry)
            && (retains_last_valid_content || !current.files.contains_key(path))
            && match self.scout_plan.load_full() {
                Some(plan) => plan
                    .entries
                    .iter()
                    .any(|entry| same_scouted_file(entry, &scouted)),
                None => {
                    !retains_last_valid_content
                        && !current.withheld_since_restore().contains_key(path)
                }
            };
        if already_published {
            return Some(self.published_generation());
        }
        let mut live = (*current).clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if !retains_last_valid_content {
                live.remove_file(path);
            }
            live.upsert_manifest_entry(manifest_entry);
        }));
        if let Err(panic_info) = result {
            let msg = panic_info
                .downcast_ref::<String>()
                .map(|s| s.as_str())
                .or_else(|| panic_info.downcast_ref::<&str>().copied())
                .unwrap_or("unknown");
            tracing::error!(
                "terminal disposition mutation panicked for '{}': {} — original index preserved",
                path,
                msg
            );
            return None;
        }

        let updated_scout_plan = match self.scout_plan_with_entry_locked(scouted, &live) {
            Ok(plan) => plan,
            Err(error) => {
                tracing::error!(path, %error, "failed to refresh terminal scout plan");
                return None;
            }
        };

        if let Some(plan) = updated_scout_plan {
            self.scout_plan.store(Some(plan));
        }
        if retains_last_valid_content {
            let scout_plan = self.scout_plan.load_full();
            self.recompute_freshness_locked(&live, scout_plan.as_deref());
            self.swap_and_publish_retaining_content(live);
        } else {
            let scout_plan = self.scout_plan.load_full();
            self.recompute_freshness_locked(&live, scout_plan.as_deref());
            self.swap_and_publish(live);
            self.pre_update_snapshots.lock().remove(path);
        }
        Some(self.published_generation())
    }

    pub fn mark_snapshot_verify_running(&self) {
        let expected = self.publication_fence();
        let _ = self.mark_snapshot_verify_running_at_fence(expected);
    }

    /// Mark the verify running under the project-generation fence only. Its
    /// progress then moves through the shared counters without publishing.
    ///
    /// Returns `false` only when the project was retargeted: the replacement
    /// owns its own verification state. Unrelated publications (watcher,
    /// freshness, bridge) are not a conflict for a state marker, and treating
    /// them as one stranded the restored index in `Running` forever.
    pub fn mark_snapshot_verify_started_at_generation(
        &self,
        expected_gen: u64,
        progress: SnapshotVerifyProgress,
    ) -> bool {
        let _wg = self.write_mutex.lock();
        if self.project_generation.load(Ordering::Acquire) != expected_gen {
            self.note_rejected_stale_mutation();
            return false;
        }
        let current = self.live.load_full();
        if current.load_source != IndexLoadSource::SnapshotRestore
            || !verify_in_flight(&current.snapshot_verify_state)
        {
            return true;
        }
        let mut live = (*current).clone();
        live.mark_snapshot_verify_running(progress);
        let scout_plan = self.scout_plan.load_full();
        self.recompute_freshness_locked(&live, scout_plan.as_deref());
        self.swap_and_publish_retaining_content(live);
        true
    }

    pub fn mark_snapshot_verify_running_at_fence(
        &self,
        expected: PublicationFence,
    ) -> Option<PublicationFence> {
        let _wg = self.write_mutex.lock();
        if self.publication_fence() != expected {
            self.note_rejected_stale_mutation();
            return None;
        }
        let mut live = (*self.live.load_full()).clone();
        let restored_files = live.files.len();
        live.mark_snapshot_verify_running(SnapshotVerifyProgress::started(
            SystemTime::now(),
            restored_files,
        ));
        let scout_plan = self.scout_plan.load_full();
        self.recompute_freshness_locked(&live, scout_plan.as_deref());
        self.swap_and_publish_retaining_content(live);
        Some(self.publication_fence())
    }

    pub fn mark_snapshot_verify_completed(&self, mismatched_paths: Vec<String>) {
        let expected = self.publication_fence();
        let _ = self.mark_snapshot_verify_completed_at_fence(expected, mismatched_paths);
    }

    /// Resolve the verification under the project-generation fence only; see
    /// [`Self::mark_snapshot_verify_started_at_generation`] for why the
    /// publication fence is not used here.
    pub(crate) fn mark_snapshot_verify_completed_at_generation(
        &self,
        expected_gen: u64,
        completion: impl Into<SnapshotVerifyCompletion>,
    ) -> bool {
        let _wg = self.write_mutex.lock();
        if self.project_generation.load(Ordering::Acquire) != expected_gen {
            self.note_rejected_stale_mutation();
            return false;
        }
        let current = self.live.load_full();
        if current.load_source != IndexLoadSource::SnapshotRestore {
            return true;
        }
        if !verify_in_flight(&current.snapshot_verify_state) {
            return true;
        }
        let mut live = (*current).clone();
        let withheld = live.resolve_snapshot_verify(completion.into());
        let scout_plan = self.scout_plan.load_full();
        self.recompute_freshness_locked(&live, scout_plan.as_deref());
        if withheld {
            self.swap_and_publish(live);
        } else {
            self.swap_and_publish_retaining_content(live);
        }
        true
    }

    /// Resolve a verify that died before it finished as `Failed`, under the
    /// project-generation fence only. Unlike `Completed`, this keeps every
    /// restored row hidden: a pass that died proved nothing about them.
    pub fn mark_snapshot_verify_failed_at_generation(
        &self,
        expected_gen: u64,
        report: SnapshotVerifyReport,
    ) -> bool {
        let _wg = self.write_mutex.lock();
        if self.project_generation.load(Ordering::Acquire) != expected_gen {
            self.note_rejected_stale_mutation();
            return false;
        }
        let current = self.live.load_full();
        if current.load_source != IndexLoadSource::SnapshotRestore
            || !verify_in_flight(&current.snapshot_verify_state)
        {
            return true;
        }
        let mut live = (*current).clone();
        live.snapshot_verify_state = SnapshotVerifyState::Failed(report);
        let scout_plan = self.scout_plan.load_full();
        self.recompute_freshness_locked(&live, scout_plan.as_deref());
        self.swap_and_publish_retaining_content(live);
        true
    }

    /// Publish snapshot-verify results in ONE publication: deletions confirmed
    /// absent, re-read files, terminal admissions, and, when `completion` is
    /// given and nothing was refused, the resolved verify state.
    ///
    /// Fenced per path and on the project generation, never on the
    /// whole-index publication generation, so watcher and freshness-only
    /// publications during the verify are not conflicts. Per path:
    /// - a row whose hash moved since the stat pass was republished by
    ///   another writer from newer bytes; it is `superseded` and left alone;
    /// - a file whose size or mtime moved since the verify read it, or a
    ///   deleted path that exists again, is `refused` and handed back for the
    ///   canonical single-file seam; completion then waits for the caller.
    ///
    /// `None` means the project was retargeted and nothing was published.
    #[cfg(any(not(feature = "embed"), test))]
    #[cfg(any(test, not(any(feature = "server", feature = "embed"))))]
    pub(crate) fn publish_snapshot_verify_at_generation(
        &self,
        expected_gen: u64,
        removals: &[(String, PathBuf)],
        files: Vec<SnapshotVerifiedFile>,
        completion: Option<SnapshotVerifyCompletion>,
    ) -> Option<SnapshotVerifyBatchReceipt> {
        self.publish_snapshot_verify_with_observation(
            expected_gen,
            removals,
            files,
            completion,
            |_, absolute_path| {
                matches!(std::fs::symlink_metadata(absolute_path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            },
            |_, scouted| snapshot_verified_stamp_matches(scouted),
            || true,
        )
    }

    /// The same publication transaction with caller-bound filesystem checks.
    /// Native callers observe each path through their retained source anchor;
    /// the ordinary wrapper retains its existing metadata checks unchanged.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_snapshot_verify_with_observation(
        &self,
        expected_gen: u64,
        removals: &[(String, PathBuf)],
        files: Vec<SnapshotVerifiedFile>,
        completion: Option<SnapshotVerifyCompletion>,
        mut absent: impl FnMut(&str, &Path) -> bool,
        mut stamp_matches: impl FnMut(&str, &crate::domain::ScoutedEntry) -> bool,
        final_admission: impl FnOnce() -> bool,
    ) -> Option<SnapshotVerifyBatchReceipt> {
        let _wg = self.write_mutex.lock();
        if self.project_generation.load(Ordering::Acquire) != expected_gen {
            self.note_rejected_stale_mutation();
            return None;
        }
        let current = self.live.load_full();
        let mut live = (*current).clone();
        let mut receipt = SnapshotVerifyBatchReceipt::default();
        let mut removed_paths = Vec::new();
        let mut evicted_rows = Vec::new();
        let mut scouted_entries = Vec::new();
        // Catalog writes are collected and applied in one pass at the end:
        // finding or replacing a single entry scans the whole manifest.
        let catalog: HashMap<String, usize> = live
            .manifest_entries
            .iter()
            .enumerate()
            .map(|(position, entry)| (scouted_catalog_path(&entry.path).to_string(), position))
            .collect();
        let mut catalog_drop: HashSet<String> = HashSet::new();
        let mut catalog_set: Vec<CatalogEntry> = Vec::new();
        let mut panicked = false;

        for (path, absolute_path) in removals {
            match absent(path, absolute_path) {
                true => {
                    removed_paths.push(path.clone());
                    let row_removed = live.remove_row(path);
                    let entry_held = catalog.contains_key(path);
                    if entry_held {
                        catalog_drop.insert(path.clone());
                    }
                    if row_removed || entry_held {
                        receipt.removed.push(path.clone());
                    }
                }
                false => receipt.refused.push(path.clone()),
            }
        }

        for verified in files {
            let current_hash = live
                .files
                .get(&verified.path)
                .map(|file| file.content_hash.as_str());
            if current_hash != verified.base_hash.as_deref() {
                receipt.superseded.push(verified.path);
                continue;
            }
            if !stamp_matches(&verified.path, &verified.scouted) {
                receipt.refused.push(verified.path);
                continue;
            }
            match verified.admission {
                SnapshotVerifiedAdmission::Indexed { file, targets } => {
                    let parse_status = match &file.parse_status {
                        ParseStatus::Parsed => crate::domain::index::ParseStatus::Parsed,
                        ParseStatus::PartialParse { .. } => {
                            crate::domain::index::ParseStatus::PartialParse
                        }
                        ParseStatus::Failed { .. } => crate::domain::index::ParseStatus::Failed,
                    };
                    let manifest_entry = catalog_entry_from_scout(
                        &verified.scouted,
                        FileDisposition::Indexed {
                            targets,
                            parse_status,
                        },
                        Some(file.content_hash.clone()),
                    );
                    let path = verified.path.clone();
                    let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        live.update_file_with_manifest(path.clone(), *file, false);
                    }));
                    if applied.is_err() {
                        // `update_file` inserts the row before its auxiliary
                        // indices, so a panic can leave this path half
                        // applied. Drop the row and its indices, rebuild the
                        // reverse index once before publishing, and hand the
                        // path to the canonical seam, whose own guard
                        // discards its clone on a panic.
                        tracing::error!(
                            path = %verified.path,
                            "snapshot-verify admission panicked; path removed and retried alone"
                        );
                        // Its trigrams may match neither row, so scan them all.
                        live.trigram_index.remove_file(&verified.path, None);
                        live.remove_row(&verified.path);
                        panicked = true;
                        receipt.refused.push(verified.path);
                        continue;
                    }
                    catalog_set.push(manifest_entry);
                    receipt.indexed.push(verified.path);
                }
                SnapshotVerifiedAdmission::Terminal(disposition) => {
                    let manifest_entry =
                        catalog_entry_from_scout(&verified.scouted, disposition, None);
                    let row_removed = live.remove_row(&verified.path);
                    if row_removed {
                        evicted_rows.push(verified.path.clone());
                    }
                    let entry_changed = catalog
                        .get(&verified.path)
                        .is_none_or(|&position| live.manifest_entries[position] != manifest_entry);
                    if entry_changed {
                        catalog_set.push(manifest_entry);
                    }
                    if row_removed || entry_changed {
                        receipt.terminal.push(verified.path);
                    } else {
                        receipt.unchanged.push(verified.path);
                    }
                }
            }
            scouted_entries.push(verified.scouted);
        }

        if panicked {
            live.rebuild_reverse_index();
        }
        let mut content_changed = panicked
            || !receipt.removed.is_empty()
            || !receipt.indexed.is_empty()
            || !receipt.terminal.is_empty();
        if !catalog_drop.is_empty() || !catalog_set.is_empty() {
            catalog_drop.extend(
                catalog_set
                    .iter()
                    .map(|entry| scouted_catalog_path(&entry.path).to_string()),
            );
            live.manifest_entries
                .retain(|entry| !catalog_drop.contains(scouted_catalog_path(&entry.path)));
            live.manifest_entries.append(&mut catalog_set);
        }
        if content_changed {
            live.sort_manifest_entries();
        }
        if let Some(completion) = completion
            && receipt.refused.is_empty()
            && verify_in_flight(&live.snapshot_verify_state)
            && live.load_source == IndexLoadSource::SnapshotRestore
        {
            content_changed |= live.resolve_snapshot_verify(completion);
            receipt.completed = true;
        }
        if !content_changed && !receipt.completed {
            return Some(receipt);
        }
        if !final_admission() {
            self.note_rejected_stale_mutation();
            return None;
        }
        match self.scout_plan_with_batch_locked(scouted_entries, &removed_paths, &live) {
            Ok(Some(plan)) => self.scout_plan.store(Some(plan)),
            Ok(None) => {}
            Err(error) => {
                // Nothing published: hand every path back to the canonical seam.
                tracing::error!(%error, "failed to refresh scout plan for a snapshot-verify publication");
                let mut refused = std::mem::take(&mut receipt.refused);
                refused.append(&mut receipt.removed);
                refused.append(&mut receipt.indexed);
                refused.append(&mut receipt.terminal);
                refused.append(&mut receipt.unchanged);
                return Some(SnapshotVerifyBatchReceipt {
                    refused,
                    superseded: receipt.superseded,
                    ..SnapshotVerifyBatchReceipt::default()
                });
            }
        }
        let scout_plan = self.scout_plan.load_full();
        self.recompute_freshness_locked(&live, scout_plan.as_deref());
        if content_changed {
            self.swap_and_publish(live);
            let published = self.published_generation();
            let mut snapshots = self.pre_update_snapshots.lock();
            for path in removed_paths.iter().chain(&evicted_rows) {
                snapshots.remove(path);
            }
            // This batch installs no pre-update copies. Changed or dropped
            // rows must not retain a snapshot from an earlier publication.
            for path in receipt.indexed.iter().chain(&receipt.refused) {
                let before = current.files.get(path).map(|file| file.as_ref());
                let after = published.live.files.get(path).map(|file| file.as_ref());
                if snapshots.contains_key(path) && impact_file_changed(before, after) {
                    snapshots.remove(path);
                }
            }
        } else {
            self.swap_and_publish_retaining_content(live);
        }
        Some(receipt)
    }

    /// Batch form of [`Self::scout_plan_with_entry_locked`] plus
    /// [`Self::scout_plan_without_path_locked`]: one clone and one refresh.
    fn scout_plan_with_batch_locked(
        &self,
        entries: Vec<crate::domain::ScoutedEntry>,
        removed_paths: &[String],
        live: &LiveIndex,
    ) -> anyhow::Result<Option<Arc<discovery::ScoutPlan>>> {
        self.forget_readable_unreadable_counts_locked(live);
        let Some(current) = self.scout_plan.load_full() else {
            return Ok(None);
        };
        let mut plan = (*current).clone();
        let before = plan.entries.len();
        let removed: std::collections::HashSet<&str> =
            removed_paths.iter().map(String::as_str).collect();
        plan.entries.retain(|entry| {
            entry
                .path
                .normalized_utf8
                .as_deref()
                .is_none_or(|path| !removed.contains(path))
        });
        let mut changed = plan.entries.len() != before;
        let mut positions: HashMap<crate::domain::CatalogPath, usize> = plan
            .entries
            .iter()
            .enumerate()
            .map(|(position, entry)| (entry.path.clone(), position))
            .collect();
        for entry in entries {
            match positions.get(&entry.path) {
                Some(&position) if same_scouted_file(&plan.entries[position], &entry) => {}
                Some(&position) => {
                    plan.entries[position] = entry;
                    changed = true;
                }
                None => {
                    positions.insert(entry.path.clone(), plan.entries.len());
                    plan.entries.push(entry);
                    changed = true;
                }
            }
        }
        discovery::refresh_scout_plan(&mut plan)?;
        if manifest_requires_degraded_coverage(live, &self.settled_unreadable_paths()) {
            plan.coverage = crate::domain::CoverageStatus::Degraded;
        }
        if !changed && plan.coverage == current.coverage {
            return Ok(None);
        }
        Ok(Some(Arc::new(plan)))
    }

    pub fn mark_snapshot_verify_completed_at_fence(
        &self,
        expected: PublicationFence,
        mismatched_paths: Vec<String>,
    ) -> bool {
        let _wg = self.write_mutex.lock();
        if self.publication_fence() != expected {
            self.note_rejected_stale_mutation();
            return false;
        }
        let mut live = (*self.live.load_full()).clone();
        live.mark_snapshot_verify_completed(mismatched_paths);
        let scout_plan = self.scout_plan.load_full();
        self.recompute_freshness_locked(&live, scout_plan.as_deref());
        self.swap_and_publish_retaining_content(live);
        true
    }

    /// Swap a new `LiveIndex` into the `ArcSwap` and publish derived state.
    ///
    /// Must be called while holding `write_mutex`.
    fn swap_and_publish(&self, live: LiveIndex) {
        self.swap_and_publish_with_content_change_and_hook(live, true, || {});
    }

    fn swap_and_publish_retaining_content(&self, live: LiveIndex) {
        self.swap_and_publish_with_content_change_and_hook(live, false, || {});
    }

    #[cfg(test)]
    fn swap_and_publish_with_hook<F>(&self, live: LiveIndex, after_live_swap: F)
    where
        F: FnOnce(),
    {
        self.swap_and_publish_with_content_change_and_hook(live, true, after_live_swap);
    }

    fn swap_and_publish_with_content_change_and_hook<F>(
        &self,
        live: LiveIndex,
        content_changed: bool,
        after_live_swap: F,
    ) where
        F: FnOnce(),
    {
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let published_state = Arc::new(PublishedIndexState::capture(generation, &live));
        let published_repo_outline = Arc::new(live.capture_repo_outline_view());
        let previous_source_set = self.published_source_set.load_full();
        let previous = previous_source_set.current_generation();
        let content_generation = if content_changed {
            previous.content_generation.saturating_add(1)
        } else {
            previous.content_generation
        };
        let freshness = self.freshness_status.load_full();
        let scout_plan = self.scout_plan.load_full();
        let root_lost = || {
            live.indexed_root
                .as_deref()
                .is_some_and(|root| std::fs::metadata(root).is_err())
        };
        let manifest = if !content_changed && self.root_outage().is_some() && root_lost() {
            // A capture would fail. The same content keeps its last identity.
            previous.manifest.clone()
        } else {
            capture_published_manifest(&live, scout_plan.as_deref())
        };
        let temporal = self.git_temporal.load_full();
        let history_coverage = capture_history_coverage(&live, &temporal.state);
        let source = manifest
            .as_ref()
            .map(|manifest| Arc::new(manifest.source.clone()));
        let source_version = manifest
            .as_ref()
            .map(|manifest| Arc::new(manifest.source_version.clone()));
        let code_signals = if Arc::ptr_eq(&temporal, &previous.code_signals.temporal) {
            Arc::clone(&previous.code_signals)
        } else {
            Arc::new(CodeSignalsSnapshot {
                state: temporal.state.clone(),
                temporal,
                computed_for_content_generation: content_generation,
                computed_for_source_version: source_version.as_deref().cloned().unwrap_or(
                    SourceVersion {
                        branch: None,
                        commit: None,
                        working_tree: WorkingTreeState::Unknown,
                    },
                ),
                coverage: history_coverage,
            })
        };
        // The first content publish out of an empty bootstrap is the cold
        // session-open (and local cold-start) path. The knowledge bridge is the
        // multi-second stage after `build_reload_data`; code-tool Ready does
        // not read it. The flag is consumed only on that transition, so a later
        // edit or reload still builds its bridge inline and knowledge does not
        // flip back to loading on every save. No `Arc` (a stack test handle)
        // falls back to the inline build.
        let leaving_bootstrap = content_changed
            && previous.live.load_source() == IndexLoadSource::EmptyBootstrap
            && !live.is_empty
            && self.defer_cold_knowledge.swap(false, Ordering::AcqRel);
        let deferred_owner = if leaving_bootstrap && source.is_some() {
            self.self_weak.get().and_then(Weak::upgrade)
        } else {
            None
        };
        // The bridge is a pure function of (live content, source identity,
        // content_generation) — `repeated_equal_generations_produce_identical_
        // order_and_ids` pins exactly that determinism. On a retaining-content
        // publish none of those three move, so rebuilding every card reproduces
        // the value already held.
        //
        // A Loading placeholder is the exception: it is not that pure result.
        // Cloning it here is deliberate. Rebuilding would put the multi-second
        // bridge back on verify and freshness, which gate Ready. The deferred
        // filler replaces the placeholder when it finishes.
        //
        // Worth doing rather than filing as micro-optimization: publication is
        // the dominant cost on BOTH the cold and warm paths, and the bridge is
        // ~56% of publication (~5.5k cards on this repo). Every
        // retaining-content publish — git temporal's two per startup, each
        // freshness transition — was paying that in full for a result equal to
        // the one it replaced.
        //
        // Same discipline as `code_signals` above, which already reuses its
        // snapshot when its input is unchanged; the source-identity equality is
        // belt-and-braces, since a content-preserving publish should not move
        // the source either.
        //
        // A content publish that only edits code files, each defining every
        // referenced name as often as before, carries the previous bridge
        // with its anchors restamped to the new content generation. A changed
        // code file holding any bridge anchor, as a link's exact resolution or
        // as a kept sample of an ambiguous selector, also has those anchors
        // recomputed (the partial update). `carry_knowledge_bridge` proves the
        // result equals a full build, which costs ~1.2 GB of allocation and
        // ~1.8 s on this repository (issue #876).
        // One comparison against the replaced generation serves both carries,
        // and only a carry reads it: a deferred or re-bound publication skips it.
        let same_source = source.is_some() && previous.source == source;
        let code_only = (deferred_owner.is_none() && same_source)
            .then(|| code_only_changes(&previous.live, &live))
            .flatten();
        let mut bridge_carried = false;
        let bridge = if deferred_owner.is_some() {
            Arc::new(KnowledgeBridge::loading())
        } else {
            match source.as_deref() {
                Some(_) if !content_changed && same_source => {
                    bridge_carried = true;
                    Arc::clone(&previous.bridge)
                }
                Some(source) => {
                    let carried = same_source
                        .then(|| {
                            carry_knowledge_bridge(
                                &previous.live,
                                &previous.bridge,
                                &live,
                                code_only.as_deref(),
                                content_generation,
                            )
                        })
                        .flatten();
                    bridge_carried = carried.is_some();
                    Arc::new(carried.unwrap_or_else(|| {
                        build_knowledge_bridge(
                            &live,
                            source,
                            content_generation,
                            &BridgeLimits::default(),
                        )
                    }))
                }
                None => Arc::new(KnowledgeBridge::default()),
            }
        };
        let authority = if deferred_owner.is_some() {
            Arc::new(KnowledgeAuthorityView::loading(content_generation))
        } else if let Some(carried) = bridge_carried
            .then(|| {
                carried_authority(
                    &previous,
                    code_only.is_some(),
                    &bridge,
                    source_version.as_deref(),
                    &code_signals,
                    manifest.as_deref(),
                    content_generation,
                )
            })
            .flatten()
        {
            carried
        } else {
            build_published_authority(
                &live,
                source.as_deref(),
                source_version.as_deref(),
                content_generation,
                &bridge,
                &code_signals,
                manifest.as_deref(),
            )
        };
        let live = Arc::new(live);
        let published_generation = Arc::new(PublishedGeneration {
            publication_generation: generation,
            content_generation,
            project_generation: self.project_generation.load(Ordering::Acquire),
            source: source.clone(),
            source_version,
            freshness,
            scout_plan,
            manifest,
            code_signals,
            bridge,
            authority,
            live: Arc::clone(&live),
            health: Arc::clone(&published_state),
            outline: Arc::clone(&published_repo_outline),
            memory_counts: std::sync::OnceLock::new(),
            code_mode_withheld: std::sync::OnceLock::new(),
        });
        let current_source_id = source
            .as_ref()
            .map(|source| source.source_id.clone())
            .unwrap_or_else(unbound_source_id);
        let published_source_set = Arc::new(
            previous_source_set.next_after_current_publish(current_source_id, published_generation),
        );
        self.live.store(live);
        after_live_swap();
        self.published_state.store(published_state);
        {
            let mut paths = self.impact_path_versions.lock();
            #[cfg(test)]
            run_test_impact_publish_gate(self, ImpactPublishPoint::BeforeSettle);
            // Tickets before this cut observe the publication being replaced.
            self.settle_pending_impact_paths(&mut paths, &previous);
            #[cfg(test)]
            run_test_impact_publish_gate(self, ImpactPublishPoint::AfterSettle);
            let current = published_source_set.current_generation();
            paths.versions.retain(|path, version| {
                let Some(version) = version.upgrade() else {
                    return false;
                };
                let before = previous.live.files.get(path).map(|file| file.as_ref());
                let after = current.live.files.get(path).map(|file| file.as_ref());
                if previous.project_generation != current.project_generation
                    || impact_file_changed(before, after)
                {
                    version.fetch_add(1, Ordering::Release);
                }
                true
            });
            self.published_source_set.store(published_source_set);
        }
        self.publications.send_replace(generation);
        if let Some(owner) = deferred_owner {
            info!("publication/knowledge bridge deferred on cold publish (loading)");
            spawn_deferred_knowledge_publication_inner(&owner, true);
        }
    }

    /// Lock-free read of the git temporal index.
    pub fn git_temporal(&self) -> Arc<super::git_temporal::GitTemporalIndex> {
        Arc::clone(&self.published_generation().code_signals.temporal)
    }

    /// Take (consume) the pre-update snapshot for a file, if any.
    ///
    /// Used by `analyze_file_impact` to get the file bytes and symbols from
    /// *before* the last `update_file` call — prevents the watcher race where
    /// the index is already updated to the post-edit state before the hook fires.
    pub fn take_pre_update_snapshot(&self, path: &str) -> Option<PreUpdateSnapshot> {
        let _wg = self.write_mutex.lock();
        self.pre_update_snapshots
            .lock()
            .remove(path)
            .map(|stored| stored.snapshot)
    }

    /// Take a pre-update snapshot only while `expected_gen` is still the
    /// active project generation.
    ///
    /// The generation check and removal share the index writer lock with
    /// reload publication, so a stale sidecar request cannot consume a
    /// snapshot produced by the replacement project.
    pub fn take_pre_update_snapshot_at_generation(
        &self,
        path: &str,
        expected_gen: u64,
    ) -> Option<PreUpdateSnapshot> {
        let _wg = self.write_mutex.lock();
        let current_gen = self.project_generation.load(Ordering::Acquire);
        if current_gen != expected_gen {
            self.rejected_stale_mutations
                .fetch_add(1, Ordering::Relaxed);
            tracing::trace!(
                path,
                expected_gen,
                current_gen,
                "rejecting stale pre-update snapshot take"
            );
            return None;
        }
        self.pre_update_snapshots
            .lock()
            .remove(path)
            .map(|stored| stored.snapshot)
    }

    /// Clone a pre-update snapshot without consuming it, together with the
    /// exact publication that owns the slot. The caller can later consume only
    /// that same slot after its operation succeeds; a newer watcher publication
    /// remains untouched.
    pub(crate) fn peek_pre_update_snapshot_at_generation(
        &self,
        path: &str,
        expected_gen: u64,
    ) -> Option<(PreUpdateSnapshot, PublicationFence)> {
        let _wg = self.write_mutex.lock();
        let current_gen = self.project_generation.load(Ordering::Acquire);
        if current_gen != expected_gen {
            self.rejected_stale_mutations
                .fetch_add(1, Ordering::Relaxed);
            tracing::trace!(
                path,
                expected_gen,
                current_gen,
                "rejecting stale pre-update snapshot peek"
            );
            return None;
        }
        self.pre_update_snapshots
            .lock()
            .get(path)
            .map(|stored| (stored.snapshot.clone(), stored.replacement))
    }

    /// Consume the pre-state only when it belongs to the exact replacement
    /// publication owned by this request. A later same-project watcher update
    /// replaces the slot with a different fence and remains untouched.
    pub(crate) fn take_pre_update_snapshot_for_publication_at_generation(
        &self,
        path: &str,
        expected_gen: u64,
        replacement: PublicationFence,
    ) -> Option<PreUpdateSnapshot> {
        let _wg = self.write_mutex.lock();
        let current_gen = self.project_generation.load(Ordering::Acquire);
        if current_gen != expected_gen {
            self.rejected_stale_mutations
                .fetch_add(1, Ordering::Relaxed);
            tracing::trace!(
                path,
                expected_gen,
                current_gen,
                "rejecting stale publication-bound pre-update snapshot take"
            );
            return None;
        }
        self.take_pre_update_snapshot_for_replacement(path, replacement)
    }

    /// Nonblocking form for request handlers that have already rendered from a
    /// clone. A busy writer, stale project, missing slot, or replacement fence
    /// mismatch leaves the stored snapshot untouched.
    pub(crate) fn try_take_pre_update_snapshot_for_publication_at_generation(
        &self,
        path: &str,
        expected_gen: u64,
        replacement: PublicationFence,
    ) -> PreUpdateCommit {
        let Some(_wg) = self.write_mutex.try_lock() else {
            return PreUpdateCommit::WriterBusy;
        };
        if self.project_generation.load(Ordering::Acquire) != expected_gen {
            return PreUpdateCommit::ProjectMoved;
        }
        let mut snapshots = self.pre_update_snapshots.lock();
        match snapshots.get(path) {
            None => PreUpdateCommit::Missing,
            Some(stored) if stored.replacement != replacement => PreUpdateCommit::Superseded,
            Some(_) => {
                snapshots.remove(path);
                PreUpdateCommit::Taken
            }
        }
    }

    fn take_pre_update_snapshot_for_replacement(
        &self,
        path: &str,
        replacement: PublicationFence,
    ) -> Option<PreUpdateSnapshot> {
        let mut snapshots = self.pre_update_snapshots.lock();
        if snapshots
            .get(path)
            .is_none_or(|stored| stored.replacement != replacement)
        {
            return None;
        }
        snapshots.remove(path).map(|stored| stored.snapshot)
    }

    /// Backward-compatible accessor for callers that only need the symbol half.
    pub fn take_pre_update_symbols(&self, path: &str) -> Option<Vec<PreUpdateSymbol>> {
        self.take_pre_update_snapshot(path)
            .map(|snapshot| snapshot.symbols)
    }

    /// Atomically replace the git temporal index with a new version.
    pub fn update_git_temporal(&self, index: super::git_temporal::GitTemporalIndex) {
        let _wg = self.write_mutex.lock();
        self.git_temporal.store(Arc::new(index));
        let live = (*self.live.load_full()).clone();
        self.swap_and_publish_retaining_content(live);
    }

    pub fn update_git_temporal_at_fence(
        &self,
        index: super::git_temporal::GitTemporalIndex,
        fence: &GitTemporalPublicationFence,
    ) -> bool {
        let _wg = self.write_mutex.lock();
        let live = self.live.load_full();
        let scout_plan = self.scout_plan.load_full();
        let candidate = capture_published_manifest(&live, scout_plan.as_deref());
        let candidate_source = candidate.as_ref().map(|manifest| &manifest.source);
        let candidate_version = candidate.as_ref().map(|manifest| &manifest.source_version);
        let published = self.published_generation();
        let current_gen = self.project_generation.load(Ordering::Acquire);
        let matches = current_gen == fence.project_generation
            && published.content_generation == fence.content_generation
            && candidate_source == fence.source.as_ref()
            && candidate_version == fence.source_version.as_ref();
        if !matches {
            self.rejected_stale_mutations
                .fetch_add(1, Ordering::Relaxed);
            if candidate.is_some()
                && (candidate_source != published.source.as_deref()
                    || candidate_version != published.source_version.as_deref())
            {
                self.swap_and_publish_retaining_content((*live).clone());
            }
            tracing::trace!(
                expected_project_generation = fence.project_generation,
                current_gen,
                expected_content_generation = fence.content_generation,
                current_content_generation = published.content_generation,
                "rejecting stale git temporal publication"
            );
            return false;
        }

        self.git_temporal.store(Arc::new(index));
        self.swap_and_publish_retaining_content((*live).clone());
        true
    }

    /// Set the empty-index reason on the live LiveIndex. Used by the startup
    /// LocalEmpty branch so `health` can surface why the index is empty.
    pub fn set_local_empty_reason(&self, reason: Option<String>) {
        let _wg = self.write_mutex.lock();
        let mut live = (*self.live.load_full()).clone();
        live.local_empty_reason = Arc::new(parking_lot::RwLock::new(reason));
        self.swap_and_publish_retaining_content(live);
    }

    /// Mark an empty bootstrap placeholder as having a load on the way, so it
    /// reports `Loading` until that load publishes. Left alone it reports
    /// `Empty`, whose guard sends the agent to `index_folder` and so to a
    /// second full reload racing the first.
    pub(crate) fn mark_bootstrap_loading(&self) {
        let _wg = self.write_mutex.lock();
        self.reload_progress.reset();
        let mut live = (*self.live.load_full()).clone();
        live.is_empty = false;
        self.swap_and_publish_retaining_content(live);
    }
}

impl<'a> Deref for SharedIndexWriteGuard<'a> {
    type Target = LiveIndex;

    fn deref(&self) -> &Self::Target {
        self.index
            .as_ref()
            .expect("SharedIndexWriteGuard used after drop")
    }
}

impl DerefMut for SharedIndexWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.dirty = true;
        self.index
            .as_mut()
            .expect("SharedIndexWriteGuard used after drop")
    }
}

impl Drop for SharedIndexWriteGuard<'_> {
    fn drop(&mut self) {
        if self.dirty
            && let Some(live) = self.index.take()
        {
            self.handle.swap_and_publish(live);
            // A generic mutable guard can alter any number of paths, so an
            // existing path-scoped snapshot can no longer be tied to the
            // publication that owns its replacement. Exact reconstruction is
            // impossible here; discard the side table rather than let a later
            // impact request consume an old-lifetime baseline.
            self.handle.pre_update_snapshots.lock().clear();
        }
    }
}

/// Test-only interleave hook for the Feature 020 T014 root/generation split
/// oracle.
///
/// Installed by the watcher oracle to observe the reload window that
/// [`SharedIndexHandle::reload_for_binding_with_exclusions`] opens between
/// advancing `project_generation` and publishing the new live root. It fires
/// INSIDE the write lock, strictly AFTER the generation advance and strictly
/// BEFORE the root publication, so an observer sees the new generation paired
/// with the old root deterministically (no sleep, no extra thread). It is
/// compiled out of release builds.
#[cfg(test)]
mod reload_mid_commit {
    use std::cell::RefCell;

    type Hook = Box<dyn Fn()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// RAII guard that uninstalls the hook on drop so tests cannot leak it
    /// across the thread-local into a sibling test on the same thread.
    pub(crate) struct MidCommitGuard;

    impl Drop for MidCommitGuard {
        fn drop(&mut self) {
            HOOK.with(|h| *h.borrow_mut() = None);
        }
    }

    /// Install a callback fired at the next reload mid-commit point.
    ///
    /// The hook is consumed on first fire (see [`fire`]), so a later reload on
    /// the same thread does not re-trigger it: exactly one observation lands in
    /// the window.
    pub(crate) fn install(hook: impl Fn() + 'static) -> MidCommitGuard {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
        MidCommitGuard
    }

    /// Fire the installed hook if one is present, consuming it first so a
    /// re-entrant reload does not fire it again.
    pub(crate) fn fire() {
        let hook = HOOK.with(|h| h.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }
}

// Gated on `server` as well as `test`: the only consumer is the watcher oracle
// in `src/watcher/mod.rs::tests`, and `watcher` is itself `#[cfg(feature =
// "server")]`. Under `--no-default-features --features embed` the lib tests
// still compile, so a bare `#[cfg(test)]` here is an unused import and the
// embed build denies warnings.
#[cfg(all(test, feature = "server"))]
pub(crate) use reload_mid_commit::install as install_reload_mid_commit_hook;

/// Test-only interleave hook for the P1-04 outside-lock reload window oracle.
///
/// Installed to observe the reload window that
/// [`SharedIndexHandle::reload_for_binding_with_exclusions`] opens between
/// building the replacement via [`LiveIndex::from_reload_data`] and acquiring
/// the write lock for publication. It fires OUTSIDE the write lock, strictly
/// AFTER the candidate is materialized and strictly BEFORE the lock, so a
/// mutation admitted onto the live index at this seam is deterministic (no
/// sleep, no extra thread). It is compiled out of release builds.
#[cfg(test)]
mod reload_outside_lock {
    use std::cell::RefCell;

    type Hook = Box<dyn Fn()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// RAII guard that uninstalls the hook on drop so tests cannot leak it
    /// across the thread-local into a sibling test on the same thread.
    pub(crate) struct OutsideLockGuard;

    impl Drop for OutsideLockGuard {
        fn drop(&mut self) {
            HOOK.with(|h| *h.borrow_mut() = None);
        }
    }

    /// Install a callback fired at the next reload outside-lock point.
    ///
    /// The hook is consumed on first fire (see [`fire`]), so a later reload on
    /// the same thread does not re-trigger it: exactly one observation lands in
    /// the window.
    pub(crate) fn install(hook: impl Fn() + 'static) -> OutsideLockGuard {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
        OutsideLockGuard
    }

    /// Fire the installed hook if one is present, consuming it first so a
    /// re-entrant reload does not fire it again.
    pub(crate) fn fire() {
        let hook = HOOK.with(|h| h.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// Thread-safe shared handle to the index.
pub type SharedIndex = Arc<SharedIndexHandle>;

/// SF-STRESS-010: per-category cap on the quarantine path lists published across
/// the daemon-proxy boundary. Raised from the previous hard `10` so the full
/// list is retrievable via the `health` `quarantine_limit` paging parameter in
/// daemon mode (production default). The `*_count` fields stay uncapped, so the
/// rendered `total`/`omitted` remain truthful even if a list reaches this cap.
/// Kept in sync with [`crate::protocol::format::PARSE_QUARANTINE_MAX_LIMIT`].
const PUBLISHED_QUARANTINE_LIST_CAP: usize = 1000;

impl PublishedIndexState {
    fn capture(generation: u64, index: &LiveIndex) -> Self {
        let (status, degraded_summary) = match index.index_state() {
            IndexState::Empty => (PublishedIndexStatus::Empty, None),
            IndexState::Loading => (PublishedIndexStatus::Loading, None),
            IndexState::Ready => (PublishedIndexStatus::Ready, None),
            IndexState::CircuitBreakerTripped { summary } => {
                (PublishedIndexStatus::Degraded, Some(summary))
            }
        };
        let stats = index.health_stats();
        Self {
            generation,
            status,
            degraded_summary,
            file_count: stats.file_count,
            parsed_count: stats.parsed_count,
            partial_parse_count: stats.partial_parse_count,
            unexpected_partial_parse_count: stats.unexpected_partial_parse_count,
            expected_vendor_partial_parse_count: stats.expected_vendor_partial_parse_count,
            expected_generated_partial_parse_count: stats.expected_generated_partial_parse_count,
            expected_test_fixture_partial_parse_count: stats
                .expected_test_fixture_partial_parse_count,
            expected_template_dsl_partial_parse_count: stats
                .expected_template_dsl_partial_parse_count,
            expected_framework_partial_parse_count: stats.expected_framework_partial_parse_count,
            expected_language_partial_parse_count: stats.expected_language_partial_parse_count,
            failed_count: stats.failed_count,
            // SF-STRESS-010: publish up to PUBLISHED_QUARANTINE_LIST_CAP entries
            // per category (was 10) so the daemon-proxy boundary no longer
            // destroys the lists before the formatter can page them. The `*_count`
            // fields above stay UNCAPPED (true totals), so showing/omitted stay
            // honest even when a list hits the publish cap.
            partial_parse_files: stats
                .partial_parse_files
                .into_iter()
                .take(PUBLISHED_QUARANTINE_LIST_CAP)
                .collect(),
            unexpected_partial_parse_files: stats
                .unexpected_partial_parse_files
                .into_iter()
                .take(PUBLISHED_QUARANTINE_LIST_CAP)
                .collect(),
            expected_vendor_partial_parse_files: stats
                .expected_vendor_partial_parse_files
                .into_iter()
                .take(PUBLISHED_QUARANTINE_LIST_CAP)
                .collect(),
            expected_generated_partial_parse_files: stats
                .expected_generated_partial_parse_files
                .into_iter()
                .take(PUBLISHED_QUARANTINE_LIST_CAP)
                .collect(),
            expected_test_fixture_partial_parse_files: stats
                .expected_test_fixture_partial_parse_files
                .into_iter()
                .take(PUBLISHED_QUARANTINE_LIST_CAP)
                .collect(),
            expected_template_dsl_partial_parse_files: stats
                .expected_template_dsl_partial_parse_files
                .into_iter()
                .take(PUBLISHED_QUARANTINE_LIST_CAP)
                .collect(),
            expected_framework_partial_parse_files: stats
                .expected_framework_partial_parse_files
                .into_iter()
                .take(PUBLISHED_QUARANTINE_LIST_CAP)
                .collect(),
            expected_language_partial_parse_files: stats
                .expected_language_partial_parse_files
                .into_iter()
                .take(PUBLISHED_QUARANTINE_LIST_CAP)
                .collect(),
            failed_files: stats
                .failed_files
                .into_iter()
                .take(PUBLISHED_QUARANTINE_LIST_CAP)
                .collect(),
            symbol_count: stats.symbol_count,
            loaded_at_system: index.loaded_at_system,
            load_duration: stats.load_duration,
            load_source: index.load_source,
            snapshot_verify_state: index.snapshot_verify_state.clone(),
            is_empty: index.is_empty,
            tier_counts: stats.tier_counts,
            local_empty_reason: stats.local_empty_reason,
            untracked_indexed: stats.untracked_indexed,
            indexed_root: index.indexed_root.clone(),
        }
    }

    pub fn status_label(&self) -> &'static str {
        match self.status {
            PublishedIndexStatus::Empty => "Empty",
            PublishedIndexStatus::Loading => "Loading",
            PublishedIndexStatus::Ready => "Ready",
            PublishedIndexStatus::Degraded => "Degraded",
        }
    }
}

/// Ends the watcher reconcile sweep begun by
/// [`SharedIndexHandle::begin_reconcile_sweep`].
pub(crate) struct ReconcileSweepGuard<'a> {
    handle: &'a SharedIndexHandle,
}

impl Drop for ReconcileSweepGuard<'_> {
    fn drop(&mut self) {
        self.handle
            .active_reconcile_sweep
            .store(0, Ordering::Release);
    }
}

/// SF-DOG-04: the one headline trust state, derived from readiness and
/// freshness together. Health, the hook sidecar gate and the search envelope
/// all read it, so no surface can call an index Ready while its freshness is
/// degraded without saying it may be stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrustHeadline {
    /// Ready and current.
    Ready,
    /// Ready, but some files were unobserved or a sweep is pending: answers
    /// are served with a staleness note.
    ReadyStale,
    /// Ready, but the view is still being verified against disk.
    Verifying,
    /// Ready, but freshness is degraded for a reason that stops serving
    /// (watcher unavailable, failed verification, capacity, ...).
    Stale,
    /// The index itself is degraded (circuit breaker).
    Degraded,
    Loading,
    Empty,
}

impl TrustHeadline {
    /// The headline of one published generation: readiness and freshness from
    /// the same capture.
    pub(crate) fn of(published: &PublishedGeneration) -> Self {
        Self::derive(&published.health.status, published.freshness.as_ref())
    }

    pub(crate) fn derive(
        status: &PublishedIndexStatus,
        freshness: &crate::domain::FreshnessStatus,
    ) -> Self {
        use crate::domain::{FreshnessReason, FreshnessStatus};
        match status {
            PublishedIndexStatus::Empty => Self::Empty,
            PublishedIndexStatus::Loading => Self::Loading,
            PublishedIndexStatus::Degraded => Self::Degraded,
            PublishedIndexStatus::Ready => match freshness {
                FreshnessStatus::Current => Self::Ready,
                FreshnessStatus::Verifying => Self::Verifying,
                FreshnessStatus::Degraded { reason_codes, .. }
                    if !reason_codes.is_empty()
                        && reason_codes.iter().all(|reason| {
                            matches!(
                                reason,
                                FreshnessReason::ObservationFailed
                                    | FreshnessReason::ReconciliationPending
                            )
                        }) =>
                {
                    Self::ReadyStale
                }
                FreshnessStatus::Degraded { .. } => Self::Stale,
            },
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::ReadyStale => "Ready (stale)",
            Self::Verifying => "Ready (verifying)",
            Self::Stale => "Ready (stale, not served to hooks)",
            Self::Degraded => "Degraded",
            Self::Loading => "Loading",
            Self::Empty => "Empty",
        }
    }

    /// Hooks and queries may be answered from this state.
    pub(crate) fn serves_queries(self) -> bool {
        matches!(self, Self::Ready | Self::ReadyStale)
    }
}
/// Secondary indices derived from a single `files` map snapshot.
/// Invariant: these indices are one coherent snapshot derived from exactly
/// the `files` map they are paired with. Grouping them enforces this.
pub(crate) struct DerivedIndices {
    pub trigram_index: super::trigram::TrigramIndex,
    pub reverse_index: HashMap<String, Vec<ReferenceLocation>>,
    pub callable_values: super::callable_values::CallableValueIndex,
    pub files_by_basename: HashMap<String, Vec<String>>,
    pub files_by_dir_component: HashMap<String, Vec<String>>,
}

impl DerivedIndices {
    fn build_from_files_cancellable(
        files: &HashMap<String, Arc<IndexedFile>>,
        cancel: Option<&AtomicBool>,
    ) -> anyhow::Result<Self> {
        check_reload_cancelled(cancel)?;
        let trigram_phase = Instant::now();
        let trigram_index = super::trigram::TrigramIndex::build_from_files(files);
        let trigram_elapsed = trigram_phase.elapsed();
        check_reload_cancelled(cancel)?;
        pause_between_derived_stages(cancel)?;
        let rest_phase = Instant::now();
        let reverse_index = build_reverse_index_from_files(files);
        let callable_values = super::callable_values::build_callable_values(files, cancel);
        check_reload_cancelled(cancel)?;
        let (files_by_basename, files_by_dir_component) = build_path_indices_from_files(files);
        info!(
            "derived/trigram in {:?}; reverse+paths in {:?}",
            trigram_elapsed,
            rest_phase.elapsed()
        );
        check_reload_cancelled(cancel)?;
        Ok(Self {
            trigram_index,
            reverse_index,
            callable_values,
            files_by_basename,
            files_by_dir_component,
        })
    }
}

/// Pre-computed reload data built outside any lock.
///
/// Contains everything needed to swap into a `LiveIndex` under the write lock.
/// All derived indices are pre-built so that `apply_reload_data` is pure field
/// assignment (microseconds, not milliseconds).
///
/// # Failure boundaries
///
/// `build_reload_data()` is all-or-nothing and side-effect-free with respect to
/// the live index state. Only `apply_reload_data()` mutates the live state, and
/// it cannot fail — it's pure assignment.
pub(crate) struct ReloadData {
    pub files: HashMap<String, Arc<IndexedFile>>,
    pub scout_plan: Arc<discovery::ScoutPlan>,
    pub manifest_entries: Vec<CatalogEntry>,
    pub cb_state: CircuitBreakerState,
    pub load_duration: Duration,
    pub gitignore: Option<Arc<discovery::IndexIgnore>>,
    pub derived: DerivedIndices,
    pub coupling_store: Option<Arc<super::coupling::CouplingStore>>,
    /// Normalized root this reload was built from. Carried through so
    /// `apply_reload_data` can record it on the live index (root-mismatch
    /// invalidation in `ensure_local_index`).
    pub indexed_root: PathBuf,
    /// Secret-dismissal state the verdicts were classified under; recorded
    /// as held only once this data is installed.
    pub dismissals: crate::knowledge::secret_dismissals::HeldDismissals,
}

/// Build a reverse index from a file map (standalone, no `&self` needed).
pub(crate) fn build_reverse_index_from_files(
    files: &HashMap<String, Arc<IndexedFile>>,
) -> HashMap<String, Vec<ReferenceLocation>> {
    let mut idx: HashMap<String, Vec<ReferenceLocation>> = HashMap::new();
    for (file_path, indexed_file) in files {
        for (reference_idx, reference) in indexed_file.references.iter().enumerate() {
            idx.entry(reference.name.clone())
                .or_default()
                .push(ReferenceLocation {
                    file_path: file_path.clone(),
                    reference_idx: reference_idx as u32,
                });
        }
    }
    idx
}

/// Build path indices (basename + dir component) from a file map.
pub(crate) fn build_path_indices_from_files(
    files: &HashMap<String, Arc<IndexedFile>>,
) -> (HashMap<String, Vec<String>>, HashMap<String, Vec<String>>) {
    let mut by_basename: HashMap<String, Vec<String>> = HashMap::new();
    let mut by_dir_component: HashMap<String, Vec<String>> = HashMap::new();
    for path in files.keys() {
        if let Some(basename) = basename_key(path) {
            insert_sorted_unique(by_basename.entry(basename).or_default(), path);
        }
        for component in dir_component_keys(path) {
            insert_sorted_unique(by_dir_component.entry(component).or_default(), path);
        }
    }
    (by_basename, by_dir_component)
}

/// Outcome of running admission and parsing for one discovered file.
#[allow(clippy::large_enum_variant)]
enum AdmissionOutcome {
    Parsed(String, IndexedFile, crate::domain::IndexTargets),
    Terminal {
        path: String,
        disposition: crate::domain::FileDisposition,
    },
}

pub(super) fn scouted_catalog_path(path: &crate::domain::CatalogPath) -> &str {
    path.normalized_utf8
        .as_deref()
        .unwrap_or(path.public_id.as_str())
}

fn scouted_entry_path(entry: &crate::domain::ScoutedEntry) -> &str {
    scouted_catalog_path(&entry.path)
}

/// Sweeps a path must stay `Unreadable` before it stops holding coverage
/// degraded (SF-ADOPT-01). ponytail: fixed constant; the owner left N open.
pub(crate) const UNREADABLE_SETTLE_SWEEPS: u32 = 3;

fn same_scouted_file(
    held: &crate::domain::ScoutedEntry,
    seen: &crate::domain::ScoutedEntry,
) -> bool {
    let crate::domain::ScoutedEntry {
        path,
        absolute_path: _,
        stamp,
        language,
        classification,
        decision,
    } = held;
    *path == seen.path
        && *stamp == seen.stamp
        && *language == seen.language
        && *classification == seen.classification
        && *decision == seen.decision
}

/// `settled` holds `Unreadable` paths that survived
/// [`UNREADABLE_SETTLE_SWEEPS`] consecutive sweeps: they no longer degrade
/// coverage. Their freshness reason (`ObservationFailed`) is kept, so the
/// index still says it is not fully observed.
fn manifest_requires_degraded_coverage(
    live: &LiveIndex,
    settled: &HashSet<crate::domain::CatalogPath>,
) -> bool {
    live.manifest_entries
        .iter()
        .any(|entry| match entry.disposition {
            FileDisposition::Unreadable { .. } => !settled.contains(&entry.path),
            FileDisposition::UnstableDuringRead | FileDisposition::AbortedCircuitBreaker => true,
            _ => false,
        })
}

fn catalog_entry_from_scout(
    scouted: &crate::domain::ScoutedEntry,
    disposition: FileDisposition,
    content_hash: Option<String>,
) -> CatalogEntry {
    CatalogEntry {
        path: scouted.path.clone(),
        size: scouted.stamp.size,
        language: scouted.language,
        classification: scouted.classification,
        disposition,
        content_hash,
    }
}

fn manifest_entries_from_scout(
    scout_plan: &discovery::ScoutPlan,
    terminal_dispositions: Vec<(String, FileDisposition)>,
    files: &HashMap<String, Arc<IndexedFile>>,
) -> anyhow::Result<Vec<CatalogEntry>> {
    let mut dispositions: HashMap<String, FileDisposition> =
        terminal_dispositions.into_iter().collect();
    let mut entries = Vec::with_capacity(scout_plan.entries.len());

    for scouted in &scout_plan.entries {
        let path = scouted_entry_path(scouted);
        let disposition = dispositions.remove(path).ok_or_else(|| {
            anyhow::anyhow!("manifest disposition missing for scouted path {path}")
        })?;
        let content_hash = match &disposition {
            FileDisposition::Indexed { .. } => Some(
                files
                    .get(path)
                    .ok_or_else(|| anyhow::anyhow!("indexed manifest path missing content {path}"))?
                    .content_hash
                    .clone(),
            ),
            _ => None,
        };
        entries.push(catalog_entry_from_scout(scouted, disposition, content_hash));
    }

    if !dispositions.is_empty() {
        let mut unexpected: Vec<_> = dispositions.into_keys().collect();
        unexpected.sort();
        anyhow::bail!(
            "manifest dispositions without scout entries: {}",
            unexpected.join(", ")
        );
    }
    entries.sort_by_cached_key(|entry| {
        let path = entry
            .path
            .normalized_utf8
            .as_deref()
            .unwrap_or(entry.path.public_id.as_str());
        (path.to_lowercase(), path.to_string())
    });
    Ok(entries)
}

pub(super) fn compatibility_admission_decision(entry: &CatalogEntry) -> Option<AdmissionDecision> {
    let (tier, reason) = match &entry.disposition {
        FileDisposition::Indexed { .. } => return None,
        FileDisposition::MetadataOnly { reason } => (
            AdmissionTier::MetadataOnly,
            match reason {
                MetadataOnlyReason::Lockfile => SkipReason::DependencyLockfile,
                MetadataOnlyReason::Binary => SkipReason::BinaryContent,
                MetadataOnlyReason::OversizedData => SkipReason::SizeThreshold,
                MetadataOnlyReason::GeneratedOrVendor => {
                    let path = scouted_catalog_path(&entry.path);
                    let admission =
                        discovery::classify_admission(Path::new(path), entry.size, None);
                    if admission.reason == Some(SkipReason::DenylistedExtension) {
                        SkipReason::DenylistedExtension
                    } else if entry.classification.is_generated
                        || entry.classification.is_vendor
                        || Path::new(path).parent().is_some_and(|parent| {
                            parent.components().any(|component| {
                                discovery::is_generated_output_dir_name(
                                    &component.as_os_str().to_string_lossy(),
                                )
                            })
                        })
                    {
                        SkipReason::GeneratedOutput
                    } else {
                        // The canonical manifest deliberately collapses legacy
                        // generated/vendor/untracked admission reasons. A path
                        // with none of the generated/vendor signals can only be
                        // the opt-in untracked demotion.
                        SkipReason::Untracked
                    }
                }
                // Sensitive path and sensitive content collapse together ON
                // PURPOSE: which of the two applied is content-derived, and
                // that is exactly the bit the read-path refusal also refuses to
                // disclose. They no longer collapse into a LANGUAGE verdict —
                // withholding the reason is defensible, asserting a false one
                // is not, and a detector hit on valid TypeScript used to be
                // reported as "unsupported language".
                MetadataOnlyReason::SensitivePath { .. }
                | MetadataOnlyReason::SensitiveContent { .. } => SkipReason::PolicyWithheld,
                // An LFS pointer IS decided from bytes, so naming it is not a
                // "nothing was read" claim. What it discloses is only that the
                // first <1KiB match the PUBLIC LFS pointer grammar — a format
                // class, not file semantics — and the oid/size it carries stay
                // off this surface.
                MetadataOnlyReason::LfsPointer { .. } => SkipReason::LfsPointer,
                // These two are decided from the PATH alone, before any byte is
                // read, so naming them leaks nothing about contents and the old
                // collapse only misinformed.
                MetadataOnlyReason::UnsupportedPathEncoding
                | MetadataOnlyReason::PathMetadataTooLarge => SkipReason::UnsupportedPath,
                MetadataOnlyReason::UnsupportedTextEncoding => SkipReason::UnsupportedTextEncoding,
            },
        ),
        FileDisposition::HardSkip { reason } => (
            AdmissionTier::HardSkip,
            match reason {
                HardSkipReason::PerFileCeiling => SkipReason::SizeCeiling,
                HardSkipReason::ArtifactType => SkipReason::DenylistedExtension,
            },
        ),
        // An I/O failure, a file that changed mid-read, and an aborted scan are
        // all "we never got stable bytes" — they say NOTHING about the language.
        // Reporting them as `UnsupportedLanguage` was the same false diagnosis
        // this projection used to make about security demotions.
        FileDisposition::Unreadable { .. }
        | FileDisposition::UnstableDuringRead
        | FileDisposition::AbortedCircuitBreaker => {
            (AdmissionTier::MetadataOnly, SkipReason::Unreadable)
        }
    };
    Some(AdmissionDecision::skip(tier, reason))
}

fn disposition_from_admission(decision: AdmissionDecision) -> crate::domain::FileDisposition {
    match decision.tier {
        AdmissionTier::HardSkip => crate::domain::FileDisposition::HardSkip {
            reason: if matches!(decision.reason, Some(SkipReason::SizeCeiling)) {
                HardSkipReason::PerFileCeiling
            } else {
                HardSkipReason::ArtifactType
            },
        },
        AdmissionTier::MetadataOnly => crate::domain::FileDisposition::MetadataOnly {
            reason: match decision.reason {
                Some(SkipReason::DependencyLockfile) => MetadataOnlyReason::Lockfile,
                Some(SkipReason::BinaryContent) => MetadataOnlyReason::Binary,
                Some(SkipReason::SizeThreshold) => MetadataOnlyReason::OversizedData,
                Some(SkipReason::DenylistedExtension)
                | Some(SkipReason::GeneratedOutput)
                | Some(SkipReason::Untracked) => MetadataOnlyReason::GeneratedOrVendor,
                // A >100MB ceiling skip is a SIZE fact and already has a
                // correct home; it used to land in the text-encoding bucket and
                // resurface as "unsupported language".
                Some(SkipReason::SizeCeiling) => MetadataOnlyReason::OversizedData,
                // Display-only reasons. These are minted by the
                // disposition->reason mapping for REPORTING and are never
                // produced by the admission pipeline, so they cannot arrive
                // here; mapped defensively rather than panicking.
                //
                // The fallback is itself a false claim — routing `PolicyWithheld`
                // here would re-label a security demotion "undecodable text
                // encoding", the same class of lie this commit removes. It is
                // reachable only if a future caller feeds a display reason back
                // in, so assert in debug (tests catch it) and stay defensive in
                // release rather than panicking a live index load.
                Some(SkipReason::UnsupportedTextEncoding)
                | Some(SkipReason::PolicyWithheld)
                | Some(SkipReason::LfsPointer)
                | Some(SkipReason::UnsupportedPath)
                | Some(SkipReason::Unreadable) => {
                    debug_assert!(
                        !matches!(
                            decision.reason,
                            Some(SkipReason::PolicyWithheld)
                                | Some(SkipReason::LfsPointer)
                                | Some(SkipReason::UnsupportedPath)
                                | Some(SkipReason::Unreadable)
                        ),
                        "display-only SkipReason {:?} round-tripped into a \
                         MetadataOnlyReason; it would resurface as a false \
                         encoding verdict",
                        decision.reason
                    );
                    MetadataOnlyReason::UnsupportedTextEncoding
                }
                // `None` means the reason was NOT RECORDED. It is not evidence
                // of anything, so it keeps the neutral text-encoding bucket
                // rather than being promoted into a substantive claim.
                Some(SkipReason::UnsupportedLanguage) | None => {
                    MetadataOnlyReason::UnsupportedTextEncoding
                }
            },
        },
        AdmissionTier::Normal => crate::domain::FileDisposition::MetadataOnly {
            reason: MetadataOnlyReason::UnsupportedTextEncoding,
        },
    }
}

fn terminal_admission_outcome(
    entry: &discovery::DiscoveredEntry,
    _decision: AdmissionDecision,
    disposition: crate::domain::FileDisposition,
) -> AdmissionOutcome {
    AdmissionOutcome::Terminal {
        path: entry.relative_path.clone(),
        disposition,
    }
}

/// Parsed file map plus the skip records and circuit-breaker state produced by a
/// single admission + parse pass. Returned by [`admit_and_parse_entries`] so the
/// `load` and reload callers share one pipeline and differ only in how they wrap
/// the result.
pub(crate) struct AdmitParseResult {
    pub files: HashMap<String, Arc<IndexedFile>>,
    pub terminal_dispositions: Vec<(String, crate::domain::FileDisposition)>,
    pub coverage: crate::domain::CoverageStatus,
    pub cb_state: CircuitBreakerState,
    /// Secret-dismissal state the verdicts were classified under; recorded
    /// as held only by the caller that installs this result.
    pub dismissals: crate::knowledge::secret_dismissals::HeldDismissals,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CircuitBreakerScope {
    source: PathBuf,
    lane: crate::domain::IndexTargets,
    stage: String,
}

impl CircuitBreakerScope {
    fn new(source: PathBuf, lane: crate::domain::IndexTargets, stage: impl Into<String>) -> Self {
        Self {
            source,
            lane,
            stage: stage.into(),
        }
    }
}

struct ParseFoldResult {
    files: HashMap<String, Arc<IndexedFile>>,
    dispositions: Vec<(String, crate::domain::FileDisposition)>,
    coverage: crate::domain::CoverageStatus,
    cb_state: CircuitBreakerState,
}

fn fold_parse_results_for_scope(
    mut parse_results: Vec<(String, IndexedFile)>,
    cb_state: CircuitBreakerState,
    scope: CircuitBreakerScope,
) -> ParseFoldResult {
    parse_results.sort_by(|left, right| left.0.cmp(&right.0));

    let mut files = HashMap::with_capacity(parse_results.len());
    let mut dispositions = Vec::with_capacity(parse_results.len());
    let mut remaining = parse_results.into_iter();
    let mut cb_tripped = false;

    while let Some((path, indexed_file)) = remaining.next() {
        let parse_status = match &indexed_file.parse_status {
            ParseStatus::Parsed => crate::domain::index::ParseStatus::Parsed,
            ParseStatus::PartialParse { .. } => crate::domain::index::ParseStatus::PartialParse,
            ParseStatus::Failed { error } => {
                cb_state.record_failure(&path, error);
                crate::domain::index::ParseStatus::Failed
            }
        };
        if !matches!(indexed_file.parse_status, ParseStatus::Failed { .. }) {
            cb_state.record_success();
        }

        dispositions.push((
            path.clone(),
            crate::domain::FileDisposition::Indexed {
                targets: scope.lane,
                parse_status,
            },
        ));
        files.insert(path, Arc::new(indexed_file));

        if cb_state.should_abort() {
            error!("{}", cb_state.summary());
            cb_tripped = true;
            dispositions
                .extend(remaining.map(|(path, _)| {
                    (path, crate::domain::FileDisposition::AbortedCircuitBreaker)
                }));
            break;
        }
    }

    if cb_tripped {
        cb_state.tripped.store(true, Ordering::Relaxed);
    }

    ParseFoldResult {
        files,
        dispositions,
        coverage: if cb_tripped {
            crate::domain::CoverageStatus::Degraded
        } else {
            crate::domain::CoverageStatus::Complete
        },
        cb_state,
    }
}

#[derive(Clone)]
struct PlannedIngest {
    stamp: crate::domain::FileStamp,
    targets: crate::domain::IndexTargets,
}

struct LegacyExecutionProjection {
    entries: Vec<discovery::DiscoveredEntry>,
    ingest_plans: HashMap<String, PlannedIngest>,
    terminal_dispositions: Vec<(String, crate::domain::FileDisposition)>,
}

/// Project an authoritative metadata-first scout into the legacy execution
/// pipeline while retaining exactly one outcome slot for every scout entry.
/// Entries executable by the current code parser carry their immutable stamp
/// and targets into stable-read execution; every other scout decision is
/// represented immediately as a terminal manifest disposition.
fn project_scout_for_legacy_execution(plan: &discovery::ScoutPlan) -> LegacyExecutionProjection {
    let mut executable = Vec::new();
    let mut ingest_plans = HashMap::new();
    let mut terminal_dispositions = Vec::new();

    for entry in &plan.entries {
        let path = entry
            .path
            .normalized_utf8
            .clone()
            .unwrap_or_else(|| entry.path.public_id.clone());
        match &entry.decision {
            ScoutDecision::Ingest { targets } => {
                let Some(relative_path) = entry.path.normalized_utf8.clone() else {
                    terminal_dispositions.push((
                        path,
                        crate::domain::FileDisposition::MetadataOnly {
                            reason: MetadataOnlyReason::UnsupportedPathEncoding,
                        },
                    ));
                    continue;
                };
                let Some(absolute_path) = entry.absolute_path.clone() else {
                    terminal_dispositions.push((
                        path,
                        crate::domain::FileDisposition::Unreadable {
                            stage: crate::domain::AccessStage::Metadata,
                            kind: crate::domain::AccessErrorKind::Other,
                        },
                    ));
                    continue;
                };
                ingest_plans.insert(
                    relative_path.clone(),
                    PlannedIngest {
                        stamp: entry.stamp.clone(),
                        targets: *targets,
                    },
                );
                executable.push(discovery::DiscoveredEntry {
                    relative_os_path: PathBuf::from(&relative_path),
                    relative_path,
                    absolute_path,
                    file_size: entry.stamp.size,
                    language: entry.language,
                    classification: entry.classification,
                });
            }
            ScoutDecision::MetadataOnly { reason } => {
                terminal_dispositions.push((
                    path,
                    crate::domain::FileDisposition::MetadataOnly {
                        reason: reason.clone(),
                    },
                ));
            }
            ScoutDecision::HardSkip { reason } => {
                terminal_dispositions.push((
                    path,
                    crate::domain::FileDisposition::HardSkip { reason: *reason },
                ));
            }
            ScoutDecision::Unavailable { stage, kind } => {
                terminal_dispositions.push((
                    path,
                    crate::domain::FileDisposition::Unreadable {
                        stage: *stage,
                        kind: *kind,
                    },
                ));
            }
        }
    }

    terminal_dispositions.sort_by(|left, right| left.0.cmp(&right.0));
    LegacyExecutionProjection {
        entries: executable,
        ingest_plans,
        terminal_dispositions,
    }
}

/// Run the shared admission gate and parser over a set of discovered entries.
///
/// This is the SINGLE pipeline used by both [`LiveIndex::load`] (initial load)
/// and [`LiveIndex::build_reload_data`] (full reindex / `index_folder`), so both
/// paths classify every discovered file into Tier 1/2/3, retain one canonical
/// manifest disposition per path, and respect the in-flight byte governor
/// identically.
///
/// Pipeline shape (same as the original `load`):
///   * Phase 1 — size + basename classification (no I/O beyond the walk).
///   * Phase 2 — unknown-language files are read (binary-sniffed) and recorded as
///     metadata-only skips; they are never parsed.
///   * Phase 3 — recognized-language files are read (binary-sniffed); a content
///     sniff can still reclassify to Tier 2. SF-009 untracked demotion applies
///     here when `exclude_untracked_set` is `Some`.
///   * Parse — admitted candidates are parsed in parallel.
///   * Circuit breaker — files are folded into a map sequentially under a fresh
///     `CircuitBreakerState`, aborting if the failure ratio trips.
///
/// `exclude_untracked_set` carries the SF-009 opt-in semantics: `None` (the
/// default and the fail-open result for non-git trees) demotes nothing; `Some`
/// demotes recognized-extension files that are not git-tracked to Tier 2.
///
/// `generated_output_demotions` carries the F5 policy: discovered file paths
/// under UNTRACKED generated-output dirs (see
/// `discovery::untracked_generated_output_demotions`) are demoted to Tier 2
/// without reading their content. An empty set demotes nothing.
fn admit_and_parse_entries(
    entries: &[crate::discovery::DiscoveredEntry],
    ingest_plans: &HashMap<String, PlannedIngest>,
    exclude_untracked_set: &Option<std::collections::HashSet<String>>,
    generated_output_demotions: &std::collections::HashSet<String>,
    source_scope: PathBuf,
    cancel: Option<&AtomicBool>,
    progress: Option<&ReloadProgressSink>,
) -> anyhow::Result<AdmitParseResult> {
    use crate::discovery::classify_admission;

    check_reload_cancelled(cancel)?;
    let cancelled_during_parse = AtomicBool::new(false);
    let dismissals_before = crate::knowledge::secret_dismissals::observe_dismissals(&source_scope);

    // Transient bytes and staged resident bytes are governed independently.
    // The immutable scout plan fixes both the per-entry stamp and the maximum
    // staged content charge before any worker allocates.
    let inflight_budget = Arc::new(InflightByteBudget::from_env());
    let staged_ceiling = ingest_plans.values().fold(0_u64, |total, planned| {
        total.saturating_add(planned.stamp.size)
    });
    let staged_accounting = Arc::new(StagedContentAccounting::new(staged_ceiling));
    // Review M10: one transient-retry budget for the whole admission, shared
    // by every worker, so many locked files cost one budget, not one each.
    let retry_budget = crate::discovery::os_response::current_budget();

    // Largest first, one file per task: parse cost grows with size, and one
    // big file started late holds the whole phase on a single core. Rayon
    // otherwise hands each worker a contiguous run, which would put the
    // largest files back to back on one thread. Only the work order changes;
    // every consumer below re-sorts its results by path.
    let mut largest_first: Vec<&crate::discovery::DiscoveredEntry> = entries.iter().collect();
    largest_first.sort_by_key(|entry| std::cmp::Reverse(entry.file_size));

    let outcomes = indexing_batches(indexing_thread_pool(), &largest_first, |batch| {
        batch
            .par_iter()
            .copied()
            .with_max_len(1)
            .map(|entry| {
                if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    cancelled_during_parse.store(true, Ordering::Release);
                    return terminal_admission_outcome(
                        entry,
                        AdmissionDecision::skip(
                            AdmissionTier::MetadataOnly,
                            SkipReason::UnsupportedLanguage,
                        ),
                        crate::domain::FileDisposition::Unreadable {
                            stage: crate::domain::AccessStage::Metadata,
                            kind: crate::domain::AccessErrorKind::Other,
                        },
                    );
                }
                let Some(planned) = ingest_plans.get(&entry.relative_path) else {
                    return terminal_admission_outcome(
                        entry,
                        AdmissionDecision::skip(
                            AdmissionTier::MetadataOnly,
                            SkipReason::UnsupportedLanguage,
                        ),
                        crate::domain::FileDisposition::Unreadable {
                            stage: crate::domain::AccessStage::Metadata,
                            kind: crate::domain::AccessErrorKind::Other,
                        },
                    );
                };
                // Re-run metadata-only policy before any permit/allocation. The
                // immutable scout remains authoritative; this is a defense-in-
                // depth parity check for policy changes between stages.
                let decision_pre = classify_admission(&entry.absolute_path, entry.file_size, None);
                if !matches!(decision_pre.tier, AdmissionTier::Normal) {
                    let disposition = disposition_from_admission(decision_pre);
                    return terminal_admission_outcome(entry, decision_pre, disposition);
                }

                // Generated and untracked demotions are metadata decisions and
                // therefore happen before stable-read I/O.
                if generated_output_demotions.contains(&entry.relative_path) {
                    let decision = AdmissionDecision::skip(
                        AdmissionTier::MetadataOnly,
                        SkipReason::GeneratedOutput,
                    );
                    let disposition = disposition_from_admission(decision);
                    return terminal_admission_outcome(entry, decision, disposition);
                }
                if let Some(tracked) = exclude_untracked_set.as_ref()
                    && !tracked.contains(&entry.relative_path)
                {
                    let decision =
                        AdmissionDecision::skip(AdmissionTier::MetadataOnly, SkipReason::Untracked);
                    let disposition = disposition_from_admission(decision);
                    return terminal_admission_outcome(entry, decision, disposition);
                }

                // A request larger than the total in-flight budget is terminal
                // before permit acquisition or allocation (FR-005/C-R07).
                if planned.stamp.size > inflight_budget.total {
                    let decision =
                        AdmissionDecision::skip(AdmissionTier::HardSkip, SkipReason::SizeCeiling);
                    return terminal_admission_outcome(
                        entry,
                        decision,
                        crate::domain::FileDisposition::HardSkip {
                            reason: HardSkipReason::PerFileCeiling,
                        },
                    );
                }

                let permit = Some(inflight_budget.acquire(planned.stamp.size));
                if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    cancelled_during_parse.store(true, Ordering::Release);
                    return terminal_admission_outcome(
                        entry,
                        AdmissionDecision::skip(
                            AdmissionTier::MetadataOnly,
                            SkipReason::UnsupportedLanguage,
                        ),
                        crate::domain::FileDisposition::Unreadable {
                            stage: crate::domain::AccessStage::Metadata,
                            kind: crate::domain::AccessErrorKind::Other,
                        },
                    );
                }
                let stable = stable_read_with_retries_in(
                    &retry_budget,
                    &entry.absolute_path,
                    &planned.stamp,
                    StableReadLimits {
                        per_file_bytes: crate::domain::index::HARD_SKIP_BYTES,
                        inflight_bytes: inflight_budget.total,
                    },
                    &FilesystemStableReadAccess,
                );
                let (bytes, accepted_hash) = match stable {
                    StableReadOutcome::Accepted { bytes, hash } => (bytes, hash),
                    StableReadOutcome::HardSkip { reason } => {
                        let decision = AdmissionDecision::skip(
                            AdmissionTier::HardSkip,
                            SkipReason::SizeCeiling,
                        );
                        return terminal_admission_outcome(
                            entry,
                            decision,
                            crate::domain::FileDisposition::HardSkip { reason },
                        );
                    }
                    StableReadOutcome::Unreadable { stage, kind, .. } => {
                        return terminal_admission_outcome(
                            entry,
                            AdmissionDecision::skip(
                                AdmissionTier::MetadataOnly,
                                SkipReason::UnsupportedLanguage,
                            ),
                            crate::domain::FileDisposition::Unreadable { stage, kind },
                        );
                    }
                    StableReadOutcome::UnstableDuringRead => {
                        return terminal_admission_outcome(
                            entry,
                            AdmissionDecision::skip(
                                AdmissionTier::MetadataOnly,
                                SkipReason::UnsupportedLanguage,
                            ),
                            crate::domain::FileDisposition::UnstableDuringRead,
                        );
                    }
                };

                let decision_post =
                    classify_admission(&entry.absolute_path, entry.file_size, Some(&bytes));
                if !matches!(decision_post.tier, AdmissionTier::Normal) {
                    let disposition = disposition_from_admission(decision_post);
                    return terminal_admission_outcome(entry, decision_post, disposition);
                }

                // Stable bytes cross one content-policy boundary before parsing,
                // hashing, or publication. A metadata-only result consumes the
                // owned buffer here, so positive or indeterminate detector bytes
                // cannot reach any resident, snapshot, search, or analytics lane.
                if let crate::knowledge::StableContentAdmission::MetadataOnly(reason) =
                    crate::knowledge::classify_stable_content_for_root(
                        &source_scope,
                        &entry.relative_path,
                        planned.targets,
                        &bytes,
                    )
                {
                    return terminal_admission_outcome(
                        entry,
                        AdmissionDecision::skip(
                            AdmissionTier::MetadataOnly,
                            SkipReason::UnsupportedLanguage,
                        ),
                        crate::domain::FileDisposition::MetadataOnly { reason },
                    );
                }
                let language = entry.language.unwrap_or(LanguageId::Text);

                let mtime_secs = planned
                    .stamp
                    .modified_hint
                    .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_secs())
                    .unwrap_or(0);
                let relative_path = entry.relative_path.clone();
                let classification =
                    FileClassification::for_indexed_path(&relative_path, planned.targets);
                let indexed = IndexedFile::from_admitted_bytes(
                    Some(source_scope.as_ref()),
                    &relative_path,
                    bytes,
                    |bytes| {
                        parsing::process_file_with_classification(
                            &relative_path,
                            bytes,
                            language,
                            classification,
                        )
                    },
                )
                .with_mtime(mtime_secs);
                if let Some(progress) = progress {
                    progress.files_parsed.fetch_add(1, Ordering::Relaxed);
                }
                pause_after_parse_for_test(&source_scope, cancel);
                if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    cancelled_during_parse.store(true, Ordering::Release);
                    return terminal_admission_outcome(
                        entry,
                        AdmissionDecision::skip(
                            AdmissionTier::MetadataOnly,
                            SkipReason::UnsupportedLanguage,
                        ),
                        crate::domain::FileDisposition::Unreadable {
                            stage: crate::domain::AccessStage::Metadata,
                            kind: crate::domain::AccessErrorKind::Other,
                        },
                    );
                }
                if let Some(progress) = progress {
                    progress
                        .symbols_found
                        .fetch_add(indexed.symbols.len() as u64, Ordering::Relaxed);
                }
                debug_assert_eq!(crate::hash::digest(indexed.real_bytes()), accepted_hash);
                let resident_bytes = u64::try_from(indexed.content.len()).unwrap_or(u64::MAX);
                if !staged_accounting.handoff(resident_bytes, permit) {
                    let decision =
                        AdmissionDecision::skip(AdmissionTier::HardSkip, SkipReason::SizeCeiling);
                    return terminal_admission_outcome(
                        entry,
                        decision,
                        crate::domain::FileDisposition::HardSkip {
                            reason: HardSkipReason::PerFileCeiling,
                        },
                    );
                }
                AdmissionOutcome::Parsed(relative_path, indexed, planned.targets)
            })
            .collect()
    });

    if cancelled_during_parse.load(Ordering::Acquire)
        || cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
    {
        return Err(reload_cancelled());
    }

    let mut code_results: Vec<(String, IndexedFile)> = Vec::new();
    let mut knowledge_results: Vec<(String, IndexedFile)> = Vec::new();
    let mut combined_results: Vec<(String, IndexedFile)> = Vec::new();
    let mut terminal_dispositions = Vec::new();
    let mut execution_degraded = false;

    for outcome in outcomes {
        match outcome {
            AdmissionOutcome::Parsed(path, indexed, targets) => match targets {
                crate::domain::IndexTargets::Code => code_results.push((path, indexed)),
                crate::domain::IndexTargets::Knowledge => {
                    knowledge_results.push((path, indexed));
                }
                crate::domain::IndexTargets::CodeAndKnowledge => {
                    combined_results.push((path, indexed));
                }
            },
            AdmissionOutcome::Terminal { path, disposition } => {
                execution_degraded |= matches!(
                    disposition,
                    crate::domain::FileDisposition::Unreadable { .. }
                        | crate::domain::FileDisposition::UnstableDuringRead
                );
                terminal_dispositions.push((path, disposition));
            }
        }
    }

    let staged_count = code_results.len() + knowledge_results.len() + combined_results.len();
    info!(
        "admission + parse: {} staged, {} terminal",
        staged_count,
        terminal_dispositions.len()
    );

    let mut files = HashMap::with_capacity(staged_count);
    let mut breaker_coverage = crate::domain::CoverageStatus::Complete;
    let mut cb_state = None;

    for (lane, parse_results) in [
        (crate::domain::IndexTargets::Code, code_results),
        (crate::domain::IndexTargets::Knowledge, knowledge_results),
        (
            crate::domain::IndexTargets::CodeAndKnowledge,
            combined_results,
        ),
    ] {
        if parse_results.is_empty() {
            continue;
        }
        let ParseFoldResult {
            files: lane_files,
            dispositions,
            coverage,
            cb_state: lane_cb_state,
        } = fold_parse_results_for_scope(
            parse_results,
            CircuitBreakerState::from_env(),
            CircuitBreakerScope::new(source_scope.clone(), lane, "parse"),
        );
        files.extend(lane_files);
        terminal_dispositions.extend(dispositions);
        if matches!(coverage, crate::domain::CoverageStatus::Degraded) {
            breaker_coverage = crate::domain::CoverageStatus::Degraded;
        }

        // The legacy LiveIndex health field can represent only one breaker.
        // Preserve the first tripped scope deterministically; manifest coverage
        // retains the complete multi-lane result for reconciliation.
        if cb_state
            .as_ref()
            .is_none_or(|current: &CircuitBreakerState| {
                !current.is_tripped() && lane_cb_state.is_tripped()
            })
        {
            cb_state = Some(lane_cb_state);
        }
    }

    terminal_dispositions.sort_by(|left, right| left.0.cmp(&right.0));
    let coverage = if execution_degraded
        || matches!(breaker_coverage, crate::domain::CoverageStatus::Degraded)
    {
        crate::domain::CoverageStatus::Degraded
    } else {
        crate::domain::CoverageStatus::Complete
    };

    // The dismissal state these verdicts were classified under. A store that
    // moved mid-pass leaves a digest no snapshot can match and names both
    // record sets, so the next reconcile re-admits every path either touched.
    // Callers record it only where they install this result: a cancelled or
    // failed reload keeps the old index, and the old held state with it.
    let dismissals_after = crate::knowledge::secret_dismissals::observe_dismissals(&source_scope);
    let dismissals = if dismissals_after == dismissals_before {
        dismissals_before
    } else {
        crate::knowledge::secret_dismissals::HeldDismissals {
            digest: crate::knowledge::secret_dismissals::UNKNOWN_DISMISSAL_DIGEST.to_string(),
            paths: dismissals_before
                .paths
                .into_iter()
                .chain(dismissals_after.paths)
                .collect(),
        }
    };

    Ok(AdmitParseResult {
        files,
        terminal_dispositions,
        coverage,
        cb_state: cb_state.unwrap_or_else(CircuitBreakerState::from_env),
        dismissals,
    })
}

impl LiveIndex {
    /// Load all source files under `root` into memory in parallel (Rayon), parse them,
    /// and return a `SharedIndex`.
    ///
    /// This function is **synchronous** — it must complete before the async tokio runtime
    /// needs the index. Rayon handles internal parallelism.
    pub fn load(root: &Path) -> anyhow::Result<SharedIndex> {
        Self::load_with_project_state(root, None, discovery::SourceExclusions::default())
    }

    pub fn load_for_state_placement(
        root: &Path,
        state_placement: &StatePlacement,
    ) -> anyhow::Result<SharedIndex> {
        let shared = Self::load_with_project_state(
            root,
            state_placement.directory(),
            discovery::SourceExclusions::for_state_placement(root, state_placement),
        )?;
        shared
            .project_state_dir
            .store(state_placement.directory().cloned().map(Arc::new));
        Ok(shared)
    }

    fn load_with_project_state(
        root: &Path,
        project_state_dir: Option<&ProjectStateDir>,
        source_exclusions: discovery::SourceExclusions,
    ) -> anyhow::Result<SharedIndex> {
        let start = Instant::now();

        info!("LiveIndex::load starting at {:?}", root);

        // 1. Build the authoritative metadata-first catalog. Every later content
        //    action is projected from this immutable plan; load never performs a
        //    second independent filesystem walk.
        let mut scout_plan = discovery::scout_repository_with_exclusions(root, &source_exclusions)?;
        let projection = project_scout_for_legacy_execution(&scout_plan);
        info!(
            "scouted {} catalog entries ({} executable by the legacy index)",
            scout_plan.entries.len(),
            projection.entries.len(),
        );

        // SF-009 opt-in: when `SYMFORGE_EXCLUDE_UNTRACKED` is enabled, compute
        // the git-tracked path set so recognized-extension files that are not
        // under version control can be demoted to Tier-2 below. `None` (the
        // default, and the fail-open result for non-git trees) means "demote
        // nothing", so admission defaults are unchanged. Files reaching the
        // admission gate are already non-gitignored (the `ignore`-crate walk in
        // `discover_all_files` prunes gitignored paths), so an untracked check
        // alone is sufficient here.
        let exclude_untracked_set = discovery::tracked_path_set_for_exclusion(root);

        // F5: demote files under untracked generated-output dirs (dist/build/
        // out/cache/*-out/… with no tracked file beneath) to Tier-2. Empty for
        // non-git trees and under `SYMFORGE_INDEX_GENERATED_OUTPUT=1`.
        let generated_output_demotions =
            discovery::untracked_generated_output_demotions(root, &projection.entries);
        let LegacyExecutionProjection {
            entries: all_entries,
            ingest_plans,
            terminal_dispositions: mut scout_terminal_dispositions,
        } = projection;

        // 2. Run the shared admission + parse pipeline. This classifies every
        //    discovered file into a terminal manifest disposition, reads admitted files under the in-flight byte
        //    governor, parses them in parallel, and applies the circuit breaker.
        //    The exact same pipeline backs `build_reload_data` (the reload /
        //    `index_folder` path), so both surfaces report identical tiering.
        let AdmitParseResult {
            files,
            mut terminal_dispositions,
            coverage,
            cb_state,
            dismissals,
        } = admit_and_parse_entries(
            &all_entries,
            &ingest_plans,
            &exclude_untracked_set,
            &generated_output_demotions,
            normalize_root(root),
            None,
            None,
        )?;
        if matches!(coverage, crate::domain::CoverageStatus::Degraded) {
            scout_plan.coverage = crate::domain::CoverageStatus::Degraded;
        }
        terminal_dispositions.append(&mut scout_terminal_dispositions);
        terminal_dispositions.sort_by(|left, right| left.0.cmp(&right.0));
        debug_assert_eq!(terminal_dispositions.len(), scout_plan.entries.len());
        let manifest_entries =
            manifest_entries_from_scout(&scout_plan, terminal_dispositions, &files)?;

        // Phase timings from here on: measured on this repo (~900 files), the
        // work BELOW this point was 60-65% of real startup while the old
        // "LiveIndex loaded" line — logged here — claimed the load was done.
        // `load_duration` is stamped at the END so the reported number covers
        // the whole build, and each tail phase logs its own cost so a slow
        // startup names its culprit instead of going silent.
        let admit_parse_elapsed = start.elapsed();
        info!(
            "admission + parse complete: {} files, {} symbols, {} manifest entries, {:?}",
            files.len(),
            files.values().map(|f| f.symbols.len()).sum::<usize>(),
            manifest_entries.len(),
            admit_parse_elapsed
        );

        let phase = Instant::now();
        let trigram_index = super::trigram::TrigramIndex::build_from_files(&files);
        let trigram_elapsed = phase.elapsed();
        info!("trigram index built in {:?}", trigram_elapsed);

        let phase = Instant::now();
        let gitignore = discovery::load_ignore_matcher(root);
        let coupling_store = project_state_dir
            .and_then(|state_dir| super::coupling::init_coupling_store(root, state_dir));
        let stores_elapsed = phase.elapsed();
        info!("gitignore + coupling store ready in {:?}", stores_elapsed);

        let mut index = LiveIndex {
            files,
            loaded_at: Instant::now(),
            loaded_at_system: SystemTime::now(),
            // Placeholder — overwritten with the full span below, after the
            // derived indices are rebuilt.
            load_duration: Duration::ZERO,
            cb_state,
            is_empty: false,
            load_source: IndexLoadSource::FreshLoad,
            snapshot_verify_state: SnapshotVerifyState::NotNeeded,
            reverse_index: HashMap::new(),
            callable_values: Default::default(),
            files_by_basename: HashMap::new(),
            files_by_dir_component: HashMap::new(),
            trigram_index,
            gitignore,
            manifest_entries,
            coupling_store,
            local_empty_reason: Arc::new(parking_lot::RwLock::new(None)),
            // Record the normalized root this fresh index was built from so a
            // later project switch invalidates it (root-mismatch reload).
            indexed_root: Some(normalize_root(root)),
            restore_unproven_paths: Vec::new(),
        };
        let phase = Instant::now();
        index.rebuild_reverse_index();
        index.rebuild_path_indices();
        index.mask_shared_values(None);
        let derived_elapsed = phase.elapsed();

        // The honest number: everything from scout to queryable-in-memory.
        index.load_duration = start.elapsed();
        info!(
            "LiveIndex loaded: {} files, {} manifest entries, {:?} total \
             (admission+parse {:?}, trigram {:?}, stores {:?}, derived indices {:?})",
            index.files.len(),
            index.manifest_entries.len(),
            index.load_duration,
            admit_parse_elapsed,
            trigram_elapsed,
            stores_elapsed,
            derived_elapsed
        );

        // Hook registration must be unconditional so a flag flipped after
        // boot still captures edits. The DB-touching reset-policy work is
        // deferred to the first commitment-tool bump (lazy via
        // `cached_store_for`) per ADR 0011 — discovery-only sessions leave
        // no frecency footprint.
        crate::live_index::frecency::ensure_bump_hook_registered();

        // The handle built below installs these verdicts.
        crate::knowledge::secret_dismissals::set_held_dismissals(root, dismissals);
        Ok(SharedIndexHandle::shared_with_scout_plan(
            index,
            scout_plan,
            source_exclusions,
        ))
    }

    /// Build a bare, empty `LiveIndex` value (no files loaded).
    ///
    /// Shared by [`LiveIndex::empty`] (initial bootstrap) and
    /// [`SharedIndexHandle::reset_to_empty`] (project-switch invalidation) so
    /// both produce identical empty state.
    pub(crate) fn empty_live_index() -> LiveIndex {
        LiveIndex {
            files: HashMap::new(),
            loaded_at: Instant::now(),
            loaded_at_system: SystemTime::now(),
            load_duration: Duration::ZERO,
            cb_state: CircuitBreakerState::new(0.20),
            is_empty: true,
            load_source: IndexLoadSource::EmptyBootstrap,
            snapshot_verify_state: SnapshotVerifyState::NotNeeded,
            reverse_index: HashMap::new(),
            callable_values: Default::default(),
            files_by_basename: HashMap::new(),
            files_by_dir_component: HashMap::new(),
            trigram_index: super::trigram::TrigramIndex::new(),
            gitignore: None,
            manifest_entries: Vec::new(),
            coupling_store: None,
            local_empty_reason: Arc::new(parking_lot::RwLock::new(None)),
            // An empty bootstrap index has no root: any non-empty target root
            // is therefore a mismatch, which is the desired behaviour (the next
            // local fallback reloads from the current root).
            indexed_root: None,
            restore_unproven_paths: Vec::new(),
        }
    }

    /// Build a queryable `LiveIndex` directly from an in-memory set of already
    /// parsed files, with no filesystem walk or root.
    ///
    /// This backs Gate-L local-ref sources (`local_ref_scout::build_ref_source_index`):
    /// their `IndexedFile`s come from Git blob bytes routed through the shared
    /// parser/secret adapters, not from disk, so there is no source root to scout
    /// and no `.gitignore`/coupling store to load. Reverse and path indices are
    /// rebuilt so the resulting index answers symbol/reference/text queries exactly
    /// like a filesystem-loaded one.
    pub(crate) fn from_source_files(files: HashMap<String, Arc<IndexedFile>>) -> LiveIndex {
        let is_empty = files.is_empty();
        let trigram_index = super::trigram::TrigramIndex::build_from_files(&files);
        let mut index = LiveIndex {
            files,
            loaded_at: Instant::now(),
            loaded_at_system: SystemTime::now(),
            load_duration: Duration::ZERO,
            cb_state: CircuitBreakerState::new(0.20),
            is_empty,
            load_source: IndexLoadSource::FreshLoad,
            snapshot_verify_state: SnapshotVerifyState::NotNeeded,
            reverse_index: HashMap::new(),
            callable_values: Default::default(),
            files_by_basename: HashMap::new(),
            files_by_dir_component: HashMap::new(),
            trigram_index,
            gitignore: None,
            manifest_entries: Vec::new(),
            coupling_store: None,
            local_empty_reason: Arc::new(parking_lot::RwLock::new(None)),
            indexed_root: None,
            restore_unproven_paths: Vec::new(),
        };
        index.rebuild_reverse_index();
        index.rebuild_path_indices();
        index
    }

    /// Build a source-BOUND `SharedIndex` from already-parsed files held in
    /// memory — the embedder route for `process_file` +
    /// `IndexedFile::from_parse_result` output that never touched this process's
    /// filesystem walk.
    ///
    /// Reaches `Ready` when `files` is non-empty. An empty `files` yields
    /// `Empty`, which is correct and not a failure: `is_empty` is checked before
    /// the bound-root logic in `index_state()`. Say "bound", not "Ready" — the
    /// state depends on the argument.
    ///
    /// `root` is mandatory and must resolve. `LiveIndex::empty()` + `add_file`
    /// cannot serve this purpose: it leaves `load_source == EmptyBootstrap` and
    /// `indexed_root == None`, so `index_state()` never reaches Ready and
    /// `capture_published_manifest` drops source identity. Canonicalizing here
    /// fails CLOSED rather than publishing a `Ready` index whose knowledge would
    /// publish unbound.
    pub fn from_indexed_files(
        root: &Path,
        files: Vec<(String, IndexedFile)>,
    ) -> anyhow::Result<SharedIndex> {
        let canonical = dunce::canonicalize(root).map_err(|error| {
            anyhow::anyhow!("index root {} does not resolve: {error}", root.display())
        })?;
        let mut index = Self::from_source_files(
            files
                .into_iter()
                .map(|(path, file)| (path, Arc::new(file)))
                .collect(),
        );
        index.indexed_root = Some(canonical);
        Ok(SharedIndexHandle::shared(index))
    }

    /// Create an empty `SharedIndex` with no files loaded.
    ///
    /// Used when `SYMFORGE_AUTO_INDEX=false`. The caller must call `reload()` to populate it.
    /// Returns `IndexState::Empty` and `is_ready() == false` until reloaded.
    ///
    /// NOT a construction route for an embedder holding parsed files: admitting
    /// files into this placeholder leaves it `EmptyBootstrap` and rootless
    /// forever. Use [`Self::from_indexed_files`] or `reload(root)` for that.
    pub fn empty() -> SharedIndex {
        SharedIndexHandle::shared(Self::empty_live_index())
    }

    /// Set the reason this index is empty (for `health` banner). Call at startup
    /// from the LocalEmpty branch.
    pub fn set_local_empty_reason(&self, reason: Option<String>) {
        *self.local_empty_reason.write() = reason;
    }

    /// Read the empty-index reason, if any.
    pub fn local_empty_reason(&self) -> Option<String> {
        self.local_empty_reason.read().clone()
    }

    /// True when watcher-observed admission must be discarded: a cold-start
    /// bootstrap placeholder with no bound root and a detached load still
    /// pending. Explicit protocol mutations (`add_file`, `update_file`, sidecar
    /// impact) are not gated here.
    pub(crate) fn refuses_watcher_observed_admission(&self) -> bool {
        self.load_source == IndexLoadSource::EmptyBootstrap
            && self.indexed_root.is_none()
            && self.local_empty_reason().is_none()
    }

    pub fn coupling_store(&self) -> Option<&super::coupling::CouplingStore> {
        self.coupling_store.as_deref()
    }

    fn upsert_manifest_entry(&mut self, entry: CatalogEntry) {
        self.upsert_manifest_entry_with_sort(entry, true);
    }

    fn upsert_manifest_entry_with_sort(&mut self, entry: CatalogEntry, sort: bool) {
        let path = scouted_catalog_path(&entry.path).to_string();
        self.manifest_entries
            .retain(|existing| scouted_catalog_path(&existing.path) != path);
        self.manifest_entries.push(entry);
        if sort {
            self.sort_manifest_entries();
        }
    }

    fn sort_manifest_entries(&mut self) {
        self.manifest_entries.sort_by_cached_key(|entry| {
            let path = entry
                .path
                .normalized_utf8
                .as_deref()
                .unwrap_or(entry.path.public_id.as_str());
            (path.to_lowercase(), path.to_string())
        });
    }

    fn remove_manifest_entry(&mut self, path: &str) -> bool {
        let before = self.manifest_entries.len();
        self.manifest_entries
            .retain(|entry| scouted_catalog_path(&entry.path) != path);
        self.manifest_entries.len() != before
    }

    /// Project the legacy Tier-2/3 response from canonical manifest entries.
    /// No compatibility state is retained after this call returns.
    pub fn compatibility_skipped_files(&self) -> Vec<SkippedFile> {
        self.manifest_entries
            .iter()
            .filter_map(|entry| {
                let decision = compatibility_admission_decision(entry)?;
                let path = scouted_catalog_path(&entry.path).to_string();
                let extension = Path::new(&path)
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(ToOwned::to_owned);
                Some(SkippedFile {
                    path,
                    size: entry.size,
                    extension,
                    decision,
                })
            })
            .collect()
    }

    /// Returns (tier1_count, tier2_count, tier3_count).
    /// All tiers are projected from canonical manifest dispositions. The
    /// file-map fallback exists only for legacy synthetic indices that have no
    /// manifest entries at all.
    pub fn tier_counts(&self) -> (usize, usize, usize) {
        let mut tier1 = 0;
        let mut tier2 = 0;
        let mut tier3 = 0;
        for entry in &self.manifest_entries {
            match entry.disposition {
                FileDisposition::Indexed { .. } => tier1 += 1,
                FileDisposition::HardSkip { .. } => tier3 += 1,
                FileDisposition::MetadataOnly { .. }
                | FileDisposition::Unreadable { .. }
                | FileDisposition::UnstableDuringRead
                | FileDisposition::AbortedCircuitBreaker => tier2 += 1,
            }
        }
        if self.manifest_entries.is_empty() {
            tier1 = self.files.len();
        }
        (tier1, tier2, tier3)
    }

    /// Build reload data without holding any lock. Performs all file I/O and
    /// parsing via Rayon. The returned `ReloadData` is applied under the write
    /// lock via `apply_reload_data` — reducing lock hold time from seconds to
    /// milliseconds.
    pub(crate) fn build_reload_data(root: &Path) -> anyhow::Result<ReloadData> {
        Self::build_reload_data_for_binding(root, None)
    }

    pub(crate) fn build_reload_data_for_binding(
        root: &Path,
        project_state_dir: Option<&ProjectStateDir>,
    ) -> anyhow::Result<ReloadData> {
        Self::build_reload_data_for_binding_with_exclusions(
            root,
            project_state_dir,
            &discovery::SourceExclusions::default(),
        )
    }

    pub(crate) fn build_reload_data_for_binding_with_exclusions(
        root: &Path,
        project_state_dir: Option<&ProjectStateDir>,
        source_exclusions: &discovery::SourceExclusions,
    ) -> anyhow::Result<ReloadData> {
        Self::build_reload_data_for_binding_with_exclusions_cancellable(
            root,
            project_state_dir,
            source_exclusions,
            None,
            None,
        )
    }

    fn build_reload_data_for_binding_with_exclusions_cancellable(
        root: &Path,
        project_state_dir: Option<&ProjectStateDir>,
        source_exclusions: &discovery::SourceExclusions,
        cancel: Option<&AtomicBool>,
        progress: Option<&ReloadProgressSink>,
    ) -> anyhow::Result<ReloadData> {
        let start = Instant::now();

        check_reload_cancelled(cancel)?;

        info!("LiveIndex::build_reload_data starting at {:?}", root);

        if !root.exists() {
            anyhow::bail!(
                "discovery error: root path does not exist: {}",
                root.display()
            );
        }

        // 1. Build the same authoritative metadata-first catalog used by cold
        //    load. Reload performs no independent compatibility walk.
        let mut scout_plan = match cancel {
            Some(cancel) => discovery::scout_repository_with_exclusions_cancellable(
                root,
                source_exclusions,
                cancel,
            )?,
            None => discovery::scout_repository_with_exclusions(root, source_exclusions)?,
        };
        check_reload_cancelled(cancel)?;
        let projection = project_scout_for_legacy_execution(&scout_plan);
        if let Some(progress) = progress {
            progress
                .files_discovered
                .store(projection.entries.len() as u64, Ordering::Release);
        }
        pause_after_discovery_for_test(root, cancel);
        info!(
            "scouted {} catalog entries ({} executable by the legacy index)",
            scout_plan.entries.len(),
            projection.entries.len(),
        );

        // SF-009 opt-in: compute the git-tracked set so untracked
        // recognized-extension files can be demoted out of Tier-1 below.
        // `None` (default + fail-open for non-git trees) means "keep
        // everything", so admission defaults are unchanged. With the unified
        // pipeline a demoted file now retains a Tier-2 manifest disposition (it
        // was silently dropped before), so compatibility health projections
        // agree across both discovery paths.
        let exclude_untracked_set = discovery::tracked_path_set_for_exclusion(root);
        check_reload_cancelled(cancel)?;

        // F5: same untracked generated-output demotion as `load`, so initial
        // load and reload report identical tiering.
        let generated_output_demotions =
            discovery::untracked_generated_output_demotions(root, &projection.entries);
        check_reload_cancelled(cancel)?;
        let LegacyExecutionProjection {
            entries: all_entries,
            ingest_plans,
            terminal_dispositions: mut scout_terminal_dispositions,
        } = projection;

        // 2. Run the shared admission + parse pipeline (identical to the one
        //    `LiveIndex::load` uses). This reads admitted files under the
        //    in-flight byte governor, parses in parallel, applies the circuit
        //    breaker, and records one terminal disposition per catalog entry.
        let AdmitParseResult {
            files: new_files,
            mut terminal_dispositions,
            coverage,
            cb_state: new_cb,
            dismissals,
        } = admit_and_parse_entries(
            &all_entries,
            &ingest_plans,
            &exclude_untracked_set,
            &generated_output_demotions,
            normalize_root(root),
            cancel,
            progress,
        )?;
        check_reload_cancelled(cancel)?;
        if matches!(coverage, crate::domain::CoverageStatus::Degraded) {
            scout_plan.coverage = crate::domain::CoverageStatus::Degraded;
        }
        terminal_dispositions.append(&mut scout_terminal_dispositions);
        terminal_dispositions.sort_by(|left, right| left.0.cmp(&right.0));
        debug_assert_eq!(terminal_dispositions.len(), scout_plan.entries.len());
        let manifest_entries =
            manifest_entries_from_scout(&scout_plan, terminal_dispositions, &new_files)?;

        // Pre-build all derived indices outside any lock — and INSIDE the
        // reported duration: same honesty rule as the fresh-load path, where
        // this tail measured 60-65% of real startup.
        let phase = Instant::now();
        let derived = DerivedIndices::build_from_files_cancellable(&new_files, cancel)?;
        let derived_elapsed = phase.elapsed();
        check_reload_cancelled(cancel)?;
        let gitignore = discovery::load_ignore_matcher(root);
        let coupling_store = project_state_dir
            .and_then(|state_dir| super::coupling::init_coupling_store(root, state_dir));
        check_reload_cancelled(cancel)?;

        let load_duration = start.elapsed();
        info!(
            "LiveIndex::build_reload_data done: {} files, {} symbols, {} manifest entries, \
             {:?} total (derived indices {:?})",
            new_files.len(),
            new_files.values().map(|f| f.symbols.len()).sum::<usize>(),
            manifest_entries.len(),
            load_duration,
            derived_elapsed
        );

        Ok(ReloadData {
            files: new_files,
            scout_plan: Arc::new(scout_plan),
            manifest_entries,
            cb_state: new_cb,
            load_duration,
            gitignore,
            derived,
            coupling_store,
            // Record the normalized root so the reloaded index advertises which
            // project it now serves (root-mismatch invalidation).
            indexed_root: normalize_root(root),
            dismissals,
        })
    }

    /// Apply pre-built reload data under the write lock. Pure field assignment —
    /// all derived indices are pre-built in `ReloadData`, so this takes
    /// microseconds instead of milliseconds. Cannot fail.
    pub(crate) fn apply_reload_data(&mut self, data: ReloadData) {
        self.files = data.files;
        self.loaded_at = Instant::now();
        self.loaded_at_system = SystemTime::now();
        self.load_duration = data.load_duration;
        self.cb_state = data.cb_state;
        self.is_empty = false;
        self.local_empty_reason.write().take();
        self.load_source = IndexLoadSource::FreshLoad;
        self.snapshot_verify_state = SnapshotVerifyState::NotNeeded;
        self.trigram_index = data.derived.trigram_index;
        self.reverse_index = data.derived.reverse_index;
        self.callable_values = data.derived.callable_values;
        self.files_by_basename = data.derived.files_by_basename;
        self.files_by_dir_component = data.derived.files_by_dir_component;
        self.gitignore = data.gitignore;
        self.manifest_entries = data.manifest_entries;
        self.coupling_store = data.coupling_store;
        self.indexed_root = Some(data.indexed_root);
        self.restore_unproven_paths = Vec::new();
        self.mask_shared_values(None);
    }

    fn from_reload_data(data: ReloadData) -> Self {
        let mut live = Self::empty_live_index();
        live.apply_reload_data(data);
        live
    }

    /// Replaces all files, resets circuit breaker, and updates timestamps.
    /// On success sets `is_empty = false`. On error the index remains in its previous state
    /// (but partial results may have been loaded).
    ///
    /// NOTE: This method does all I/O under `&mut self`. Prefer calling
    /// `build_reload_data` outside the lock and then `apply_reload_data` under
    /// the lock when called via `SharedIndexHandle::reload`.
    pub fn reload(&mut self, root: &Path) -> anyhow::Result<()> {
        let mut data = Self::build_reload_data(root)?;
        let dismissals = std::mem::take(&mut data.dismissals);
        self.apply_reload_data(data);
        crate::knowledge::secret_dismissals::set_held_dismissals(root, dismissals);
        Ok(())
    }

    /// Insert or replace a single file in the index without a full reload.
    ///
    /// Updates `loaded_at_system` to reflect the mutation time.
    /// If the file already exists, its content and canonical manifest entry are
    /// replaced atomically. Existing target routing is preserved; callers that
    /// need to change routing must use the explicit admission publication path.
    pub fn update_file(&mut self, path: String, file: IndexedFile) {
        self.update_file_with_manifest(path, file, true);
    }

    /// [`Self::update_file`] for batch writers, which pass `false` and write
    /// their own catalog entries in one pass: finding, replacing, and sorting
    /// the entry per file scans the whole manifest each time, which dominated
    /// a snapshot-verify batch on a large repository.
    fn update_file_with_manifest(&mut self, path: String, file: IndexedFile, manifest: bool) {
        self.release_unverified(&path);
        let manifest_entry = manifest.then(|| self.derived_manifest_entry(&path, &file));
        self.replace_row(path.clone(), file, manifest_entry);
        self.mask_shared_values(Some(&path));
    }

    fn replace_row(
        &mut self,
        path: String,
        file: IndexedFile,
        manifest_entry: Option<CatalogEntry>,
    ) {
        // Capture old reference names BEFORE replacing the file, so we can
        // clean up stale reverse index entries after the insert.
        let old_ref_names: Vec<String> = self
            .files
            .get(&path)
            .map(|f| f.references.iter().map(|r| r.name.clone()).collect())
            .unwrap_or_default();
        let had_existing = !old_ref_names.is_empty() || self.files.contains_key(&path);
        let callable_facts = super::callable_values::file_facts(&file);

        // SAFETY: Insert the new file into the primary store FIRST.
        // This ensures the file is always present in `self.files` even if
        // auxiliary index updates panic (e.g., from concurrent access or
        // gitignore assertion failures). Auxiliary indices may become
        // temporarily stale, but the file won't vanish from the index.
        let old_row = self.files.insert(path.clone(), Arc::new(file));
        self.callable_values.remove(&path);
        if let Some(facts) = callable_facts {
            self.callable_values.insert(path.clone(), facts);
        }
        #[cfg(test)]
        if snapshot_verify_test_panic_path()
            .lock()
            .take_if(|injected| *injected == path)
            .is_some()
        {
            panic!("injected panic between a row insert and its index updates");
        }
        if let Some(manifest_entry) = manifest_entry {
            self.upsert_manifest_entry_with_sort(manifest_entry, true);
        }

        // Clean up old auxiliary indices using captured state.
        if had_existing {
            self.remove_path_indices_for_path(&path);
        }
        // Remove old reverse index entries using the captured old reference names
        // (not the new file's references, which are already in self.files).
        for name in &old_ref_names {
            if let Some(locs) = self.reverse_index.get_mut(name) {
                locs.retain(|loc| loc.file_path != path);
                if locs.is_empty() {
                    self.reverse_index.remove(name);
                }
            }
        }
        self.trigram_index.update_file(
            &path,
            old_row.as_ref().map(|row| row.real_bytes()),
            self.files[&path].real_bytes(),
        );
        self.insert_reverse_index_for_path(&path);
        self.insert_path_indices_for_path(&path);
        self.is_empty = false;
        self.loaded_at_system = SystemTime::now();
    }

    pub(crate) fn mask_shared_values(&mut self, changed: Option<&str>) {
        let Some(root) = self.indexed_root.clone() else {
            return;
        };
        let fresh = match changed {
            Some(path) => match self.files.get_key_value(path) {
                Some((path, file)) => crate::knowledge::mask_values::register_masked_values(
                    &root,
                    [(path.as_str(), file.real_bytes(), file.masks())],
                ),
                None => return,
            },
            None => crate::knowledge::mask_values::register_masked_values(
                &root,
                self.files
                    .iter()
                    .filter(|(_, file)| !file.masks().is_empty())
                    .map(|(path, file)| (path.as_str(), file.real_bytes(), file.masks())),
            ),
        };
        if fresh.is_empty() {
            return;
        }
        let known_values = crate::knowledge::mask_values::known_values(&root);
        let mut candidates: std::collections::BTreeSet<String> = fresh
            .iter()
            .flat_map(|value| self.trigram_index.search(value, &self.files))
            .collect();
        candidates.extend(
            self.files
                .iter()
                .filter(|(path, file)| {
                    crate::knowledge::mask_values::may_contain_escaped_json(path, file.real_bytes())
                        && known_values
                            .as_ref()
                            .is_some_and(|known| known.is_match(path, file.real_bytes()))
                })
                .map(|(path, _)| path.clone()),
        );
        for path in candidates {
            let Some(file) = self.files.get(&path) else {
                continue;
            };
            let masks =
                crate::knowledge::masking::compute_masks(Some(&root), &path, file.real_bytes());
            if masks.as_slice() != file.masks() {
                let remasked = file.with_masks(masks);
                self.replace_row(path, remasked, None);
            }
        }
    }

    /// The catalog entry `update_file` writes for `file`, keeping the routing
    /// targets of any entry already held for `path`.
    fn derived_manifest_entry(&self, path: &str, file: &IndexedFile) -> CatalogEntry {
        let (catalog_path, targets) = self
            .manifest_entries
            .iter()
            .find(|entry| scouted_catalog_path(&entry.path) == path)
            .map(|entry| {
                let targets = match entry.disposition {
                    FileDisposition::Indexed { targets, .. } => targets,
                    _ if file.language.is_code_language() => crate::domain::IndexTargets::Code,
                    _ => crate::domain::IndexTargets::Knowledge,
                };
                (entry.path.clone(), targets)
            })
            .unwrap_or_else(|| {
                let targets = if file.language.is_code_language() {
                    crate::domain::IndexTargets::Code
                } else {
                    crate::domain::IndexTargets::Knowledge
                };
                (
                    crate::domain::CatalogPath {
                        public_id: path.to_string(),
                        normalized_utf8: Some(path.to_string()),
                    },
                    targets,
                )
            });
        let parse_status = match &file.parse_status {
            ParseStatus::Parsed => crate::domain::index::ParseStatus::Parsed,
            ParseStatus::PartialParse { .. } => crate::domain::index::ParseStatus::PartialParse,
            ParseStatus::Failed { .. } => crate::domain::index::ParseStatus::Failed,
        };
        CatalogEntry {
            path: catalog_path,
            size: file.byte_len,
            language: Some(file.language),
            classification: file.classification,
            disposition: FileDisposition::Indexed {
                targets,
                parse_status,
            },
            content_hash: Some(file.content_hash.clone()),
        }
    }

    /// Returns `true` when `relative_path` is excluded by the repository's
    /// gitignore rules, using the same matcher loaded at discovery time.
    ///
    /// This mirrors the `ignore::WalkBuilder` behaviour of the initial scan so
    /// the live watcher never indexes paths the initial walk would have pruned —
    /// most importantly SymForge's own gitignored `.symforge/` state directory
    /// (e.g. `tee/*.rs` edit snapshots), which would otherwise leak into
    /// reference and search results and grow the index unbounded across a
    /// session. Whitelisted paths (such as `.github/` via `!/.github/`) and
    /// committed, non-ignored `vendor/` trees are reported as not ignored.
    pub(crate) fn is_path_gitignored(&self, relative_path: &str) -> bool {
        let Some(gitignore) = self.gitignore.as_ref() else {
            return false;
        };
        // The `ignore` crate asserts that paths are relative; guard against
        // absolute paths that could reach here from unsanitized watcher events.
        if std::path::Path::new(relative_path).has_root() {
            return false;
        }
        gitignore
            .admission
            .lock()
            .is_ignored(std::path::Path::new(relative_path), false)
    }

    /// Insert a new file into the index (alias for `update_file`).
    ///
    /// Semantically identical to `update_file` — if the file already exists
    /// it is replaced. The name `add_file` is provided for clarity at call sites
    /// where the caller knows the file is new.
    pub fn add_file(&mut self, path: String, file: IndexedFile) {
        self.update_file(path, file);
    }

    /// Remove a single file from the index by its relative path.
    ///
    /// Indexed bytes and the canonical manifest entry are cleared together. If
    /// neither lane contains the path, this is a no-op (no timestamp update).
    /// Returns whether the index actually HELD anything for this path — the
    /// caller that reports a removal (or publishes one) must know, not assume.
    pub fn remove_file(&mut self, path: &str) -> bool {
        // A withheld path the index holds no row for still holds its refusal:
        // a confirmed removal settles it, and that settlement is published.
        let released = self.release_unverified(path);
        let removed_file = self.remove_row(path);
        let removed_manifest = self.remove_manifest_entry(path);
        if removed_file || removed_manifest {
            self.loaded_at_system = SystemTime::now();
        }
        released || removed_file || removed_manifest
    }

    /// Remove a row and its derived indices, leaving its catalog entry.
    fn remove_row(&mut self, path: &str) -> bool {
        self.remove_reverse_index_for_path(path);
        self.callable_values.remove(path);
        let Some(row) = self.files.remove(path) else {
            return false;
        };
        self.trigram_index.remove_file(path, Some(row.real_bytes()));
        self.remove_path_indices_for_path(path);
        true
    }

    /// Why a restored path the snapshot verify could not reconcile is
    /// withheld, while it still is.
    pub fn unverified_since_restore(&self, path: &str) -> Option<&str> {
        match &self.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => {
                report.unverified.get(path).map(String::as_str)
            }
            _ => None,
        }
    }

    /// Every restored path the snapshot verify withheld, with why. Empty
    /// unless a completed verify withheld something.
    pub fn withheld_since_restore(&self) -> &BTreeMap<String, String> {
        static NONE: BTreeMap<String, String> = BTreeMap::new();
        match &self.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => &report.unverified,
            _ => &NONE,
        }
    }

    /// A write that reached this path through a canonical seam settles it.
    fn release_unverified(&mut self, path: &str) -> bool {
        match &mut self.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => report.drop_unverified(path),
            _ => false,
        }
    }

    /// Resolve the verify as `Completed`, withholding every restored row it
    /// could not reconcile that is still the row it restored. Returns whether
    /// any row was withheld, which changes content.
    fn resolve_snapshot_verify(&mut self, completion: SnapshotVerifyCompletion) -> bool {
        let SnapshotVerifyCompletion {
            mut report,
            restored_rows,
        } = completion;
        let mut withheld = false;
        for (path, restored) in restored_rows {
            let current = self.files.get(&path);
            match (current, restored) {
                (None, _) => {}
                (Some(current), Some(restored)) if Arc::ptr_eq(current, &restored) => {
                    withheld |= self.remove_row(&path);
                }
                // Another writer republished it since the stat pass.
                _ => {
                    report.drop_unverified(&path);
                }
            }
        }
        self.snapshot_verify_state = SnapshotVerifyState::Completed(report);
        withheld
    }

    /// Remove reverse index entries for a single file path.
    /// Must be called BEFORE removing the file from `self.files`.
    fn remove_reverse_index_for_path(&mut self, path: &str) {
        if let Some(file) = self.files.get(path) {
            let names: Vec<String> = file.references.iter().map(|r| r.name.clone()).collect();
            for name in names {
                if let Some(locs) = self.reverse_index.get_mut(&name) {
                    locs.retain(|loc| loc.file_path != path);
                    if locs.is_empty() {
                        self.reverse_index.remove(&name);
                    }
                }
            }
        }
    }

    /// Insert reverse index entries for a single file path.
    /// Must be called AFTER inserting the file into `self.files`.
    fn insert_reverse_index_for_path(&mut self, path: &str) {
        if let Some(file) = self.files.get(path) {
            for (reference_idx, reference) in file.references.iter().enumerate() {
                self.reverse_index
                    .entry(reference.name.clone())
                    .or_default()
                    .push(ReferenceLocation {
                        file_path: path.to_string(),
                        reference_idx: reference_idx as u32,
                    });
            }
        }
    }

    /// Rebuild `reverse_index` from scratch using current `self.files`.
    ///
    /// Used by incremental callers (load, snapshot restore, tests).
    /// For bulk reload, prefer `DerivedIndices::build_from_files` outside the lock.
    pub(crate) fn rebuild_reverse_index(&mut self) {
        self.reverse_index = build_reverse_index_from_files(&self.files);
        self.callable_values = super::callable_values::build_callable_values(&self.files, None);
    }

    /// Rebuild path indices (basename + dir component) from current `self.files`.
    ///
    /// Used by incremental callers (load, snapshot restore, tests).
    /// For bulk reload, prefer `DerivedIndices::build_from_files` outside the lock.
    pub(crate) fn rebuild_path_indices(&mut self) {
        let (by_basename, by_dir_component) = build_path_indices_from_files(&self.files);
        self.files_by_basename = by_basename;
        self.files_by_dir_component = by_dir_component;
    }

    fn insert_path_indices_for_path(&mut self, path: &str) {
        if let Some(basename) = basename_key(path) {
            insert_sorted_unique(self.files_by_basename.entry(basename).or_default(), path);
        }

        for component in dir_component_keys(path) {
            insert_sorted_unique(
                self.files_by_dir_component.entry(component).or_default(),
                path,
            );
        }
    }

    fn remove_path_indices_for_path(&mut self, path: &str) {
        if let Some(basename) = basename_key(path)
            && let Some(paths) = self.files_by_basename.get_mut(&basename)
        {
            remove_sorted_path(paths, path);
            if paths.is_empty() {
                self.files_by_basename.remove(&basename);
            }
        }

        for component in dir_component_keys(path) {
            if let Some(paths) = self.files_by_dir_component.get_mut(&component) {
                remove_sorted_path(paths, path);
                if paths.is_empty() {
                    self.files_by_dir_component.remove(&component);
                }
            }
        }
    }

    /// Returns where the current in-memory contents came from.
    pub fn load_source(&self) -> IndexLoadSource {
        self.load_source
    }

    /// Returns the current snapshot reconciliation state.
    pub fn snapshot_verify_state(&self) -> SnapshotVerifyState {
        self.snapshot_verify_state.clone()
    }

    /// Whether this index already holds exactly what `entry` would admit: a
    /// resident row with the entry's size and mtime second, or, for a
    /// metadata-terminal entry, the identical catalog row and no resident row.
    ///
    /// Reads the rows directly, not through [`Self::get_file`]: this is
    /// reconciliation bookkeeping, and `get_file` hides every restored row
    /// while snapshot verification runs, which made the watcher's fresh
    /// instance sweep re-admit a whole restored repository one file at a time.
    // ponytail: mtime is compared in whole seconds, the resolution rows store; a same-second, same-size edit needs the watcher event or the verify spot check.
    pub(crate) fn reflects_scouted_entry(&self, entry: &crate::domain::ScoutedEntry) -> bool {
        let Some(path) = entry.path.normalized_utf8.as_deref() else {
            return false;
        };
        match crate::live_index::single_file::catalog_terminal_disposition(&entry.decision) {
            Some(disposition) => {
                !self.files.contains_key(path)
                    && self.manifest_entries.contains(&catalog_entry_from_scout(
                        entry,
                        disposition,
                        None,
                    ))
            }
            None if matches!(entry.decision, crate::domain::ScoutDecision::Ingest { .. }) => {
                let mtime_secs = entry
                    .stamp
                    .modified_hint
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_secs());
                self.files.get(path).is_some_and(|row| {
                    row.byte_len == entry.stamp.size && Some(row.mtime_secs) == mtime_secs
                })
            }
            None => false,
        }
    }

    pub(crate) fn mark_snapshot_verify_running(&mut self, progress: SnapshotVerifyProgress) {
        if self.load_source == IndexLoadSource::SnapshotRestore {
            self.snapshot_verify_state = SnapshotVerifyState::Running(progress);
        }
    }

    pub(crate) fn mark_snapshot_verify_completed(&mut self, mismatched_paths: Vec<String>) {
        if self.load_source == IndexLoadSource::SnapshotRestore {
            self.snapshot_verify_state =
                SnapshotVerifyState::completed_with_mismatches(mismatched_paths);
        }
    }
}

fn basename_key(path: &str) -> Option<String> {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.to_ascii_lowercase())
}

fn dir_component_keys(path: &str) -> Vec<String> {
    let components: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|component| !component.is_empty())
        .collect();
    if components.len() <= 1 {
        return Vec::new();
    }

    let mut seen = HashSet::new();
    let mut keys = Vec::new();
    for component in &components[..components.len() - 1] {
        let key = component.to_ascii_lowercase();
        if seen.insert(key.clone()) {
            keys.push(key);
        }
    }
    keys.sort();
    keys
}

fn insert_sorted_unique(paths: &mut Vec<String>, path: &str) {
    match paths.binary_search_by(|existing| existing.as_str().cmp(path)) {
        Ok(_) => {}
        Err(pos) => paths.insert(pos, path.to_string()),
    }
}

fn remove_sorted_path(paths: &mut Vec<String>, path: &str) {
    if let Ok(pos) = paths.binary_search_by(|existing| existing.as_str().cmp(path)) {
        paths.remove(pos);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        FileOutcome, LanguageId, ReferenceKind, ReferenceRecord, SymbolKind, SymbolRecord,
    };
    use std::fs;
    use std::sync::Mutex as StdMutex;
    use tempfile::TempDir;

    static COUPLING_ENV_LOCK: StdMutex<()> = StdMutex::new(());

    /// A query map must not wait on admission work: park every indexing
    /// worker, then require `ordered_parallel_map` to finish while they stay
    /// parked. On a shared pool the map is an injected job no parked worker
    /// can pick up, so this would time out.
    #[test]
    fn ordered_parallel_map_runs_while_indexing_pool_is_saturated() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::time::Duration;

        let workers = indexing_thread_pool().current_num_threads();
        let parked = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let saturate = {
            let (parked, released) = (Arc::clone(&parked), Arc::clone(&released));
            std::thread::spawn(move || {
                indexing_thread_pool().install(|| {
                    (0..workers).into_par_iter().with_max_len(1).for_each(|_| {
                        parked.fetch_add(1, Ordering::SeqCst);
                        while !released.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    })
                })
            })
        };
        while parked.load(Ordering::SeqCst) < workers {
            std::thread::sleep(Duration::from_millis(1));
        }

        let (done_tx, done_rx) = mpsc::channel();
        let query = std::thread::spawn(move || {
            done_tx
                .send(ordered_parallel_map(&[1, 2, 3], |value| value * 2))
                .unwrap();
        });
        let outcome = done_rx.recv_timeout(Duration::from_secs(10));

        released.store(true, Ordering::SeqCst);
        saturate.join().unwrap();
        query.join().unwrap();
        assert_eq!(
            outcome.expect("query map waited on the saturated indexing pool"),
            vec![2, 4, 6]
        );
    }

    #[test]
    fn indexing_shares_one_worker_between_projects_without_reordering_files() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let entries: Vec<_> = (0..1024).collect();
        let small_finished = Arc::new(AtomicBool::new(false));
        let output = indexing_batches(&pool, &entries, |batch| {
            if batch[0] == 0 {
                let finished = Arc::clone(&small_finished);
                std::thread::scope(|scope| {
                    scope.spawn(|| pool.spawn(move || finished.store(true, Ordering::Release)));
                });
            }
            if batch.last() == entries.last() {
                assert!(small_finished.load(Ordering::Acquire));
            }
            batch.to_vec()
        });
        assert_eq!(output, entries);
    }

    #[cfg(feature = "server")]
    #[test]
    fn bound_write_binding_blocks_reset_publication_until_scope_ends() {
        use std::sync::mpsc;
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("source.rs"), b"pub fn source() {}\n").unwrap();
        let shared = LiveIndex::load(root.path()).unwrap();
        // The index binds the canonical root; a TEMP spelled with 8.3 short
        // names (Windows CI runners) differs from it only in spelling.
        let canonical_root = dunce::canonicalize(root.path()).unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let holder = Arc::clone(&shared);
        let hold = std::thread::spawn(move || {
            holder.with_bound_write_binding(|bound_root, _, _| {
                assert_eq!(bound_root, canonical_root);
                assert!(holder.write_mutex.try_lock().is_none());
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let resetting = Arc::clone(&shared);
        let reset = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            resetting.reset_to_empty();
            finished_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            finished_rx
                .recv_timeout(Duration::from_millis(100))
                .is_err()
        );
        release_tx.send(()).unwrap();
        hold.join().unwrap();
        finished_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        reset.join().unwrap();
        assert!(shared.read().indexed_root.is_none());
    }

    struct CouplingEnvGuard {
        previous: Option<String>,
    }

    #[allow(unsafe_code)] // test-only env guard serializes coupling flag mutation.
    impl CouplingEnvGuard {
        fn set(value: Option<&str>) -> Self {
            let previous =
                std::env::var(crate::live_index::coupling::lifecycle::COUPLING_FLAG_ENV).ok();
            // SAFETY: callers hold COUPLING_ENV_LOCK; relevant tests run single-threaded.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(
                        crate::live_index::coupling::lifecycle::COUPLING_FLAG_ENV,
                        value,
                    ),
                    None => std::env::remove_var(
                        crate::live_index::coupling::lifecycle::COUPLING_FLAG_ENV,
                    ),
                }
            }
            Self { previous }
        }
    }

    #[allow(unsafe_code)] // test-only env guard restores serialized coupling flag mutation.
    impl Drop for CouplingEnvGuard {
        fn drop(&mut self) {
            // SAFETY: callers hold COUPLING_ENV_LOCK; relevant tests run single-threaded.
            unsafe {
                match self.previous.as_deref() {
                    Some(value) => std::env::set_var(
                        crate::live_index::coupling::lifecycle::COUPLING_FLAG_ENV,
                        value,
                    ),
                    None => std::env::remove_var(
                        crate::live_index::coupling::lifecycle::COUPLING_FLAG_ENV,
                    ),
                }
            }
        }
    }

    fn runtime_canary() -> String {
        ["runtime", "-", "canary", "-", "segment"].concat()
    }

    fn dummy_symbol() -> SymbolRecord {
        let byte_range = (0, 10);
        SymbolRecord {
            name: "foo".to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range,
            item_byte_range: Some(byte_range),
            line_range: (0, 1),
            doc_byte_range: None,
        }
    }

    fn make_result(outcome: FileOutcome, symbols: Vec<SymbolRecord>) -> FileProcessingResult {
        FileProcessingResult {
            relative_path: "test.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("test.rs"),
            outcome,
            parse_diagnostic: None,
            symbols,
            byte_len: 42,
            content_hash: "abc123".to_string(),
            references: vec![],
            alias_map: std::collections::HashMap::new(),
        }
    }

    // --- IndexedFile::from_parse_result ---

    #[test]
    fn test_indexed_file_maps_processed_status() {
        let result = make_result(FileOutcome::Processed, vec![dummy_symbol()]);
        let indexed = IndexedFile::from_parse_result(result, b"fn foo() {}".to_vec());
        assert_eq!(indexed.parse_status, ParseStatus::Parsed);
        assert_eq!(indexed.symbols.len(), 1);
    }

    #[test]
    fn test_indexed_file_maps_partial_parse_keeps_symbols() {
        let result = make_result(
            FileOutcome::PartialParse {
                warning: "syntax error".to_string(),
            },
            vec![dummy_symbol()],
        );
        let indexed = IndexedFile::from_parse_result(result, b"fn bad(".to_vec());
        assert!(matches!(
            indexed.parse_status,
            ParseStatus::PartialParse { .. }
        ));
        assert_eq!(
            indexed.symbols.len(),
            1,
            "symbols kept even on partial parse"
        );
    }

    #[test]
    fn test_indexed_file_maps_failed_status_empty_symbols_content_preserved() {
        let result = make_result(
            FileOutcome::Failed {
                error: "parse failed".to_string(),
            },
            vec![],
        );
        let content = b"some content bytes".to_vec();
        let indexed = IndexedFile::from_parse_result(result, content.clone());
        assert!(matches!(indexed.parse_status, ParseStatus::Failed { .. }));
        assert!(indexed.symbols.is_empty(), "failed parse has no symbols");
        assert_eq!(
            indexed.content, content,
            "content bytes stored even on failure"
        );
    }

    // --- CircuitBreakerState ---

    #[test]
    fn test_circuit_breaker_does_not_trip_at_20pct_of_10_files() {
        // 20% of 10 = exactly threshold — NOT exceeded
        let cb = CircuitBreakerState::new(0.20);
        for _ in 0..8 {
            cb.record_success();
        }
        for i in 0..2 {
            cb.record_failure(&format!("file{i}.rs"), "error");
        }
        assert!(
            !cb.should_abort(),
            "2/10 = 20% should NOT trip (threshold not exceeded)"
        );
    }

    #[test]
    fn test_circuit_breaker_trips_at_30pct_of_10_files() {
        // 30% > 20% threshold — SHOULD trip
        let cb = CircuitBreakerState::new(0.20);
        for _ in 0..7 {
            cb.record_success();
        }
        for i in 0..3 {
            cb.record_failure(&format!("file{i}.rs"), "error");
        }
        assert!(cb.should_abort(), "3/10 = 30% should trip");
    }

    #[test]
    fn test_circuit_breaker_does_not_trip_on_tiny_repos() {
        // Fewer than 5 files processed — minimum-file guard must prevent tripping
        let cb = CircuitBreakerState::new(0.20);
        cb.record_failure("a.rs", "err");
        cb.record_failure("b.rs", "err");
        cb.record_failure("c.rs", "err");
        // 3 total, all failed — but < 5 minimum threshold
        assert!(
            !cb.should_abort(),
            "< 5 files processed: circuit breaker must not trip"
        );
    }

    #[test]
    fn test_circuit_breaker_threshold_configurable() {
        // Use a strict threshold of 0.10 (10%)
        let cb = CircuitBreakerState::new(0.10);
        for _ in 0..9 {
            cb.record_success();
        }
        cb.record_failure("file.rs", "error");
        // 1/10 = 10% = threshold, NOT exceeded
        assert!(!cb.should_abort(), "10% == threshold, not exceeded");

        // Now one more failure puts it at 2/11 ~ 18.2% > 10% — but we add 1 more success first
        let cb2 = CircuitBreakerState::new(0.10);
        for _ in 0..8 {
            cb2.record_success();
        }
        for i in 0..2 {
            cb2.record_failure(&format!("file{i}.rs"), "error");
        }
        // 2/10 = 20% > 10% threshold
        assert!(cb2.should_abort(), "20% > 10% threshold should trip");
    }

    // --- LiveIndex::load ---

    fn write_file(dir: &Path, name: &str, content: &str) {
        let path = dir.join(name);
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    // ── Reload commit-point carry (P1-04) ───────────────────────────────────
    mod reload_commit_carry {
        use super::*;

        fn indexed_file_with_hash(path: &str, body: &[u8], content_hash: &str) -> IndexedFile {
            let mut file = make_indexed_file_for_mutation(path);
            file.content = body.to_vec();
            file.byte_len = body.len() as u64;
            file.content_hash = content_hash.to_string();
            file
        }

        #[test]
        fn carries_post_watermark_admission_absent_from_candidate() {
            let tmp = TempDir::new().unwrap();
            write_file(tmp.path(), "src/base.rs", "fn base() {}\n");
            let shared = LiveIndex::load(tmp.path()).unwrap();
            let watermark = shared.read().as_ref().clone();
            let mut candidate = {
                let data =
                    LiveIndex::build_reload_data(tmp.path()).expect("reload data should build");
                LiveIndex::from_reload_data(data)
            };
            assert!(
                !candidate.files.contains_key("src/watcher_admitted.rs"),
                "precondition: candidate built from disk must not yet include the watcher file"
            );

            let mut current = watermark.clone();
            current.update_file(
                "src/watcher_admitted.rs".to_string(),
                indexed_file_with_hash(
                    "src/watcher_admitted.rs",
                    b"fn watcher_admitted() {}\n",
                    "watcher_hash",
                ),
            );

            merge_post_watermark_live_admissions(&watermark, &current, &mut candidate)
                .expect("carry should succeed for an absent post-watermark admission");

            assert!(
                candidate.get_file("src/watcher_admitted.rs").is_some(),
                "post-watermark live admission must survive reload commit"
            );
        }

        #[test]
        fn fails_closed_when_candidate_would_overwrite_post_watermark_live_mutation() {
            let tmp = TempDir::new().unwrap();
            write_file(tmp.path(), "src/stale.rs", "fn stale_v1() {}\n");
            let shared = LiveIndex::load(tmp.path()).unwrap();
            let watermark = shared.read().as_ref().clone();
            let mut candidate = {
                let data =
                    LiveIndex::build_reload_data(tmp.path()).expect("reload data should build");
                LiveIndex::from_reload_data(data)
            };

            let mut current = watermark.clone();
            current.update_file(
                "src/stale.rs".to_string(),
                indexed_file_with_hash("src/stale.rs", b"fn stale_v2() {}\n", "hash_v2"),
            );
            let candidate_hash = candidate
                .get_file("src/stale.rs")
                .expect("precondition: candidate contains stale.rs")
                .content_hash
                .clone();

            let error = merge_post_watermark_live_admissions(&watermark, &current, &mut candidate)
                .expect_err("conflicting post-watermark mutation must fail closed");
            assert!(
                error
                    .to_string()
                    .contains("conflicts with the disk-built candidate"),
                "unexpected error: {error:#}"
            );
            assert_eq!(
                candidate
                    .get_file("src/stale.rs")
                    .expect("candidate file must remain present")
                    .content_hash,
                candidate_hash,
                "candidate must remain unchanged on refusal"
            );
        }
    }

    // ── Reload path admission tiering (index_folder) ──────────────────────
    //
    // Regression tests for the unified admission pipeline: `build_reload_data`
    // (the reload / `index_folder` path) must run the SAME admission gate as
    // `LiveIndex::load`, so Tier-2/3 files are recorded in `skipped_files` and
    // `tier_counts()` is correct after a reload — not the old structural
    // `N/0/0`.
    mod reload_admission_tiering {
        use super::*;
        use crate::domain::index::SkipReason;

        /// Build a fresh in-memory index by running the reload pipeline over
        /// `root`, mirroring exactly what `SharedIndexHandle::reload` does
        /// (`build_reload_data` then `apply_reload_data`).
        fn reload_index(root: &Path) -> LiveIndex {
            let data = LiveIndex::build_reload_data(root).expect("reload should succeed");
            let mut index = LiveIndex::empty_live_index();
            index.apply_reload_data(data);
            index
        }

        #[test]
        fn reload_demotes_lockfile_to_tier2_with_dependency_lockfile_reason() {
            let tmp = TempDir::new().unwrap();
            // One normal source file (Tier 1) and one dependency lockfile that
            // must be demoted to Tier 2 metadata-only.
            write_file(tmp.path(), "src/main.rs", "fn main() {}\n");
            write_file(
                tmp.path(),
                "package-lock.json",
                "{ \"name\": \"x\", \"lockfileVersion\": 3, \"packages\": {} }\n",
            );

            let index = reload_index(tmp.path());

            // The lockfile must NOT be a Tier-1 indexed file.
            assert!(
                !index.files.contains_key("package-lock.json"),
                "lockfile must not be parsed/indexed on reload; files = {:?}",
                index.files.keys().collect::<Vec<_>>()
            );
            assert!(
                index.files.contains_key("src/main.rs"),
                "normal source must still be indexed on reload"
            );

            // It MUST appear in skipped_files with the lockfile skip reason.
            let lockfile_skip = index
                .compatibility_skipped_files()
                .into_iter()
                .find(|sf| sf.path.replace('\\', "/") == "package-lock.json")
                .expect("lockfile must be recorded in skipped_files on reload");
            assert_eq!(
                lockfile_skip.tier(),
                AdmissionTier::MetadataOnly,
                "lockfile must be Tier-2 metadata-only"
            );
            assert_eq!(
                lockfile_skip.reason(),
                Some(SkipReason::DependencyLockfile),
                "lockfile skip reason must be DependencyLockfile"
            );

            // tier_counts() must report (1 indexed, 1 metadata-only, 0 hard-skip).
            assert_eq!(
                index.tier_counts(),
                (1, 1, 0),
                "reload tier counts must be (tier1=1, tier2=1, tier3=0)"
            );
        }

        #[test]
        fn reload_demotes_oversized_text_file_to_tier2_size_threshold() {
            let tmp = TempDir::new().unwrap();
            // A normal source file (Tier 1) plus a >1MB text file. The big file
            // has a recognized extension (.json), so this proves general
            // size-based admission — not just the lockfile special case — now
            // works on the reload path.
            write_file(tmp.path(), "src/lib.rs", "pub fn helper() -> i32 { 42 }\n");
            // METADATA_ONLY_BYTES is 1 MiB; 1.5 MiB clears it comfortably.
            let big = "x".repeat(1_500_000);
            write_file(tmp.path(), "data/big.json", &big);

            let index = reload_index(tmp.path());

            assert!(
                !index.files.contains_key("data/big.json"),
                "oversized file must not be parsed/indexed on reload"
            );
            assert!(
                index.files.contains_key("src/lib.rs"),
                "normal source must still be indexed on reload"
            );

            let big_skip = index
                .compatibility_skipped_files()
                .into_iter()
                .find(|sf| sf.path.replace('\\', "/") == "data/big.json")
                .expect("oversized file must be recorded in skipped_files on reload");
            assert_eq!(big_skip.tier(), AdmissionTier::MetadataOnly);
            assert_eq!(
                big_skip.reason(),
                Some(SkipReason::SizeThreshold),
                "oversized file skip reason must be SizeThreshold"
            );

            assert_eq!(
                index.tier_counts(),
                (1, 1, 0),
                "reload tier counts must be (tier1=1, tier2=1, tier3=0)"
            );
        }
    }

    #[test]
    fn test_live_index_load_valid_files_produces_ready_state() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "a.rs", "fn alpha() {}");
        write_file(tmp.path(), "b.py", "def beta(): pass");
        write_file(tmp.path(), "c.js", "function gamma() {}");
        write_file(tmp.path(), "d.ts", "function delta(): void {}");
        write_file(tmp.path(), "e.go", "package main\nfunc epsilon() {}");

        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        assert!(
            !index.cb_state.is_tripped(),
            "valid files should not trip circuit breaker"
        );
        assert_eq!(index.file_count(), 5);
        assert_eq!(index.load_source(), IndexLoadSource::FreshLoad);
        assert_eq!(
            index.snapshot_verify_state(),
            SnapshotVerifyState::NotNeeded
        );
    }

    #[test]
    fn coupling_store_accessor_is_none_when_flag_unset() {
        let _lock = COUPLING_ENV_LOCK.lock().unwrap();
        let _env = CouplingEnvGuard::set(None);
        let tmp = TempDir::new().unwrap();
        git2::Repository::init(tmp.path()).unwrap();
        write_file(tmp.path(), "src/lib.rs", "pub fn alpha() {}");

        let project_state =
            crate::domain::ProjectStateDir::new(tmp.path().join(crate::paths::SYMFORGE_DIR_NAME));
        let placement = crate::domain::StatePlacement::ProjectLocal {
            directory: project_state.clone(),
        };
        let shared = LiveIndex::load_for_state_placement(tmp.path(), &placement).unwrap();
        let db_path = crate::live_index::coupling::lifecycle::coupling_db_path(&project_state);
        assert!(shared.read().coupling_store().is_none());
        assert!(
            !db_path.exists(),
            "flag-off load must not create the coupling database"
        );
    }

    #[test]
    fn coupling_store_accessor_is_some_when_flag_enabled_for_git_workspace() {
        let _lock = COUPLING_ENV_LOCK.lock().unwrap();
        let _env = CouplingEnvGuard::set(Some("1"));
        let tmp = TempDir::new().unwrap();
        git2::Repository::init(tmp.path()).unwrap();
        write_file(tmp.path(), "src/lib.rs", "pub fn alpha() {}");

        let project_state =
            crate::domain::ProjectStateDir::new(tmp.path().join(crate::paths::SYMFORGE_DIR_NAME));
        let placement = crate::domain::StatePlacement::ProjectLocal {
            directory: project_state,
        };
        let shared = LiveIndex::load_for_state_placement(tmp.path(), &placement).unwrap();
        let index = shared.read();
        let store = index
            .coupling_store()
            .expect("flag-on git workspace should expose coupling store");
        assert_eq!(
            store.schema_version().unwrap(),
            crate::live_index::coupling::schema::CURRENT_SCHEMA_VERSION
        );
    }

    #[test]
    fn test_live_index_load_circuit_breaker_not_tripped_with_all_languages() {
        // All 16 languages now parse successfully (tree-sitter 0.26 + ABI-compatible grammars).
        // A mix of language files should not trip the circuit breaker.
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "a.rs", "fn alpha() {}");
        write_file(tmp.path(), "b.py", "def beta(): pass");
        write_file(tmp.path(), "c.js", "function gamma() {}");
        // Swift, PHP, Perl now parse successfully — CB should not trip
        write_file(tmp.path(), "x.swift", "class A {}");
        write_file(tmp.path(), "y.php", "<?php class B {}");
        write_file(tmp.path(), "z.pl", "sub greet { print \"hi\"; }");

        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        assert!(
            !index.cb_state.is_tripped(),
            "all-parseable files should not trip circuit breaker"
        );
    }

    #[test]
    fn test_live_index_file_count() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "a.rs", "fn a() {}");
        write_file(tmp.path(), "b.rs", "fn b() {}");
        write_file(tmp.path(), "c.rs", "fn c() {}");

        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        assert_eq!(index.file_count(), 3);
    }

    // --- InflightByteBudget (Finding 2: peak-concurrent read footprint) ---

    static INFLIGHT_ENV_LOCK: StdMutex<()> = StdMutex::new(());

    struct InflightEnvGuard {
        previous: Option<String>,
    }

    #[allow(unsafe_code)] // test-only env guard; callers hold INFLIGHT_ENV_LOCK.
    impl InflightEnvGuard {
        fn set(value: Option<&str>) -> Self {
            let previous = std::env::var(MAX_INFLIGHT_BYTES_ENV).ok();
            // SAFETY: callers hold INFLIGHT_ENV_LOCK; tests run single-threaded.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(MAX_INFLIGHT_BYTES_ENV, value),
                    None => std::env::remove_var(MAX_INFLIGHT_BYTES_ENV),
                }
            }
            Self { previous }
        }
    }

    #[allow(unsafe_code)] // test-only env guard restores the serialized flag.
    impl Drop for InflightEnvGuard {
        fn drop(&mut self) {
            // SAFETY: callers hold INFLIGHT_ENV_LOCK; tests run single-threaded.
            unsafe {
                match self.previous.as_deref() {
                    Some(value) => std::env::set_var(MAX_INFLIGHT_BYTES_ENV, value),
                    None => std::env::remove_var(MAX_INFLIGHT_BYTES_ENV),
                }
            }
        }
    }

    #[test]
    fn stable_read_refuses_over_ceiling_before_allocation() {
        struct PanicStableReadAccess;

        impl StableReadAccess for PanicStableReadAccess {
            fn first_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                panic!("over-ceiling input must be rejected before allocation/read")
            }

            fn second_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                panic!("over-ceiling input must be rejected before allocation/read")
            }
        }

        let scout_stamp = crate::domain::FileStamp {
            size: 2_048,
            created_hint: None,
            modified_hint: None,
            platform_id: None,
        };
        let outcome = stable_read_with_access(
            Path::new("oversized.rs"),
            &scout_stamp,
            StableReadLimits {
                per_file_bytes: 1_024,
                inflight_bytes: 4_096,
            },
            &PanicStableReadAccess,
        );

        assert!(matches!(
            outcome,
            StableReadOutcome::HardSkip {
                reason: HardSkipReason::PerFileCeiling
            }
        ));
    }

    #[test]
    fn read_larger_than_inflight_budget_is_terminal_hard_skip() {
        struct PanicOverInflightAccess;

        impl StableReadAccess for PanicOverInflightAccess {
            fn first_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                panic!("over-inflight input must be rejected before allocation/read")
            }

            fn second_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                panic!("over-inflight input must be rejected before allocation/read")
            }
        }

        let stamp = crate::domain::FileStamp {
            size: 2_048,
            created_hint: None,
            modified_hint: None,
            platform_id: None,
        };
        let outcome = stable_read_with_access(
            Path::new("over-inflight.rs"),
            &stamp,
            StableReadLimits {
                per_file_bytes: 4_096,
                inflight_bytes: 1_024,
            },
            &PanicOverInflightAccess,
        );

        assert!(matches!(
            outcome,
            StableReadOutcome::HardSkip {
                reason: HardSkipReason::PerFileCeiling
            }
        ));
    }

    #[test]
    fn stable_read_rejects_changed_manifest_stamp() {
        use std::cell::Cell;

        struct ChangedStampAccess<'a> {
            first_calls: &'a Cell<usize>,
            second_calls: &'a Cell<usize>,
            first: StableReadPass,
        }

        impl StableReadAccess for ChangedStampAccess<'_> {
            fn first_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                self.first_calls.set(self.first_calls.get() + 1);
                Ok(self.first.clone())
            }

            fn second_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                self.second_calls.set(self.second_calls.get() + 1);
                panic!("changed first-pass stamp must reject before the second read")
            }
        }

        let scout_stamp = crate::domain::FileStamp {
            size: 4,
            created_hint: None,
            modified_hint: Some(std::time::UNIX_EPOCH),
            platform_id: None,
        };
        let changed_stamp = crate::domain::FileStamp {
            modified_hint: Some(std::time::UNIX_EPOCH + Duration::from_secs(1)),
            ..scout_stamp.clone()
        };
        let first_calls = Cell::new(0);
        let second_calls = Cell::new(0);
        let access = ChangedStampAccess {
            first_calls: &first_calls,
            second_calls: &second_calls,
            first: StableReadPass {
                bytes: Some(b"same".to_vec()),
                length: 4,
                hash: crate::hash::digest(b"same"),
                handle_before: changed_stamp.clone(),
                handle_after: changed_stamp.clone(),
                path_after: changed_stamp,
            },
        };

        let outcome = stable_read_with_access(
            Path::new("changed.rs"),
            &scout_stamp,
            StableReadLimits {
                per_file_bytes: 1_024,
                inflight_bytes: 1_024,
            },
            &access,
        );

        assert!(matches!(outcome, StableReadOutcome::UnstableDuringRead));
        assert_eq!(first_calls.get(), 1);
        assert_eq!(
            second_calls.get(),
            0,
            "changed scout/open-handle state must short-circuit the second pass"
        );
    }

    #[test]
    fn read_failure_retains_unreadable_disposition() {
        use std::cell::Cell;

        struct FailingReadAccess<'a> {
            first_calls: &'a Cell<usize>,
            second_calls: &'a Cell<usize>,
        }

        impl StableReadAccess for FailingReadAccess<'_> {
            fn first_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                self.first_calls.set(self.first_calls.get() + 1);
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected read refusal",
                )
                .into())
            }

            fn second_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                self.second_calls.set(self.second_calls.get() + 1);
                panic!("failed first read must not attempt a second pass")
            }
        }

        let stamp = crate::domain::FileStamp {
            size: 4,
            created_hint: None,
            modified_hint: None,
            platform_id: None,
        };
        let first_calls = Cell::new(0);
        let second_calls = Cell::new(0);
        let access = FailingReadAccess {
            first_calls: &first_calls,
            second_calls: &second_calls,
        };

        let outcome = stable_read_with_access(
            Path::new("locked.rs"),
            &stamp,
            StableReadLimits {
                per_file_bytes: 1_024,
                inflight_bytes: 1_024,
            },
            &access,
        );

        assert!(matches!(
            outcome,
            StableReadOutcome::Unreadable {
                stage: crate::domain::AccessStage::FullRead,
                kind: crate::domain::AccessErrorKind::PermissionDenied,
                ..
            }
        ));
        assert_eq!(first_calls.get(), 1);
        assert_eq!(second_calls.get(), 0);
    }

    #[test]
    fn stable_read_double_pass_rejects_same_stamp_torn_write() {
        struct ScriptedStableReadAccess {
            first: StableReadPass,
            second: StableReadPass,
        }

        impl StableReadAccess for ScriptedStableReadAccess {
            fn first_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                Ok(self.first.clone())
            }

            fn second_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                Ok(self.second.clone())
            }
        }

        let stamp = crate::domain::FileStamp {
            size: 4,
            created_hint: None,
            modified_hint: Some(std::time::UNIX_EPOCH),
            platform_id: None,
        };
        let pass = |bytes: Option<Vec<u8>>, payload: &[u8]| StableReadPass {
            bytes,
            length: 4,
            hash: crate::hash::digest(payload),
            handle_before: stamp.clone(),
            handle_after: stamp.clone(),
            path_after: stamp.clone(),
        };
        let limits = StableReadLimits {
            per_file_bytes: 1_024,
            inflight_bytes: 1_024,
        };

        let accepted = stable_read_with_access(
            Path::new("stable.rs"),
            &stamp,
            limits,
            &ScriptedStableReadAccess {
                first: pass(Some(b"same".to_vec()), b"same"),
                second: pass(None, b"same"),
            },
        );
        assert!(matches!(
            accepted,
            StableReadOutcome::Accepted { ref bytes, hash }
                if bytes == b"same" && hash == crate::hash::digest(b"same")
        ));

        let torn = stable_read_with_access(
            Path::new("torn.rs"),
            &stamp,
            limits,
            &ScriptedStableReadAccess {
                first: pass(Some(b"same".to_vec()), b"same"),
                second: pass(None, b"torn"),
            },
        );
        assert!(matches!(torn, StableReadOutcome::UnstableDuringRead));
    }

    /// Spec 036 T025 / FR-037: file-access faults injected beside
    /// `StableReadAccess`, each checked for its classified outcome.
    mod os_fault_injection {
        use super::*;
        use crate::discovery::os_response::{
            AccessFailure, CALL_RETRY_BUDGET, OsClass, RetryBudget,
        };
        use std::cell::{Cell, RefCell};
        use std::collections::VecDeque;

        /// Sharing violation on Windows, EBUSY on unix: transient on both.
        const IN_USE: i32 = if cfg!(windows) { 32 } else { 16 };

        fn stamp() -> crate::domain::FileStamp {
            crate::domain::FileStamp {
                size: 4,
                created_hint: None,
                modified_hint: Some(std::time::UNIX_EPOCH),
                platform_id: None,
            }
        }

        fn pass(bytes: Option<Vec<u8>>) -> StableReadPass {
            StableReadPass {
                bytes,
                length: 4,
                hash: crate::hash::digest(b"same"),
                handle_before: stamp(),
                handle_after: stamp(),
                path_after: stamp(),
            }
        }

        fn failure(code: i32, nt_status: Option<u32>) -> AccessFailure {
            AccessFailure {
                error: std::io::Error::from_raw_os_error(code),
                nt_status,
            }
        }

        /// First passes follow `script`, then repeat `then`; second passes succeed.
        struct Scripted {
            script: RefCell<VecDeque<Result<StableReadPass, AccessFailure>>>,
            then: fn() -> Result<StableReadPass, AccessFailure>,
            first_calls: Cell<usize>,
        }

        impl Scripted {
            fn new(
                script: Vec<Result<StableReadPass, AccessFailure>>,
                then: fn() -> Result<StableReadPass, AccessFailure>,
            ) -> Self {
                Self {
                    script: RefCell::new(script.into()),
                    then,
                    first_calls: Cell::new(0),
                }
            }
        }

        impl StableReadAccess for Scripted {
            fn first_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                self.first_calls.set(self.first_calls.get() + 1);
                self.script
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(|| (self.then)())
            }

            fn second_pass(
                &self,
                _path: &Path,
                _max_bytes: usize,
            ) -> Result<StableReadPass, AccessFailure> {
                Ok(pass(None))
            }
        }

        fn limits() -> StableReadLimits {
            StableReadLimits {
                per_file_bytes: 1_024,
                inflight_bytes: 1_024,
            }
        }

        fn read(access: &Scripted, budget: &RetryBudget) -> StableReadOutcome {
            stable_read_with_budget(Path::new("injected.rs"), &stamp(), limits(), access, budget)
        }

        fn class_of(outcome: &StableReadOutcome) -> Option<OsClass> {
            match outcome {
                StableReadOutcome::Unreadable { cause, .. } => Some(cause.class),
                _ => None,
            }
        }

        #[test]
        fn sharing_violation_then_success_is_retried() {
            let access = Scripted::new(vec![Err(failure(IN_USE, None))], || {
                Ok(pass(Some(b"same".to_vec())))
            });
            let outcome = read(&access, &RetryBudget::new(CALL_RETRY_BUDGET));
            assert!(
                matches!(outcome, StableReadOutcome::Accepted { ref bytes, .. } if bytes == b"same"),
                "a transient failure followed by success is retried: {outcome:?}"
            );
            assert_eq!(access.first_calls.get(), 2);

            // Control: with no budget left the same failure is reported, not retried.
            let exhausted = Scripted::new(vec![Err(failure(IN_USE, None))], || {
                Ok(pass(Some(b"same".to_vec())))
            });
            let outcome = read(&exhausted, &RetryBudget::new(Duration::ZERO));
            assert_eq!(class_of(&outcome), Some(OsClass::InUse));
            assert_eq!(exhausted.first_calls.get(), 1);
        }

        /// One indexed file `a.rs` in a fresh index: no content stamp, so a
        /// comparison reads the file after its stat.
        fn indexed_file() -> (tempfile::TempDir, SharedIndex) {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.rs"), "pub fn a() {}\n").unwrap();
            let shared = LiveIndex::load(dir.path()).unwrap();
            (dir, shared)
        }

        /// The answer check of an answer citing `a.rs`, through the shared
        /// comparison, re-index and publication lane.
        fn check_of_a(
            dir: &tempfile::TempDir,
            shared: &SharedIndex,
        ) -> crate::index_lifecycle::guidance::freshen::AnswerCheck {
            use crate::index_lifecycle::guidance::freshen::{
                AnswerDisk, Claim, Rendered, answer_checked,
            };
            let authority =
                crate::live_index::index_lifecycle::activation::project_source_authority(
                    dir.path(),
                );
            let disk = AnswerDisk {
                shared,
                expected_gen: shared.current_project_generation(),
                repo_root: dir.path(),
                authority: &authority,
                may_reindex: true,
                scope: None,
            };
            // Like a tool, the answer cites `a.rs` while the publication it
            // answers from holds it.
            let (_, _, check) = answer_checked(
                Ok(disk),
                || shared.read().get_file("a.rs").is_some(),
                |holds_a, _| Rendered {
                    answer: (),
                    cited: if *holds_a {
                        vec!["a.rs".to_string()]
                    } else {
                        Vec::new()
                    },
                    claim: Claim::Rows,
                },
                || {},
            );
            check
        }

        /// A file that vanishes between the stat and the read is a removal
        /// the index publishes, never a file left "not confirmed".
        #[test]
        fn file_vanishing_between_stat_and_read_is_removed() {
            let (dir, shared) = indexed_file();
            let path = dir.path().join("a.rs");
            crate::live_index::single_file::compare_faults::AFTER_STAT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || std::fs::remove_file(path).unwrap()));
            });
            let check = check_of_a(&dir, &shared);
            assert!(
                shared.read().get_file("a.rs").is_none(),
                "the vanished file is removed from the index"
            );
            assert!(
                check.notes(false).is_empty(),
                "a confirmed removal is no unconfirmed file: {check:?}"
            );
        }

        /// An unknown raw OS code reaches the answer as the not-confirmed
        /// line carrying the code, and the index keeps its row.
        #[test]
        fn unknown_raw_code_names_the_file_with_the_code() {
            let (dir, shared) = indexed_file();
            let before = crate::discovery::os_response::unknown_code_count();
            crate::live_index::single_file::compare_faults::STAT_ERROR
                .with(|code| code.set(Some(777_123)));
            let check = check_of_a(&dir, &shared);
            crate::live_index::single_file::compare_faults::STAT_ERROR.with(|code| code.set(None));
            let notes = check.notes(false);
            assert!(
                notes.starts_with("Not confirmed against disk: a.rs (unrecognised error:")
                    && notes.contains("777123"),
                "{notes}"
            );
            assert!(crate::discovery::os_response::unknown_code_count() > before);
            assert!(
                shared.read().get_file("a.rs").is_some(),
                "an unconfirmed file is not removed"
            );
        }

        /// Windows delete-pending, made with the legacy (non-POSIX) delete
        /// disposition so the name stays visible while a handle is open, is
        /// classified at the failure site through the real access layer.
        #[cfg(windows)]
        #[test]
        // Test-only FFI: the legacy delete disposition has no std API, and
        // only it keeps a delete-pending name visible to the access layer.
        #[allow(unsafe_code)]
        fn delete_pending_is_captured_at_the_failure_site() {
            use std::os::windows::fs::OpenOptionsExt;
            use std::os::windows::io::AsRawHandle;
            #[repr(C)]
            struct FileDispositionInfo {
                delete_file: u8,
            }
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetFileInformationByHandle(
                    file: *mut std::ffi::c_void,
                    class: i32,
                    info: *const std::ffi::c_void,
                    size: u32,
                ) -> i32;
            }
            const DELETE: u32 = 0x0001_0000;
            const GENERIC_READ: u32 = 0x8000_0000;
            const SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
            const FILE_DISPOSITION_INFO_CLASS: i32 = 4;
            let (dir, shared) = indexed_file();
            let handle = std::fs::OpenOptions::new()
                .access_mode(DELETE | GENERIC_READ)
                .share_mode(SHARE_ALL)
                .open(dir.path().join("a.rs"))
                .unwrap();
            let info = FileDispositionInfo { delete_file: 1 };
            // SAFETY: `handle` is an open file handle with DELETE access for
            // the whole call, and `info` is a live FILE_DISPOSITION_INFO of the
            // size passed.
            let marked = unsafe {
                SetFileInformationByHandle(
                    handle.as_raw_handle(),
                    FILE_DISPOSITION_INFO_CLASS,
                    std::ptr::from_ref(&info).cast(),
                    std::mem::size_of::<FileDispositionInfo>() as u32,
                )
            };
            assert_ne!(marked, 0, "control: the file is marked for deletion");
            let check = check_of_a(&dir, &shared);
            drop(handle);
            let notes = check.notes(false);
            assert!(
                notes.starts_with("Not confirmed against disk: a.rs (pending deletion"),
                "{notes}"
            );
        }

        /// The unix counterpart: unlinking a file another process holds open
        /// removes its name at once, so the answer records a removal.
        #[cfg(not(windows))]
        #[test]
        fn unlinked_open_file_is_removed() {
            let (dir, shared) = indexed_file();
            let held = std::fs::File::open(dir.path().join("a.rs")).unwrap();
            std::fs::remove_file(dir.path().join("a.rs")).unwrap();
            let check = check_of_a(&dir, &shared);
            drop(held);
            assert!(shared.read().get_file("a.rs").is_none());
            assert!(check.notes(false).is_empty(), "{check:?}");
        }

        #[test]
        fn many_failing_files_share_one_call_budget() {
            const FILES: usize = 40;
            let budget = RetryBudget::new(CALL_RETRY_BUDGET);
            let started = std::time::Instant::now();
            let mut attempts = 0;
            for _ in 0..FILES {
                let access = Scripted::new(vec![], || Err(failure(IN_USE, None)));
                let outcome = read(&access, &budget);
                assert_eq!(class_of(&outcome), Some(OsClass::InUse));
                attempts += access.first_calls.get();
            }
            let elapsed = started.elapsed();
            // Wall-clock ceiling is load-tolerant: a descheduled thread may
            // overshoot the 1 s shared deadline; 40 per-file budgets would
            // take at least 40 s, so 10 s still proves one shared budget.
            assert!(
                elapsed < CALL_RETRY_BUDGET + Duration::from_secs(9),
                "{FILES} failing files took {elapsed:?}, over the shared call-budget ceiling"
            );
            assert!(
                attempts > FILES || elapsed >= CALL_RETRY_BUDGET,
                "control: transient failures were retried while the budget lasted"
            );
        }
    }

    #[test]
    fn filesystem_stable_read_accepts_unchanged_bytes_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exact.rs");
        let expected = b"fn exact() {\r\n    println!(\"byte exact\");\r\n}\r\n";
        std::fs::write(&path, expected).unwrap();
        let stamp = file_stamp_from_metadata(&std::fs::metadata(&path).unwrap());

        let outcome = stable_read_with_retries(
            &path,
            &stamp,
            StableReadLimits {
                per_file_bytes: crate::domain::index::HARD_SKIP_BYTES,
                inflight_bytes: crate::domain::index::HARD_SKIP_BYTES,
            },
            &FilesystemStableReadAccess,
        );

        assert!(matches!(
            outcome,
            StableReadOutcome::Accepted { bytes, hash }
                if bytes == expected && hash == crate::hash::digest(expected)
        ));
    }

    #[test]
    fn outbound_link_read_pass_refuses_link_and_reads_regular_file() {
        const SECRET: &str = "OUTBOUND_LINK_SECRET_7f3a9c2e";
        const PLAIN: &str = "OUTBOUND_LINK_PLAIN_ok";
        let dir = tempfile::tempdir().unwrap();
        let regular = dir.path().join("plain.rs");
        std::fs::write(&regular, format!("fn plain() {{ let _ = \"{PLAIN}\"; }}\n")).unwrap();
        let stamp = file_stamp_from_metadata(&std::fs::symlink_metadata(&regular).unwrap());
        let accepted =
            FilesystemStableReadAccess::read_pass(&regular, 4096, true).expect("regular");
        assert!(
            accepted
                .bytes
                .as_deref()
                .is_some_and(|bytes| String::from_utf8_lossy(bytes).contains(PLAIN)),
            "ordinary file must still be readable"
        );
        let _ = stamp;

        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), format!("{SECRET}\n")).unwrap();
        #[cfg(unix)]
        {
            let link = dir.path().join("outbound_link.txt");
            std::os::unix::fs::symlink(outside.path().join("secret.txt"), &link).unwrap();
            let err = FilesystemStableReadAccess::read_pass(&link, 4096, true)
                .expect_err("leaf symlink must be refused")
                .error;
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            assert!(!err.to_string().contains(SECRET));
        }
        #[cfg(windows)]
        {
            let junction = dir.path().join("junc");
            let status = crate::process_util::hidden_command("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(outside.path())
                .output()
                .expect("mklink runs");
            assert!(
                status.status.success(),
                "mklink /J failed: {}",
                String::from_utf8_lossy(&status.stderr)
            );
            let err = FilesystemStableReadAccess::read_pass(&junction, 4096, true)
                .expect_err("a junction is not a regular file")
                .error;
            assert!(!err.to_string().contains(SECRET));
        }
    }

    #[test]
    fn inflight_budget_releases_on_permit_drop() {
        let budget = Arc::new(InflightByteBudget::new(1000));
        assert_eq!(budget.available_bytes(), 1000);

        let permit_a = budget.acquire(400);
        assert_eq!(budget.available_bytes(), 600);

        let permit_b = budget.acquire(600);
        assert_eq!(budget.available_bytes(), 0);

        drop(permit_a);
        assert_eq!(budget.available_bytes(), 400);

        drop(permit_b);
        assert_eq!(budget.available_bytes(), 1000);
    }

    #[test]
    fn inflight_permit_releases_at_staged_handoff_without_deadlock() {
        let inflight = Arc::new(InflightByteBudget::new(4));
        let staged = StagedContentAccounting::new(8);

        let first = inflight.acquire(4);
        assert_eq!(inflight.available_bytes(), 0);
        assert!(staged.handoff(4, Some(first)));
        assert_eq!(staged.used_bytes(), 4);
        assert_eq!(inflight.available_bytes(), 4);

        // This immediate second acquisition would deadlock if the first permit
        // remained attached to bytes already owned by the staged index.
        let second = inflight.acquire(4);
        assert_eq!(inflight.available_bytes(), 0);
        assert!(staged.handoff(4, Some(second)));
        assert_eq!(staged.used_bytes(), 8);
        assert_eq!(inflight.available_bytes(), 4);
    }

    #[test]
    fn staged_handoff_reserves_under_ceiling_and_refuses_over_it() {
        let staged = StagedContentAccounting::new(8);
        assert!(staged.handoff(8, None));
        assert_eq!(staged.used_bytes(), 8);
        assert!(!staged.handoff(1, None));
        assert_eq!(staged.used_bytes(), 8);
    }

    #[test]
    fn inflight_budget_clamps_oversized_request_to_total() {
        // A request larger than the whole budget must not deadlock: it is
        // clamped to the total so the file still reads (alone) and is admitted.
        let budget = Arc::new(InflightByteBudget::new(256));
        let permit = budget.acquire(10_000_000);
        assert_eq!(budget.available_bytes(), 0, "clamped to the full budget");
        drop(permit);
        assert_eq!(budget.available_bytes(), 256);
    }

    #[test]
    fn inflight_budget_zero_total_does_not_deadlock() {
        // A zero/garbage budget is clamped to at least 1 byte so acquisition
        // always makes progress rather than blocking forever.
        let budget = Arc::new(InflightByteBudget::new(0));
        assert!(budget.available_bytes() >= 1);
        let permit = budget.acquire(123);
        drop(permit);
        assert!(budget.available_bytes() >= 1);
    }

    #[test]
    fn inflight_budget_blocks_until_capacity_frees() {
        use std::sync::mpsc;
        use std::thread;

        // Budget only fits one large file at a time. A second acquirer must
        // block until the first releases — proving the peak bound is enforced,
        // not merely advisory.
        let budget = Arc::new(InflightByteBudget::new(512 * 1024));
        let first = budget.acquire(512 * 1024);
        assert_eq!(budget.available_bytes(), 0);

        let (tx, rx) = mpsc::channel();
        let budget_clone = Arc::clone(&budget);
        let waiter = thread::spawn(move || {
            let _permit = budget_clone.acquire(512 * 1024);
            tx.send(()).expect("send acquisition signal");
            // Hold briefly so the main thread can observe the depleted budget.
            thread::sleep(Duration::from_millis(20));
        });

        // The waiter must NOT have acquired yet — budget is full.
        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "second acquirer should block while the budget is exhausted"
        );

        // Release the first permit; the waiter should now proceed.
        drop(first);
        rx.recv_timeout(Duration::from_secs(2))
            .expect("waiter should acquire once budget frees");
        waiter.join().expect("waiter thread joins");
        assert_eq!(budget.available_bytes(), 512 * 1024);
    }

    #[test]
    fn load_under_tight_inflight_budget_still_indexes_all_large_files() {
        let _lock = INFLIGHT_ENV_LOCK.lock().unwrap();
        // Tight budget: 512 KiB total, well below the combined size of several
        // over-threshold files. They must all still be indexed — only the PEAK
        // concurrent read footprint is bounded, never which files are admitted.
        let _env = InflightEnvGuard::set(Some(&(512 * 1024).to_string()));

        let tmp = TempDir::new().unwrap();
        // Build valid Rust files below the per-file in-flight ceiling so each can
        // complete even though their combined size exceeds the total budget.
        const FNS_PER_FILE: u32 = 24_000;
        let mut body = String::with_capacity(400 * 1024);
        for i in 0..FNS_PER_FILE {
            use std::fmt::Write;
            writeln!(body, "fn f_{i:07}() {{}}").unwrap();
        }
        assert!(
            (body.len() as u64) < crate::domain::index::METADATA_ONLY_BYTES,
            "fixture ({} bytes) must stay Normal-tier (under the {} metadata ceiling)",
            body.len(),
            crate::domain::index::METADATA_ONLY_BYTES
        );

        const FILE_COUNT: usize = 6;
        for n in 0..FILE_COUNT {
            write_file(tmp.path(), &format!("big_{n}.rs"), &body);
        }
        // A tiny file to confirm small files index alongside the governed ones.
        write_file(tmp.path(), "tiny.rs", "fn tiny() {}");

        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();

        assert!(
            !index.cb_state.is_tripped(),
            "valid large files must not trip the circuit breaker"
        );
        // Coverage invariant: every over-threshold file plus the tiny file is
        // indexed despite the tight in-flight budget.
        assert_eq!(
            index.file_count(),
            FILE_COUNT + 1,
            "all large files plus the tiny file must remain indexed under the cap"
        );
        // Each large file's symbols were extracted, proving content was read and
        // parsed, not skipped. FILE_COUNT * FNS_PER_FILE functions, plus tiny().
        assert!(
            index.symbol_count() as u64 >= FILE_COUNT as u64 * FNS_PER_FILE as u64,
            "large files must be fully parsed ({} symbols), not metadata-skipped",
            index.symbol_count()
        );
    }

    #[test]
    fn test_live_index_symbol_count() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "a.rs", "fn foo() {}\nfn bar() {}");
        write_file(tmp.path(), "b.rs", "fn baz() {}");

        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        // a.rs: 2 symbols, b.rs: 1 symbol → total 3
        assert_eq!(index.symbol_count(), 3);
    }

    // --- LiveIndex::empty() and reload() ---

    #[test]
    fn test_live_index_empty_has_zero_files() {
        let shared = LiveIndex::empty();
        let index = shared.read();
        assert_eq!(index.file_count(), 0);
        assert_eq!(index.load_source(), IndexLoadSource::EmptyBootstrap);
        assert_eq!(
            index.snapshot_verify_state(),
            SnapshotVerifyState::NotNeeded
        );
    }

    #[test]
    fn test_shared_index_handle_preserves_read_write_access() {
        let shared = LiveIndex::empty();
        {
            let mut live = shared.write();
            live.add_file(
                "src/new.rs".to_string(),
                make_indexed_file_for_mutation("src/new.rs"),
            );
        }

        let index = shared.read();
        assert!(index.get_file("src/new.rs").is_some());
    }

    #[test]
    fn test_shared_index_handle_published_state_tracks_generation_and_counts() {
        let shared = LiveIndex::empty();
        let initial = shared.published_state();
        assert_eq!(initial.generation, 0);
        assert_eq!(initial.status, PublishedIndexStatus::Empty);
        assert_eq!(initial.degraded_summary, None);
        assert_eq!(initial.file_count, 0);
        assert_eq!(initial.parsed_count, 0);
        assert_eq!(initial.partial_parse_count, 0);
        assert_eq!(initial.failed_count, 0);
        assert_eq!(initial.load_source, IndexLoadSource::EmptyBootstrap);

        shared.add_file(
            "src/new.rs".to_string(),
            make_indexed_file_for_mutation("src/new.rs"),
        );
        let after_add = shared.published_state();
        assert_eq!(after_add.generation, 1);
        // Still an EmptyBootstrap index with no bound root: mutating it does not
        // make it Ready, it makes it a placeholder that is still loading.
        assert_eq!(after_add.status, PublishedIndexStatus::Loading);
        assert_eq!(after_add.degraded_summary, None);
        assert_eq!(after_add.file_count, 1);
        assert_eq!(after_add.parsed_count, 1);
        assert_eq!(after_add.partial_parse_count, 0);
        assert_eq!(after_add.failed_count, 0);
        assert_eq!(after_add.symbol_count, 1);

        shared.remove_file("src/new.rs");
        let after_remove = shared.published_state();
        assert_eq!(after_remove.generation, 2);
        // `remove_file` never restores `is_empty`, so the index stays a
        // non-empty-flagged, still-unbound bootstrap.
        assert_eq!(after_remove.status, PublishedIndexStatus::Loading);
        assert_eq!(after_remove.degraded_summary, None);
        assert_eq!(after_remove.file_count, 0);
        assert_eq!(after_remove.symbol_count, 0);
    }

    #[test]
    fn published_generation_is_atomic_under_concurrent_reloads() {
        let shared = LiveIndex::empty();
        let mut replacement = (*shared.live.load_full()).clone();
        replacement.add_file(
            "src/new_generation.rs".to_string(),
            make_indexed_file_for_mutation("src/new_generation.rs"),
        );

        let _writer = shared.write_mutex.lock();
        shared.swap_and_publish_with_hook(replacement, || {
            let live_file_count = shared.read().file_count();
            let health_file_count = shared.published_state().file_count;
            let outline_file_count = shared.published_repo_outline().total_files;
            assert_eq!(
                live_file_count, health_file_count,
                "live content and health must come from one captured generation"
            );
            assert_eq!(
                health_file_count, outline_file_count,
                "health and outline must come from one captured generation"
            );
        });
    }

    #[test]
    fn test_reset_to_empty_invalidates_populated_index_and_bumps_generation() {
        // Populate a handle with a file (simulating a stale OLD-project local index).
        let shared = LiveIndex::empty();
        shared.add_file(
            "src/old_project.rs".to_string(),
            make_indexed_file_for_mutation("src/old_project.rs"),
        );
        let before = shared.published_state();
        assert_eq!(before.file_count, 1, "precondition: index has stale file");
        let project_gen_before = shared.current_project_generation();
        shared.write().manifest_entries = vec![make_manifest_entry(
            "src/old_project.rs",
            1,
            FileDisposition::Indexed {
                targets: crate::domain::IndexTargets::Code,
                parse_status: crate::domain::index::ParseStatus::Parsed,
            },
        )];

        // Reset (the operation index_folder's daemon branch now performs on switch).
        shared.reset_to_empty();

        let after = shared.published_state();
        assert_eq!(
            after.file_count, 0,
            "reset_to_empty must drop all indexed files so ensure_local_index reloads the new root"
        );
        assert_eq!(
            after.symbol_count, 0,
            "reset_to_empty must drop all symbols"
        );
        assert_eq!(
            after.status,
            PublishedIndexStatus::Empty,
            "reset_to_empty must publish Empty status"
        );
        assert_eq!(
            after.load_source,
            IndexLoadSource::EmptyBootstrap,
            "reset_to_empty must mark the index as a fresh empty bootstrap"
        );
        assert!(
            shared.read().get_file("src/old_project.rs").is_none(),
            "stale file must be unreachable after reset"
        );
        assert!(
            shared.current_project_generation() > project_gen_before,
            "reset_to_empty must bump project generation to fence stale watcher mutations"
        );
        assert_eq!(
            shared.published_generation().project_generation,
            shared.current_project_generation(),
            "the replacement project's generation must be captured inside the same publication root"
        );
        assert!(
            shared.terminal_dispositions().is_empty(),
            "reset_to_empty must drop terminal dispositions from the previous project"
        );
    }

    #[test]
    fn rejected_stale_mutations_counter_increments_on_fence_rejection() {
        let dir_a = TempDir::new().unwrap();
        write_file(dir_a.path(), "src/a.rs", "pub fn from_a() {}\n");
        let shared = LiveIndex::load(dir_a.path()).unwrap();
        let gen_a = shared.current_project_generation();

        assert_eq!(shared.current_rejected_stale_mutations(), 0);

        let dir_b = TempDir::new().unwrap();
        write_file(dir_b.path(), "src/b.rs", "pub fn from_b() {}\n");
        shared.reload(dir_b.path()).unwrap();

        assert!(
            shared.current_project_generation() > gen_a,
            "reload must advance project generation before stale mutations are checked"
        );
        assert_eq!(
            shared.published_generation().project_generation,
            shared.current_project_generation(),
            "reload must publish the new project generation inside the replacement root"
        );
        assert!(!shared.remove_file_at_generation("src/a.rs", gen_a));
        assert_eq!(shared.current_rejected_stale_mutations(), 1);

        let indexed = make_indexed_file_for_mutation("src/stale.rs");
        assert!(!shared.update_file_at_generation("src/stale.rs", indexed, gen_a));
        assert_eq!(shared.current_rejected_stale_mutations(), 2);
    }

    #[test]
    fn reload_builds_a_direct_replacement_without_mutating_previous_generation() {
        let shared = LiveIndex::empty();
        shared.set_local_empty_reason(Some("prior-generation-reason".to_string()));
        let previous = shared.published_generation();
        assert_eq!(
            previous.live.local_empty_reason().as_deref(),
            Some("prior-generation-reason")
        );
        let replacement = TempDir::new().unwrap();
        write_file(
            replacement.path(),
            "src/replacement.rs",
            "pub fn replacement() {}\n",
        );

        shared.reload(replacement.path()).unwrap();

        let current = shared.published_generation();
        assert_eq!(current.live.local_empty_reason(), None);
        assert_eq!(
            previous.live.local_empty_reason().as_deref(),
            Some("prior-generation-reason"),
            "reload must not clear an Arc-owned field inside the previously published root"
        );
        assert!(!Arc::ptr_eq(&previous.live, &current.live));
    }

    #[test]
    fn test_shared_index_handle_write_guard_publishes_on_drop() {
        let shared = LiveIndex::empty();

        {
            let mut live = shared.write();
            live.add_file(
                "src/new.rs".to_string(),
                make_indexed_file_for_mutation("src/new.rs"),
            );
        }

        let after_add = shared.published_state();
        assert_eq!(after_add.generation, 1);
        // Write-guard drop publishes, but an unbound EmptyBootstrap index that
        // gained a file is Loading, not Ready (see index_state's guard).
        assert_eq!(after_add.status, PublishedIndexStatus::Loading);
        assert_eq!(after_add.degraded_summary, None);
        assert_eq!(after_add.file_count, 1);

        {
            let mut live = shared.write();
            live.remove_file("src/new.rs");
        }

        let after_remove = shared.published_state();
        assert_eq!(after_remove.generation, 2);
        assert_eq!(after_remove.status, PublishedIndexStatus::Loading);
        assert_eq!(after_remove.degraded_summary, None);
        assert_eq!(after_remove.file_count, 0);
    }

    #[test]
    fn generic_write_guard_invalidates_pre_update_snapshot_tokens() {
        let shared = LiveIndex::empty();
        shared.add_file(
            "src/tracked.rs".to_string(),
            make_indexed_file_for_mutation("src/tracked.rs"),
        );
        shared.update_file(
            "src/tracked.rs".to_string(),
            make_indexed_file_for_mutation("src/tracked.rs"),
        );
        let generation = shared.current_project_generation();
        assert!(
            shared
                .peek_pre_update_snapshot_at_generation("src/tracked.rs", generation)
                .is_some(),
            "the exact update must create a baseline token"
        );

        {
            let mut live = shared.write();
            live.add_file(
                "src/other.rs".to_string(),
                make_indexed_file_for_mutation("src/other.rs"),
            );
        }

        assert!(
            shared
                .peek_pre_update_snapshot_at_generation("src/tracked.rs", generation)
                .is_none(),
            "an arbitrary write publication must invalidate old path tokens"
        );
    }

    #[test]
    fn scout_reconciliation_removal_refuses_a_recreated_disk_path() {
        let dir = TempDir::new().expect("root");
        let path = dir.path().join("lib.rs");
        fs::write(&path, "pub fn before() {}\n").expect("seed");
        let shared = LiveIndex::load(dir.path()).expect("load");
        let expected_entry = shared
            .scout_plan
            .load_full()
            .expect("scout plan")
            .entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some("lib.rs"))
            .cloned()
            .expect("lib.rs scout entry");

        fs::remove_file(&path).expect("scan observes absence");
        fs::write(&path, "pub fn recreated() {}\n").expect("recreate before removal");

        assert!(
            matches!(
                shared.remove_file_if_absent_or_excluded_at_generation(
                    "lib.rs",
                    &expected_entry,
                    shared.current_project_generation(),
                    || Ok(false),
                ),
                ScopedRemovalResult::NotExcluded
            ),
            "a complete-scout deletion must re-confirm absence at publication"
        );
        assert!(shared.read().get_file("lib.rs").is_some());
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn excluded_scout_removal_rechecks_policy_after_waiting_for_the_writer() {
        let directory = TempDir::new().unwrap();
        let root = directory.path();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join("lib.rs"), "pub fn saved() {}\n").unwrap();
        let shared = LiveIndex::load(root).unwrap();
        let expected = shared
            .scout_plan()
            .unwrap()
            .entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some("lib.rs"))
            .unwrap()
            .clone();
        let authority = crate::index_lifecycle::activation::project_source_authority(root);
        fs::write(root.join(".gitignore"), "lib.rs\n").unwrap();
        assert!(
            crate::live_index::persist::path_ignored_from_source_anchor(root, "lib.rs", &authority)
                .unwrap()
        );
        let generation = shared.current_project_generation();
        let writer = shared.write_mutex.lock();
        let (ready, queued) = std::sync::mpsc::sync_channel(0);
        let worker = {
            let shared = shared.clone();
            let expected = expected.clone();
            let root = root.to_path_buf();
            std::thread::spawn(move || {
                ready.send(()).unwrap();
                shared.remove_file_if_absent_or_excluded_at_generation(
                    "lib.rs",
                    &expected,
                    generation,
                    || {
                        crate::live_index::persist::path_ignored_from_source_anchor(
                            &root, "lib.rs", &authority,
                        )
                    },
                )
            })
        };
        queued.recv().unwrap();
        fs::write(root.join(".ignore"), "!lib.rs\n").unwrap();
        drop(writer);
        assert!(matches!(
            worker.join().unwrap(),
            ScopedRemovalResult::NotExcluded
        ));
        assert!(shared.read().get_file("lib.rs").is_some());
        let proof_result = shared.remove_file_if_absent_or_excluded_at_generation(
            "lib.rs",
            &expected,
            generation,
            || Err("incomplete rules".to_string()),
        );
        match proof_result {
            ScopedRemovalResult::ProofFailed(error) => assert_eq!(error, "incomplete rules"),
            _ => panic!("the exclusion proof error must be preserved"),
        }
        assert!(shared.read().get_file("lib.rs").is_some());
        fs::remove_file(root.join("lib.rs")).unwrap();
        fs::create_dir(root.join("lib.rs")).unwrap();
        assert!(matches!(
            shared.remove_file_if_absent_or_excluded_at_generation(
                "lib.rs",
                &expected,
                generation,
                || panic!("a non-regular path must not read ignore files"),
            ),
            ScopedRemovalResult::Removed
        ));
    }

    #[test]
    fn mtime_only_update_is_visible_in_published_root_without_advancing_content_generation() {
        let shared = LiveIndex::empty();
        shared.add_file(
            "src/touched.rs".to_string(),
            make_indexed_file_for_mutation("src/touched.rs"),
        );
        let before = shared.published_generation();
        let before_mtime = before
            .live
            .get_file("src/touched.rs")
            .expect("fixture file")
            .mtime_secs;
        let next_mtime = before_mtime.saturating_add(42);

        shared.touch_mtime("src/touched.rs", next_mtime);

        let after = shared.published_generation();
        assert_eq!(
            after
                .live
                .get_file("src/touched.rs")
                .expect("published fixture file")
                .mtime_secs,
            next_mtime,
            "mtime-only updates must be visible through the immutable publication root"
        );
        assert!(after.publication_generation > before.publication_generation);
        assert_eq!(after.content_generation, before.content_generation);
    }

    #[test]
    fn local_empty_reason_is_published_in_the_same_immutable_root() {
        let shared = LiveIndex::empty();
        let before = shared.published_generation();

        shared.set_local_empty_reason(Some("workspace is not bound".to_string()));

        let after = shared.published_generation();
        assert_eq!(
            after.health.local_empty_reason.as_deref(),
            Some("workspace is not bound")
        );
        assert_eq!(
            after.live.local_empty_reason().as_deref(),
            Some("workspace is not bound")
        );
        assert!(after.publication_generation > before.publication_generation);
        assert_eq!(after.content_generation, before.content_generation);
        assert_eq!(before.live.local_empty_reason(), None);
    }

    #[test]
    fn published_source_set_is_the_single_atomic_root_for_current_source() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "src/lib.rs", "pub fn source_set() {}\n");
        let shared = LiveIndex::load(tmp.path()).unwrap();
        let before = shared.published_source_set();
        let before_current = before.current_generation();
        assert_eq!(before.sources.len(), 1);
        assert_eq!(
            before_current
                .manifest
                .as_ref()
                .expect("bound manifest")
                .source
                .source_id,
            before.current_source_id
        );

        shared.update_file(
            "src/next.rs".to_string(),
            make_indexed_file_for_mutation("src/next.rs"),
        );

        let after = shared.published_source_set();
        assert!(after.registry_generation > before.registry_generation);
        assert!(Arc::ptr_eq(&before_current, &before.current_generation()));
        assert!(!Arc::ptr_eq(&before_current, &after.current_generation()));
    }

    #[test]
    fn test_shared_index_handle_published_state_tracks_verify_transitions() {
        let mut live = make_empty_live_index();
        live.is_empty = false;
        live.load_source = IndexLoadSource::SnapshotRestore;
        live.snapshot_verify_state = SnapshotVerifyState::Pending;
        let shared = SharedIndexHandle::shared(live);

        let initial = shared.published_state();
        assert_eq!(initial.file_count, 0);
        assert_eq!(initial.partial_parse_count, 0);
        assert_eq!(initial.failed_count, 0);

        shared.mark_snapshot_verify_running();
        let running = shared.published_state();
        assert_eq!(running.generation, 1);
        assert_eq!(running.status, PublishedIndexStatus::Loading);
        assert_eq!(running.degraded_summary, None);
        assert!(matches!(
            running.snapshot_verify_state,
            SnapshotVerifyState::Running(_)
        ));
        assert_eq!(running.file_count, initial.file_count);
        assert_eq!(running.partial_parse_count, initial.partial_parse_count);
        assert_eq!(running.failed_count, initial.failed_count);

        shared.mark_snapshot_verify_completed(Vec::new());
        let completed = shared.published_state();
        assert_eq!(completed.generation, 2);
        assert_eq!(
            completed.snapshot_verify_state,
            SnapshotVerifyState::completed_without_mismatches()
        );
        assert_eq!(completed.file_count, initial.file_count);
        assert_eq!(completed.partial_parse_count, initial.partial_parse_count);
        assert_eq!(completed.failed_count, initial.failed_count);
    }

    #[test]
    fn snapshot_verify_transitions_preserve_other_degraded_reasons() {
        let project = TempDir::new().unwrap();
        write_file(project.path(), "main.rs", "fn main() {}\n");
        let loaded = LiveIndex::load(project.path()).unwrap();
        let mut live = (*loaded.published_generation().live).clone();
        live.load_source = IndexLoadSource::SnapshotRestore;
        live.snapshot_verify_state = SnapshotVerifyState::Pending;
        let mut degraded_plan = (*loaded.scout_plan().expect("cold scout plan")).clone();
        degraded_plan.issues.push(crate::domain::ScoutIssue {
            path_id: Some("transient-walk-entry".to_string()),
            safe_path: Some("temporarily-locked".to_string()),
            kind: crate::domain::ScoutIssueKind::DirectoryEntryUnreadable {
                kind: crate::domain::AccessErrorKind::PermissionDenied,
            },
            safe_message: "directory entry unavailable".to_string(),
        });
        crate::discovery::refresh_scout_plan(&mut degraded_plan).unwrap();
        let shared = SharedIndexHandle::shared_with_scout_plan(
            live,
            degraded_plan,
            crate::discovery::SourceExclusions::default(),
        );
        assert!(matches!(
            shared.published_generation().freshness.as_ref(),
            FreshnessStatus::Degraded { reason_codes, .. }
                if reason_codes.contains(&FreshnessReason::ReconciliationPending)
        ));

        let running_fence = shared
            .mark_snapshot_verify_running_at_fence(shared.publication_fence())
            .expect("verification starts at the captured fence");
        assert!(matches!(
            shared.published_generation().freshness.as_ref(),
            FreshnessStatus::Degraded { reason_codes, .. }
                if reason_codes.contains(&FreshnessReason::ReconciliationPending)
        ));

        assert!(shared.mark_snapshot_verify_completed_at_fence(running_fence, Vec::new()));
        let completed = shared.published_generation();
        assert!(matches!(
            completed.live.snapshot_verify_state,
            SnapshotVerifyState::Completed(_)
        ));
        assert!(matches!(
            completed.freshness.as_ref(),
            FreshnessStatus::Degraded { reason_codes, .. }
                if reason_codes.contains(&FreshnessReason::ReconciliationPending)
                    && !reason_codes.contains(&FreshnessReason::SnapshotVerificationFailed)
        ));
    }

    /// A withheld path another writer republished leaves the unverified set,
    /// the mismatch count and the listed paths together, so status never
    /// counts a mismatch that nothing withholds.
    #[test]
    fn resolve_settles_a_republished_path_in_count_and_set_together() {
        let mut live = make_empty_live_index();
        live.is_empty = false;
        live.load_source = IndexLoadSource::SnapshotRestore;
        live.files.insert(
            "src/a.rs".to_string(),
            Arc::new(make_indexed_file_for_mutation("src/a.rs")),
        );
        // The seed the stat pass saw: a different row than the current one.
        let seed = Arc::new(make_indexed_file_for_mutation("src/a.rs"));
        let report = SnapshotVerifyReport::from_mismatched_paths(vec!["src/a.rs".to_string()])
            .with_unverified(BTreeMap::from([(
                "src/a.rs".to_string(),
                "it could not be read".to_string(),
            )]));

        let withheld = live.resolve_snapshot_verify(SnapshotVerifyCompletion {
            report,
            restored_rows: vec![("src/a.rs".to_string(), Some(seed))],
        });

        assert!(!withheld, "another writer's row is current, not withheld");
        assert!(live.files.contains_key("src/a.rs"));
        match &live.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => {
                assert!(report.unverified.is_empty());
                assert_eq!(report.mismatch_count, 0, "{report:?}");
                assert!(report.mismatched_paths.is_empty(), "{report:?}");
            }
            other => panic!("expected a completed verify, got {other:?}"),
        }
    }

    #[test]
    fn test_shared_index_handle_published_state_bounds_snapshot_verify_mismatch_paths() {
        let mut live = make_empty_live_index();
        live.is_empty = false;
        live.load_source = IndexLoadSource::SnapshotRestore;
        live.snapshot_verify_state = SnapshotVerifyState::Pending;
        let shared = SharedIndexHandle::shared(live);

        let mismatch_paths = (0..12)
            .rev()
            .map(|i| format!("src/mismatch_{i:02}.rs"))
            .collect::<Vec<_>>();
        shared.mark_snapshot_verify_completed(mismatch_paths);

        let completed = shared.published_state();
        match &completed.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => {
                assert_eq!(report.mismatch_count, 12);
                assert_eq!(report.mismatched_paths.len(), 10);
                assert_eq!(report.mismatched_paths[0], "src/mismatch_00.rs");
                assert_eq!(report.mismatched_paths[9], "src/mismatch_09.rs");
                assert_eq!(report.omitted_path_count(), 2);
            }
            other => panic!("expected completed snapshot verify report, got {other:?}"),
        }
    }

    #[test]
    fn test_shared_index_handle_published_state_captures_degraded_summary() {
        let mut live = make_empty_live_index();
        live.is_empty = false;
        for _ in 0..3 {
            live.cb_state.record_failure("src/bad.rs", "parse failure");
        }
        for _ in 0..7 {
            live.cb_state.record_success();
        }
        assert!(live.cb_state.should_abort(), "circuit breaker should trip");
        let shared = SharedIndexHandle::shared(live);

        let published = shared.published_state();
        assert_eq!(published.status, PublishedIndexStatus::Degraded);
        assert!(
            published
                .degraded_summary
                .as_deref()
                .is_some_and(|summary| summary.contains("circuit breaker tripped")),
            "expected degraded summary, got {:?}",
            published.degraded_summary
        );
    }

    #[test]
    fn test_shared_index_handle_published_repo_outline_tracks_mutations() {
        let shared = LiveIndex::empty();

        let initial = shared.published_repo_outline();
        assert_eq!(initial.total_files, 0);
        assert_eq!(initial.total_symbols, 0);
        assert!(initial.files.is_empty());

        shared.add_file(
            "src/main.rs".to_string(),
            make_indexed_file_for_mutation("src/main.rs"),
        );
        let after_add = shared.published_repo_outline();
        assert_eq!(after_add.total_files, 1);
        assert_eq!(after_add.total_symbols, 1);
        assert_eq!(after_add.files[0].relative_path, "src/main.rs");

        {
            let mut live = shared.write();
            live.remove_file("src/main.rs");
        }
        let after_remove = shared.published_repo_outline();
        assert_eq!(after_remove.total_files, 0);
        assert_eq!(after_remove.total_symbols, 0);
        assert!(after_remove.files.is_empty());
    }

    #[test]
    fn test_live_index_empty_returns_empty_state() {
        let shared = LiveIndex::empty();
        let index = shared.read();
        assert_eq!(index.index_state(), IndexState::Empty);
    }

    #[test]
    fn test_live_index_empty_is_not_ready() {
        let shared = LiveIndex::empty();
        let index = shared.read();
        assert!(!index.is_ready(), "empty index should not be ready");
    }

    #[test]
    fn bootstrap_counts_belong_to_one_index_and_reset_on_retry() {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), "lib.rs", "pub fn example() {}\n");
        let shared = LiveIndex::empty();
        let other = LiveIndex::empty();
        shared.mark_bootstrap_loading();
        other.mark_bootstrap_loading();
        shared.reload(dir.path()).unwrap();
        assert_eq!(shared.reload_progress.snapshot(), (1, 1, 1));
        assert_eq!(other.reload_progress.snapshot(), (0, 0, 0));
        shared.mark_bootstrap_loading();
        assert_eq!(shared.reload_progress.snapshot(), (0, 0, 0));
    }

    /// Regression: a file admitted into the empty bootstrap placeholder before the
    /// initial load bound a root must NOT publish as Ready. Such an index has no
    /// `indexed_root`, so `capture_published_manifest` returns None and knowledge
    /// publishes unbound with `source=unknown`, while the tool guards wave the
    /// request through.
    #[test]
    fn bootstrap_placeholder_that_admitted_a_file_is_loading_not_ready() {
        let shared = LiveIndex::empty();
        shared.update_file(
            "src/admitted_before_load.rs".to_string(),
            make_indexed_file_for_mutation("src/admitted_before_load.rs"),
        );
        assert_eq!(shared.read().index_state(), IndexState::Loading);
    }

    /// F7: the embed facade's in-memory construction path must yield an index
    /// that is BOTH Ready and source-bound. Pinning both matters — a Ready but
    /// rootless index is the unbound-knowledge defect wearing a green label, so
    /// a fix that only relabels the placeholder must fail this test.
    #[test]
    fn from_indexed_files_is_ready_and_source_bound() {
        let tmp = TempDir::new().unwrap();
        let shared = LiveIndex::from_indexed_files(
            tmp.path(),
            vec![(
                "src/lib.rs".to_string(),
                make_indexed_file_for_mutation("src/lib.rs"),
            )],
        )
        .expect("existing root");

        assert_eq!(shared.read().index_state(), IndexState::Ready);
        assert_eq!(shared.read().load_source(), IndexLoadSource::FreshLoad);
        assert!(
            shared.published_state().indexed_root.is_some(),
            "an in-memory index built at a root records that root"
        );
        assert!(
            shared.published_generation().source.is_some(),
            "a rooted in-memory index publishes a bound source identity"
        );

        // The old construction is still not Ready and still unbound: this is a
        // new route, not a weakening of the placeholder guard above.
        let placeholder = LiveIndex::empty();
        placeholder.update_file(
            "src/lib.rs".to_string(),
            make_indexed_file_for_mutation("src/lib.rs"),
        );
        assert_eq!(placeholder.read().index_state(), IndexState::Loading);
        assert!(placeholder.published_generation().source.is_none());

        // A root that does not resolve is refused, not published as Ready.
        assert!(LiveIndex::from_indexed_files(&tmp.path().join("nope"), Vec::new()).is_err());
    }

    /// Counterpart to the test above: the no-root lane in `main` — the `else`
    /// arm that calls `set_local_empty_reason` — spawns neither watcher nor
    /// reload, so its placeholder can never leave
    /// `EmptyBootstrap`. The sidecar can still populate it — `/impact` resolves
    /// its root from the process CWD when the sidecar has none — and reporting
    /// Loading there would pin every tool at "try again shortly" FOREVER and
    /// hide `format::empty_index_recovery_hint`, the only message naming the
    /// real recovery. `local_empty_reason` is the discriminator.
    #[test]
    fn unbound_no_root_placeholder_that_admitted_a_file_stays_empty_not_loading() {
        let shared = LiveIndex::empty();
        shared.set_local_empty_reason(Some("workspace is not bound".to_string()));
        shared.update_file(
            "src/admitted_via_sidecar.rs".to_string(),
            make_indexed_file_for_mutation("src/admitted_via_sidecar.rs"),
        );
        assert_eq!(shared.read().index_state(), IndexState::Empty);
    }

    /// Q4: the assertions this branch flipped were the crate's only
    /// mutation->status coverage, and flipping them vacated the contract they
    /// also carried — that a mutation on a REAL rooted index leaves Ready alone.
    /// Pinned explicitly so a future widening of the `EmptyBootstrap` guard
    /// cannot pass by pinning everything to Loading.
    #[test]
    fn mutation_on_a_rooted_loaded_index_stays_ready() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "a.rs", "fn alpha() {}");

        let shared = LiveIndex::empty();
        {
            let mut index = shared.write();
            index.reload(tmp.path()).expect("reload should succeed");
        }
        assert_eq!(shared.published_state().status, PublishedIndexStatus::Ready);

        shared.update_file(
            "src/added_after_load.rs".to_string(),
            make_indexed_file_for_mutation("src/added_after_load.rs"),
        );
        assert_eq!(shared.published_state().status, PublishedIndexStatus::Ready);
        assert_eq!(shared.read().index_state(), IndexState::Ready);
    }

    #[test]
    fn unbound_bootstrap_rebinds_writable_project_without_restart() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "a.rs", "fn alpha() {}");
        write_file(tmp.path(), "b.rs", "fn beta() {}");

        let shared = LiveIndex::empty();
        {
            let index = shared.read();
            index.set_local_empty_reason(Some("workspace is not bound".to_owned()));
            assert!(index.local_empty_reason().is_some());
        }
        {
            let mut index = shared.write();
            index.reload(tmp.path()).expect("reload should succeed");
        }
        let index = shared.read();
        assert_eq!(index.file_count(), 2);
        assert!(index.is_ready(), "after reload should be ready");
        assert_eq!(index.index_state(), IndexState::Ready);
        assert_eq!(index.load_source(), IndexLoadSource::FreshLoad);
        assert_eq!(index.local_empty_reason(), None);
        assert_eq!(
            index.snapshot_verify_state(),
            SnapshotVerifyState::NotNeeded
        );
    }

    #[test]
    fn test_live_index_reload_invalid_root_returns_error() {
        let shared = LiveIndex::empty();
        let mut index = shared.write();
        let result = index.reload(Path::new("/nonexistent/path/that/does/not/exist"));
        assert!(
            result.is_err(),
            "reload on invalid root should return error"
        );
    }

    #[test]
    fn failed_reload_preserves_previous_generation() {
        let tmp = TempDir::new().unwrap();
        let shared = LiveIndex::empty();
        shared.add_file(
            "src/retained.rs".to_string(),
            make_indexed_file_for_mutation("src/retained.rs"),
        );
        let before = shared.published_generation();

        let result = shared.reload(&tmp.path().join("missing-repository"));

        assert!(result.is_err(), "invalid reload input must fail");
        let after = shared.published_generation();
        assert!(
            Arc::ptr_eq(&before, &after),
            "failed replacement construction must retain the exact published generation"
        );
    }

    #[test]
    fn failed_observation_publishes_degraded_last_valid_wrapper() {
        let path = "src/retained.rs";
        let shared = LiveIndex::empty();
        shared.add_file(path.to_string(), make_indexed_file_for_mutation(path));
        let before = shared.published_generation();
        let before_file = Arc::clone(before.live.files.get(path).unwrap());
        let scouted = crate::domain::ScoutedEntry {
            path: crate::domain::CatalogPath {
                public_id: path.to_string(),
                normalized_utf8: Some(path.to_string()),
            },
            absolute_path: None,
            stamp: crate::domain::FileStamp {
                size: before_file.byte_len,
                created_hint: None,
                modified_hint: None,
                platform_id: None,
            },
            language: Some(LanguageId::Rust),
            classification: before_file.classification,
            decision: crate::domain::ScoutDecision::Unavailable {
                stage: crate::domain::AccessStage::FullRead,
                kind: crate::domain::AccessErrorKind::PermissionDenied,
            },
        };

        assert!(
            shared
                .publish_terminal_disposition_at_generation(
                    path,
                    scouted,
                    FileDisposition::Unreadable {
                        stage: crate::domain::AccessStage::FullRead,
                        kind: crate::domain::AccessErrorKind::PermissionDenied,
                    },
                    shared.current_project_generation(),
                    before.health.generation,
                )
                .is_some()
        );

        let after = shared.published_generation();
        assert!(after.publication_generation > before.publication_generation);
        assert_eq!(
            after.content_generation, before.content_generation,
            "failed observation must not mint a new content generation"
        );
        assert!(Arc::ptr_eq(
            &before_file,
            after.live.files.get(path).unwrap()
        ));
        assert!(matches!(
            &*shared.freshness_status(),
            FreshnessStatus::Degraded {
                last_valid_content_generation: _,
                reason_codes,
            } if reason_codes.contains(&FreshnessReason::ObservationFailed)
        ));
    }

    #[test]
    fn reload_after_tree_mutation_reaches_current_on_same_physical_root() {
        let project = TempDir::new().unwrap();
        write_file(project.path(), "src/lib.rs", "pub fn first() {}\n");
        let shared = LiveIndex::load(project.path()).unwrap();
        assert_eq!(
            shared.freshness_status().as_ref(),
            &FreshnessStatus::Current,
            "precondition: cold load is Current"
        );

        write_file(project.path(), "src/extra.rs", "pub fn added() {}\n");
        shared.reload(project.path()).expect("reload after create");
        assert_eq!(
            shared.freshness_status().as_ref(),
            &FreshnessStatus::Current,
            "same physical root after tree mutation must not stay ReconciliationPending"
        );
        assert!(
            shared.read().get_file("src/extra.rs").is_some(),
            "reload must index the new file"
        );

        shared.reload(project.path()).expect("second clean reload");
        assert_eq!(
            shared.freshness_status().as_ref(),
            &FreshnessStatus::Current,
            "subsequent clean reload on unchanged physical root must stay Current"
        );
    }

    /// The replacement latch keeps freshness off Current after every indexed
    /// file vanished, but it must not also retire the `analyze_file_impact`
    /// baselines of every later refresh: the tree those refreshes read is the
    /// one now present, and its changed files keep their prior image.
    #[test]
    fn a_vanished_tree_retires_impact_baselines_only_for_the_reload_that_saw_it() {
        let project = TempDir::new().unwrap();
        write_file(project.path(), "src/lib.rs", "pub fn first() {}\n");
        let shared = LiveIndex::load(project.path()).unwrap();
        let cancel = AtomicBool::new(false);
        let refresh = || {
            shared
                .refresh_bound_tree_cancellable(
                    project.path(),
                    None,
                    discovery::SourceExclusions::default(),
                    &cancel,
                )
                .expect("refresh")
        };
        std::fs::remove_file(project.path().join("src/lib.rs")).unwrap();
        refresh();
        assert!(
            matches!(
                shared.freshness_status().as_ref(),
                FreshnessStatus::Degraded { .. }
            ),
            "control: the vanished tree latched the replacement"
        );
        write_file(project.path(), "src/lib.rs", "pub fn second() {}\n");
        refresh();
        write_file(project.path(), "src/lib.rs", "pub fn third() {}\n");
        refresh();
        let baseline = shared
            .take_pre_update_snapshot("src/lib.rs")
            .expect("the changed file keeps its prior image");
        assert!(
            baseline
                .symbols
                .iter()
                .any(|symbol| symbol.name == "second"),
            "the baseline is the tree the refresh replaced"
        );
    }

    #[test]
    fn a_scouted_file_is_the_same_whatever_spelling_its_absolute_path_has() {
        let project = TempDir::new().unwrap();
        write_file(
            project.path(),
            "src/a.rs",
            "fn a() {}
",
        );
        let shared = LiveIndex::load(project.path()).unwrap();
        let held = shared
            .scout_plan()
            .expect("cold scout plan")
            .entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some("src/a.rs"))
            .expect("scout entry")
            .clone();
        let mut seen = held.clone();
        seen.absolute_path = Some(PathBuf::from("another/spelling/of/src/a.rs"));
        assert!(same_scouted_file(&held, &seen));
        seen.stamp.size += 1;
        assert!(!same_scouted_file(&held, &seen));
    }

    #[test]
    fn an_untouched_entry_is_held_while_a_scout_issue_degrades_coverage() {
        let project = TempDir::new().unwrap();
        write_file(
            project.path(),
            "src/a.rs",
            "fn a() {}
",
        );
        let shared = LiveIndex::load(project.path()).unwrap();
        let mut plan = (*shared.scout_plan().expect("cold scout plan")).clone();
        let entry = plan
            .entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some("src/a.rs"))
            .expect("scout entry")
            .clone();
        plan.issues.push(crate::domain::ScoutIssue {
            path_id: None,
            safe_path: Some("src/locked".to_string()),
            kind: crate::domain::ScoutIssueKind::DirectoryEntryUnreadable {
                kind: crate::domain::AccessErrorKind::PermissionDenied,
            },
            safe_message: "unreadable directory".to_string(),
        });
        plan.coverage = crate::domain::CoverageStatus::Degraded;
        shared.scout_plan.store(Some(Arc::new(plan)));

        assert!(
            shared.scout_plan_holds_entry_locked(&entry, &shared.live.load_full()),
            "a plan issue already degrades coverage; an untouched file must take the fast path"
        );
    }

    #[test]
    fn healed_observation_restores_current_freshness() {
        let project = TempDir::new().unwrap();
        let path = "src/retained.rs";
        write_file(project.path(), path, "fn retained() {}\n");
        let shared = LiveIndex::load(project.path()).unwrap();
        let before = shared.published_generation();
        let mut scouted = shared
            .scout_plan()
            .expect("cold scout plan")
            .entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some(path))
            .expect("retained file scout entry")
            .clone();
        scouted.decision = crate::domain::ScoutDecision::Unavailable {
            stage: crate::domain::AccessStage::FullRead,
            kind: crate::domain::AccessErrorKind::PermissionDenied,
        };

        assert!(
            shared
                .publish_terminal_disposition_at_generation(
                    path,
                    scouted,
                    FileDisposition::Unreadable {
                        stage: crate::domain::AccessStage::FullRead,
                        kind: crate::domain::AccessErrorKind::PermissionDenied,
                    },
                    shared.current_project_generation(),
                    before.health.generation,
                )
                .is_some()
        );
        assert!(matches!(
            shared.freshness_status().as_ref(),
            FreshnessStatus::Degraded { reason_codes, .. }
                if reason_codes.contains(&FreshnessReason::ObservationFailed)
        ));

        write_file(project.path(), path, "fn retained_and_healed() {}\n");
        assert_eq!(
            crate::live_index::single_file::update_file_from_disk(&shared, project.path(), path),
            crate::live_index::single_file::ReindexResult::Reindexed
        );
        let healed = shared.published_generation();
        assert_eq!(healed.freshness.as_ref(), &FreshnessStatus::Current);
        assert_eq!(healed.live.index_state(), IndexState::Ready);
    }

    #[test]
    fn healed_observation_does_not_bypass_pending_snapshot_verification() {
        let project = TempDir::new().unwrap();
        let path = "src/retained.rs";
        write_file(project.path(), path, "fn retained() {}\n");
        let mut live = LiveIndex::from_source_files(HashMap::from([(
            path.to_string(),
            Arc::new(make_indexed_file_for_mutation(path)),
        )]));
        live.indexed_root = Some(dunce::canonicalize(project.path()).unwrap());
        live.snapshot_verify_state = SnapshotVerifyState::Pending;
        let shared = SharedIndexHandle::shared(live);
        let before = shared.published_generation();
        assert_eq!(before.freshness.as_ref(), &FreshnessStatus::Verifying);
        let scouted = crate::domain::ScoutedEntry {
            path: crate::domain::CatalogPath {
                public_id: path.to_string(),
                normalized_utf8: Some(path.to_string()),
            },
            absolute_path: Some(project.path().join(path)),
            stamp: crate::domain::FileStamp {
                size: 0,
                created_hint: None,
                modified_hint: None,
                platform_id: None,
            },
            language: Some(LanguageId::Rust),
            classification: crate::domain::FileClassification::for_code_path(path),
            decision: crate::domain::ScoutDecision::Unavailable {
                stage: crate::domain::AccessStage::FullRead,
                kind: crate::domain::AccessErrorKind::PermissionDenied,
            },
        };

        assert!(
            shared
                .publish_terminal_disposition_at_generation(
                    path,
                    scouted,
                    FileDisposition::Unreadable {
                        stage: crate::domain::AccessStage::FullRead,
                        kind: crate::domain::AccessErrorKind::PermissionDenied,
                    },
                    shared.current_project_generation(),
                    before.health.generation,
                )
                .is_some()
        );
        assert!(matches!(
            shared.freshness_status().as_ref(),
            FreshnessStatus::Degraded { reason_codes, .. }
                if reason_codes.contains(&FreshnessReason::ObservationFailed)
        ));

        write_file(project.path(), path, "fn retained_and_healed() {}\n");
        assert_eq!(
            crate::live_index::single_file::update_file_from_disk(&shared, project.path(), path),
            crate::live_index::single_file::ReindexResult::Reindexed
        );
        let healed = shared.published_generation();
        assert_eq!(healed.freshness.as_ref(), &FreshnessStatus::Verifying);
        assert_eq!(
            healed.live.snapshot_verify_state,
            SnapshotVerifyState::Pending
        );
    }

    #[test]
    fn reconciled_coverage_publishes_freshness_once_per_transition() {
        let project = TempDir::new().unwrap();
        write_file(project.path(), "main.rs", "fn main() {}\n");
        let shared = LiveIndex::load(project.path()).unwrap();
        let complete_plan = (*shared.scout_plan().expect("cold scout plan")).clone();
        let mut degraded_plan = complete_plan.clone();
        degraded_plan.issues.push(crate::domain::ScoutIssue {
            path_id: Some("transient-walk-entry".to_string()),
            safe_path: Some("temporarily-locked".to_string()),
            kind: crate::domain::ScoutIssueKind::DirectoryEntryUnreadable {
                kind: crate::domain::AccessErrorKind::PermissionDenied,
            },
            safe_message: "directory entry unavailable".to_string(),
        });
        crate::discovery::refresh_scout_plan(&mut degraded_plan).unwrap();
        let project_generation = shared.current_project_generation();
        let initial = shared.published_generation();

        assert!(shared.publish_reconciled_scout_plan_at_generation(
            Some(&complete_plan),
            degraded_plan.clone(),
            project_generation,
        ));
        let degraded = shared.published_generation();
        assert!(degraded.publication_generation > initial.publication_generation);
        assert_eq!(degraded.content_generation, initial.content_generation);
        assert!(matches!(
            degraded.freshness.as_ref(),
            FreshnessStatus::Degraded { reason_codes, .. }
                if reason_codes.contains(&FreshnessReason::ReconciliationPending)
        ));

        assert!(shared.publish_reconciled_scout_plan_at_generation(
            Some(&degraded_plan),
            complete_plan.clone(),
            project_generation,
        ));
        let healed = shared.published_generation();
        assert!(healed.publication_generation > degraded.publication_generation);
        assert_eq!(healed.content_generation, initial.content_generation);
        assert_eq!(healed.freshness.as_ref(), &FreshnessStatus::Current);

        assert!(shared.publish_reconciled_scout_plan_at_generation(
            Some(&complete_plan),
            complete_plan.clone(),
            project_generation,
        ));
        let unchanged = shared.published_generation();
        assert_eq!(
            unchanged.publication_generation, healed.publication_generation,
            "an unchanged Complete reconciliation must not mint a publication"
        );
        assert_eq!(unchanged.content_generation, healed.content_generation);
    }

    #[test]
    fn unreadable_path_settles_coverage_after_n_sweeps_but_keeps_observation_failed() {
        let project = TempDir::new().unwrap();
        write_file(project.path(), "main.rs", "fn main() {}\n");
        write_file(project.path(), "locked.rs", "fn locked() {}\n");
        let shared = LiveIndex::load(project.path()).unwrap();
        let complete_plan = (*shared.scout_plan().expect("cold scout plan")).clone();
        let scouted = complete_plan
            .entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some("locked.rs"))
            .expect("scouted locked.rs")
            .clone();
        let project_generation = shared.current_project_generation();
        assert!(
            shared
                .publish_terminal_disposition_at_generation(
                    "locked.rs",
                    scouted,
                    FileDisposition::Unreadable {
                        stage: crate::domain::AccessStage::FullRead,
                        kind: crate::domain::AccessErrorKind::PermissionDenied,
                    },
                    project_generation,
                    shared.published_state().generation,
                )
                .is_some()
        );
        let reasons =
            |shared: &SharedIndexHandle| match shared.published_generation().freshness.as_ref() {
                FreshnessStatus::Degraded { reason_codes, .. } => reason_codes.clone(),
                other => panic!("unreadable file must keep freshness degraded; got {other:?}"),
            };
        assert!(reasons(&shared).contains(&FreshnessReason::ReconciliationPending));

        for sweep in 1..=UNREADABLE_SETTLE_SWEEPS {
            let baseline = shared.scout_plan().map(|plan| (*plan).clone());
            assert!(shared.publish_reconciled_scout_plan_at_generation(
                baseline.as_ref(),
                complete_plan.clone(),
                project_generation,
            ));
            let pending = reasons(&shared).contains(&FreshnessReason::ReconciliationPending);
            assert_eq!(
                pending,
                sweep < UNREADABLE_SETTLE_SWEEPS,
                "sweep {sweep}: coverage must stay degraded until the path settles"
            );
            assert!(
                reasons(&shared).contains(&FreshnessReason::ObservationFailed),
                "sweep {sweep}: a settled unreadable path is still unobserved"
            );
            // Health may call the file settled only once the counter was
            // observed at the threshold.
            let settled = shared.settled_unreadable_paths();
            let settled_names: Vec<_> = settled
                .iter()
                .filter_map(|path| path.normalized_utf8.as_deref())
                .collect();
            if sweep < UNREADABLE_SETTLE_SWEEPS {
                assert!(settled.is_empty(), "sweep {sweep}: settled too early");
            } else {
                assert_eq!(settled_names, vec!["locked.rs"]);
            }
            let manifest = shared
                .published_generation()
                .manifest
                .clone()
                .expect("published manifest");
            let line = crate::index_lifecycle::guidance::health::render_unreadable_files_line(
                &manifest.entries,
                &settled,
                None,
            )
            .expect("unreadable line");
            // Spec 036 FR-023: each name now carries its cause before the tag.
            assert_eq!(
                line.lines()
                    .next()
                    .unwrap_or_default()
                    .split(", ")
                    .any(|named| {
                        named.contains("locked.rs (") && named.ends_with(") [settled-unreadable]")
                    }),
                sweep >= UNREADABLE_SETTLE_SWEEPS,
                "sweep {sweep}: {line}"
            );
        }
        assert_eq!(
            shared.scout_plan().expect("plan").coverage,
            crate::domain::CoverageStatus::Complete
        );
    }

    #[test]
    fn trust_headline_table_covers_every_readiness_and_freshness_pair() {
        use crate::domain::FreshnessReason::*;
        let degraded = |reason_codes: Vec<FreshnessReason>| FreshnessStatus::Degraded {
            last_valid_content_generation: 1,
            reason_codes,
        };
        let freshness = [
            ("current", FreshnessStatus::Current),
            ("verifying", FreshnessStatus::Verifying),
            ("observation", degraded(vec![ObservationFailed])),
            ("pending", degraded(vec![ReconciliationPending])),
            (
                "both",
                degraded(vec![ObservationFailed, ReconciliationPending]),
            ),
            ("watcher", degraded(vec![WatcherUnavailable])),
            (
                "mixed",
                degraded(vec![ObservationFailed, WatcherUnavailable]),
            ),
            ("verify-failed", degraded(vec![SnapshotVerificationFailed])),
            ("no-reason", degraded(vec![])),
        ];
        let expected = |status: &PublishedIndexStatus, name: &str| match (status, name) {
            (PublishedIndexStatus::Empty, _) => TrustHeadline::Empty,
            (PublishedIndexStatus::Loading, _) => TrustHeadline::Loading,
            (PublishedIndexStatus::Degraded, _) => TrustHeadline::Degraded,
            (PublishedIndexStatus::Ready, "current") => TrustHeadline::Ready,
            (PublishedIndexStatus::Ready, "verifying") => TrustHeadline::Verifying,
            (PublishedIndexStatus::Ready, "observation" | "pending" | "both") => {
                TrustHeadline::ReadyStale
            }
            (PublishedIndexStatus::Ready, _) => TrustHeadline::Stale,
        };
        for status in [
            PublishedIndexStatus::Empty,
            PublishedIndexStatus::Loading,
            PublishedIndexStatus::Ready,
            PublishedIndexStatus::Degraded,
        ] {
            for (name, fresh) in &freshness {
                let headline = TrustHeadline::derive(&status, fresh);
                assert_eq!(headline, expected(&status, name), "{status:?} / {name}");
                let label = headline.label();
                if label.starts_with("Ready") && matches!(fresh, FreshnessStatus::Degraded { .. }) {
                    assert!(
                        label.contains("stale"),
                        "{status:?} / {name}: Ready with degraded freshness needs the stale qualifier"
                    );
                }
                assert_eq!(
                    headline.serves_queries(),
                    matches!(headline, TrustHeadline::Ready | TrustHeadline::ReadyStale),
                    "{status:?} / {name}"
                );
            }
        }
    }

    #[test]
    fn health_status_line_carries_the_stale_qualifier_when_freshness_is_degraded() {
        use crate::index_lifecycle::guidance::health::{
            HealthProcessSections, HealthReportInputs, QuarantineWindow, RuntimeMode,
            RuntimeStatus, render_health_compact, render_health_report,
        };
        let project = TempDir::new().unwrap();
        write_file(project.path(), "main.rs", "fn main() {}\n");
        write_file(project.path(), "locked.rs", "fn locked() {}\n");
        let shared = LiveIndex::load(project.path()).unwrap();
        let scouted = shared
            .scout_plan()
            .expect("cold scout plan")
            .entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some("locked.rs"))
            .expect("scouted locked.rs")
            .clone();
        assert!(
            shared
                .publish_terminal_disposition_at_generation(
                    "locked.rs",
                    scouted,
                    FileDisposition::Unreadable {
                        stage: crate::domain::AccessStage::FullRead,
                        kind: crate::domain::AccessErrorKind::PermissionDenied,
                    },
                    shared.current_project_generation(),
                    shared.published_state().generation,
                )
                .is_some()
        );
        let source_set = shared.published_source_set();
        let generation = source_set.current_generation();
        assert_eq!(generation.health.status, PublishedIndexStatus::Ready);
        assert!(matches!(
            generation.freshness.as_ref(),
            FreshnessStatus::Degraded { .. }
        ));
        let runtime_status = RuntimeStatus {
            mode: RuntimeMode::LocalProcess,
            project_root: None,
            project_id: "project-test".to_string(),
            session_id: "session-test".to_string(),
            index_generation: generation.health.generation,
            project_generation: generation.project_generation,
            reset_project_generation: None,
            load_source: generation.health.load_source,
        };
        let watcher = crate::watcher_state::WatcherInfo::default();
        let inputs = HealthReportInputs {
            source_set: &source_set,
            watcher: &watcher,
            rejected_stale_mutations: 0,
            runtime_status: &runtime_status,
            repo_root: None,
            placement: None,
            persistence: crate::domain::CapabilityStatus::Available,
            session_is_daemon: false,
            worktree_routing: String::new(),
            curation_health: String::new(),
            settled_unreadable: shared.settled_unreadable_paths(),
        };
        let process = HealthProcessSections {
            after_runtime: String::new(),
            worktree_misuse: Err("not observed in this test"),
            trailing: String::new(),
        };
        for report in [
            render_health_report(&inputs, QuarantineWindow::default(), &process),
            render_health_compact(&inputs, &process),
        ] {
            let status = report.lines().next().unwrap_or_default();
            assert!(
                status == "Status: Ready (stale)" || status.starts_with("Status: Ready (stale) | "),
                "degraded freshness must qualify Ready: {report}"
            );
        }
    }

    #[test]
    fn readable_again_path_restarts_its_unreadable_count_from_zero() {
        let project = TempDir::new().unwrap();
        write_file(project.path(), "main.rs", "fn main() {}\n");
        write_file(project.path(), "locked.rs", "fn locked() {}\n");
        let shared = LiveIndex::load(project.path()).unwrap();
        let complete_plan = (*shared.scout_plan().expect("cold scout plan")).clone();
        let project_generation = shared.current_project_generation();
        let mark_unreadable = |shared: &SharedIndex| {
            let scouted = shared
                .scout_plan()
                .expect("plan")
                .entries
                .iter()
                .find(|entry| entry.path.normalized_utf8.as_deref() == Some("locked.rs"))
                .expect("scouted locked.rs")
                .clone();
            assert!(
                shared
                    .publish_terminal_disposition_at_generation(
                        "locked.rs",
                        scouted,
                        FileDisposition::Unreadable {
                            stage: crate::domain::AccessStage::FullRead,
                            kind: crate::domain::AccessErrorKind::PermissionDenied,
                        },
                        project_generation,
                        shared.published_state().generation,
                    )
                    .is_some()
            );
        };
        let sweep = |shared: &SharedIndex| {
            let baseline = shared.scout_plan().map(|plan| (*plan).clone());
            assert!(shared.publish_reconciled_scout_plan_at_generation(
                baseline.as_ref(),
                complete_plan.clone(),
                project_generation,
            ));
        };

        mark_unreadable(&shared);
        for _ in 0..UNREADABLE_SETTLE_SWEEPS {
            sweep(&shared);
        }
        assert_eq!(
            shared.settled_unreadable_paths().len(),
            1,
            "precondition: settled"
        );

        // The file is read successfully again: its count must go.
        write_file(project.path(), "locked.rs", "fn locked_again() {}\n");
        assert!(matches!(
            crate::live_index::single_file::update_file_from_disk(
                &shared,
                project.path(),
                "locked.rs"
            ),
            crate::live_index::single_file::ReindexResult::Reindexed
        ));
        assert!(shared.settled_unreadable_paths().is_empty());

        // A new unreadable spell starts from zero: one sweep does not settle it.
        mark_unreadable(&shared);
        sweep(&shared);
        assert!(
            shared.settled_unreadable_paths().is_empty(),
            "a fresh unreadable spell settled at once"
        );
        assert!(matches!(
            shared.published_generation().freshness.as_ref(),
            FreshnessStatus::Degraded { reason_codes, .. }
                if reason_codes.contains(&FreshnessReason::ReconciliationPending)
        ));
    }

    #[test]
    fn a_latched_gap_survives_an_ordinary_complete_reconcile() {
        let project = TempDir::new().unwrap();
        write_file(
            project.path(),
            "main.rs",
            "fn main() {}
",
        );
        let shared = LiveIndex::load(project.path()).unwrap();
        let complete_plan = (*shared.scout_plan().expect("cold scout plan")).clone();
        let project_generation = shared.current_project_generation();

        shared.latch_observer_gap();
        // Positive control: the latch engaged and reached the published
        // bundle, so the survival asserted below is a real retention and not
        // a reason that was never there.
        assert!(
            matches!(
                shared.published_generation().freshness.as_ref(),
                FreshnessStatus::Degraded { reason_codes, .. }
                    if reason_codes.contains(&FreshnessReason::WatcherUnavailable)
            ),
            "the latch must reach the published bundle"
        );

        // The reconciled-publication lane runs on EVERY ordinary file event and
        // its coverage is Complete in the steady state. If that retired the
        // gap, the first event after any handoff would clear it while proving
        // nothing about the missed window.
        assert!(shared.publish_reconciled_scout_plan_at_generation(
            Some(&complete_plan),
            complete_plan.clone(),
            project_generation,
        ));
        assert!(
            matches!(
                shared.published_generation().freshness.as_ref(),
                FreshnessStatus::Degraded { reason_codes, .. }
                    if reason_codes.contains(&FreshnessReason::WatcherUnavailable)
            ),
            "an ordinary Complete reconcile must not retire an observer gap: it \
             rebuilds present state and proves nothing about the missed window"
        );
    }

    #[test]
    fn degraded_initial_scout_is_published_in_the_trust_bundle() {
        let project = TempDir::new().unwrap();
        write_file(project.path(), "main.rs", "fn main() {}\n");
        let loaded = LiveIndex::load(project.path()).unwrap();
        let mut degraded_plan = (*loaded.scout_plan().expect("cold scout plan")).clone();
        degraded_plan.issues.push(crate::domain::ScoutIssue {
            path_id: Some("transient-walk-entry".to_string()),
            safe_path: Some("temporarily-locked".to_string()),
            kind: crate::domain::ScoutIssueKind::DirectoryEntryUnreadable {
                kind: crate::domain::AccessErrorKind::PermissionDenied,
            },
            safe_message: "directory entry unavailable".to_string(),
        });
        crate::discovery::refresh_scout_plan(&mut degraded_plan).unwrap();
        let shared = SharedIndexHandle::shared_with_scout_plan(
            (*loaded.published_generation().live).clone(),
            degraded_plan,
            crate::discovery::SourceExclusions::default(),
        );

        assert!(matches!(
            shared.freshness_status().as_ref(),
            FreshnessStatus::Degraded { reason_codes, .. }
                if reason_codes.contains(&FreshnessReason::ReconciliationPending)
        ));
        assert!(matches!(
            shared.published_generation().freshness.as_ref(),
            FreshnessStatus::Degraded { reason_codes, .. }
                if reason_codes.contains(&FreshnessReason::ReconciliationPending)
        ));
    }

    #[test]
    fn test_live_index_loaded_at_system_is_recent() {
        use std::time::SystemTime;
        let before = SystemTime::now();
        let shared = LiveIndex::empty();
        let index = shared.read();
        let after = SystemTime::now();
        let ts = index.loaded_at_system();
        assert!(
            ts >= before,
            "loaded_at_system should be >= before creation"
        );
        assert!(ts <= after, "loaded_at_system should be <= after creation");
    }

    #[test]
    fn test_concurrent_readers_no_deadlock() {
        use std::thread;

        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "a.rs", "fn foo() {}");
        write_file(tmp.path(), "b.rs", "fn bar() {}");
        write_file(tmp.path(), "c.rs", "fn baz() {}");

        let shared = LiveIndex::load(tmp.path()).unwrap();

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let shared_clone = Arc::clone(&shared);
                thread::spawn(move || {
                    let index = shared_clone.read();
                    let _ = index.file_count();
                    let _ = index.symbol_count();
                })
            })
            .collect();

        for h in handles {
            h.join().expect("reader thread should not panic");
        }
    }

    // --- LiveIndex mutation methods ---

    fn make_indexed_file_for_mutation(path: &str) -> IndexedFile {
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path(path),
            content: b"fn test() {}".to_vec(),
            symbols: vec![dummy_symbol()],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 12,
            content_hash: "abc123".to_string(),
            references: vec![],
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        }
    }

    fn make_empty_live_index() -> LiveIndex {
        LiveIndex {
            files: HashMap::new(),
            loaded_at: Instant::now(),
            loaded_at_system: SystemTime::now(),
            load_duration: Duration::ZERO,
            cb_state: CircuitBreakerState::new(0.20),
            is_empty: false,
            load_source: IndexLoadSource::FreshLoad,
            snapshot_verify_state: SnapshotVerifyState::NotNeeded,
            reverse_index: HashMap::new(),
            callable_values: Default::default(),
            files_by_basename: HashMap::new(),
            files_by_dir_component: HashMap::new(),
            trigram_index: crate::live_index::trigram::TrigramIndex::new(),
            gitignore: None,
            manifest_entries: Vec::new(),
            coupling_store: None,
            local_empty_reason: Arc::new(parking_lot::RwLock::new(None)),
            indexed_root: None,
            restore_unproven_paths: Vec::new(),
        }
    }

    fn make_manifest_entry(path: &str, size: u64, disposition: FileDisposition) -> CatalogEntry {
        CatalogEntry {
            path: crate::domain::CatalogPath {
                public_id: path.to_string(),
                normalized_utf8: Some(path.to_string()),
            },
            size,
            language: None,
            classification: FileClassification {
                class: crate::domain::FileClass::Text,
                is_generated: false,
                is_test: false,
                is_vendor: false,
                is_config: false,
            },
            disposition,
            content_hash: None,
        }
    }

    #[test]
    fn test_live_index_load_builds_path_indices() {
        let dir = TempDir::new().expect("failed to create tempdir");
        fs::create_dir_all(dir.path().join("src")).expect("failed to create src dir");
        fs::create_dir_all(dir.path().join("tests")).expect("failed to create tests dir");
        write_file(dir.path(), "src/lib.rs", "pub fn lib_fn() {}");
        write_file(dir.path(), "tests/lib.rs", "fn test_lib() {}");

        let shared = LiveIndex::load(dir.path()).expect("LiveIndex::load failed");
        let index = shared.read();

        assert_eq!(
            index.files_by_basename.get("lib.rs"),
            Some(&vec!["src/lib.rs".to_string(), "tests/lib.rs".to_string()])
        );
        assert_eq!(
            index.files_by_dir_component.get("src"),
            Some(&vec!["src/lib.rs".to_string()])
        );
        assert_eq!(
            index.files_by_dir_component.get("tests"),
            Some(&vec!["tests/lib.rs".to_string()])
        );
    }

    #[test]
    fn test_live_index_reload_rebuilds_path_indices() {
        let dir = TempDir::new().expect("failed to create tempdir");
        fs::create_dir_all(dir.path().join("src")).expect("failed to create src dir");
        write_file(dir.path(), "src/alpha.rs", "fn alpha() {}");

        let shared = LiveIndex::load(dir.path()).expect("LiveIndex::load failed");

        fs::remove_file(dir.path().join("src/alpha.rs")).expect("failed to remove alpha");
        fs::create_dir_all(dir.path().join("tests")).expect("failed to create tests dir");
        write_file(dir.path(), "tests/beta.rs", "fn beta() {}");

        {
            let mut index = shared.write();
            index.reload(dir.path()).expect("reload should succeed");
        }

        let index = shared.read();
        assert!(!index.files_by_basename.contains_key("alpha.rs"));
        assert_eq!(
            index.files_by_basename.get("beta.rs"),
            Some(&vec!["tests/beta.rs".to_string()])
        );
        assert!(!index.files_by_dir_component.contains_key("src"));
        assert_eq!(
            index.files_by_dir_component.get("tests"),
            Some(&vec!["tests/beta.rs".to_string()])
        );
    }

    /// P1-04 Kent RED causal control — ordered outside-lock seam.
    ///
    /// `reload_for_binding_with_exclusions` builds the replacement outside the
    /// write lock; a mutation admitted onto the live index in that window must
    /// survive the swap or publish must fail closed (Larry's product fix).
    /// On broken tip the wholesale `swap_and_publish(Arc::new(candidate))` eats
    /// the mutation while reload still returns Ok.
    ///
    /// Slice 0 harm (watcher race): see ignored
    /// `watcher_mutation_during_candidate_build_is_not_discarded` in
    /// `tests/project_index_lifecycle_slice0.rs`.
    #[test]
    fn reload_outside_lock_admitted_mutation_survives_swap_or_publish_fails_closed() {
        let dir = TempDir::new().expect("failed to create tempdir");
        fs::create_dir_all(dir.path().join("src")).expect("failed to create src dir");
        write_file(dir.path(), "src/initial.rs", "fn initial() {}");

        let shared = LiveIndex::load(dir.path()).expect("LiveIndex::load failed");
        let mutation_path = "src/admitted_during_outside_lock_build.rs";
        let shared_for_hook = Arc::clone(&shared);

        let _guard = reload_outside_lock::install(move || {
            let file = make_indexed_file_for_mutation(mutation_path);
            shared_for_hook.update_file(mutation_path.to_string(), file);
            assert!(
                shared_for_hook.read().get_file(mutation_path).is_some(),
                "precondition: mutation must be present on live index at outside-lock seam"
            );
        });

        let reload_result = shared.reload(dir.path());
        assert!(
            reload_result.is_ok(),
            "precondition: reload must succeed (false-success on broken tip)"
        );

        // GREEN contract (Larry): admitted mutation survives swap OR publish fails closed.
        assert!(
            shared.read().get_file(mutation_path).is_some(),
            "P1-04 GREEN contract: a mutation admitted during the outside-lock build \
             window must survive the swap, or publish must fail closed. On broken tip \
             the wholesale swap discards it while reload still returns Ok"
        );
    }

    #[test]
    fn test_dir_component_keys_deduplicate_and_accept_backslashes() {
        assert_eq!(
            dir_component_keys("src\\live_index\\src\\store.rs"),
            vec!["live_index".to_string(), "src".to_string()]
        );
    }

    #[test]
    fn test_update_file_inserts_and_updates_timestamp() {
        let mut index = make_empty_live_index();
        let before = SystemTime::now();
        let file = make_indexed_file_for_mutation("src/new.rs");
        index.update_file("src/new.rs".to_string(), file);
        let after = SystemTime::now();

        assert!(
            index.get_file("src/new.rs").is_some(),
            "file should be inserted"
        );
        assert_eq!(
            index.files_by_basename.get("new.rs"),
            Some(&vec!["src/new.rs".to_string()])
        );
        assert_eq!(
            index.files_by_dir_component.get("src"),
            Some(&vec!["src/new.rs".to_string()])
        );
        let ts = index.loaded_at_system;
        assert!(ts >= before, "loaded_at_system should be >= before update");
        assert!(ts <= after, "loaded_at_system should be <= after update");
    }

    #[test]
    fn test_update_file_replaces_existing() {
        let mut index = make_empty_live_index();
        let file1 = IndexedFile {
            relative_path: "src/foo.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/foo.rs"),
            content: b"fn old() {}".to_vec(),
            symbols: vec![],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 11,
            content_hash: "old_hash".to_string(),
            references: vec![],
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        index.update_file("src/foo.rs".to_string(), file1);

        let file2 = IndexedFile {
            relative_path: "src/foo.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/foo.rs"),
            content: b"fn new() {}".to_vec(),
            symbols: vec![dummy_symbol()],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 11,
            content_hash: "new_hash".to_string(),
            references: vec![],
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        index.update_file("src/foo.rs".to_string(), file2);

        let retrieved = index.get_file("src/foo.rs").unwrap();
        assert_eq!(
            retrieved.content_hash, "new_hash",
            "should have replaced the file"
        );
        assert_eq!(index.file_count(), 1, "should still have exactly 1 file");
        assert_eq!(
            index.files_by_basename.get("foo.rs"),
            Some(&vec!["src/foo.rs".to_string()])
        );
        assert_eq!(
            index.files_by_dir_component.get("src"),
            Some(&vec!["src/foo.rs".to_string()])
        );
    }

    #[test]
    fn test_add_file_inserts_new() {
        let mut index = make_empty_live_index();
        assert_eq!(index.file_count(), 0);

        let file = make_indexed_file_for_mutation("src/new.rs");
        index.add_file("src/new.rs".to_string(), file);

        assert_eq!(
            index.file_count(),
            1,
            "file count should increase by 1 after add_file"
        );
        assert!(index.get_file("src/new.rs").is_some());
    }

    #[test]
    fn test_remove_file_removes_existing() {
        let mut index = make_empty_live_index();
        let file = make_indexed_file_for_mutation("src/to_delete.rs");
        index.update_file("src/to_delete.rs".to_string(), file);
        assert_eq!(index.file_count(), 1);
        assert_eq!(index.tier_counts(), (1, 0, 0));

        index.remove_file("src/to_delete.rs");
        assert!(
            index.get_file("src/to_delete.rs").is_none(),
            "file should be removed"
        );
        assert_eq!(index.file_count(), 0);
        assert_eq!(
            index.tier_counts(),
            (0, 0, 0),
            "removal must clear the canonical manifest entry with the indexed bytes"
        );
        assert!(!index.files_by_basename.contains_key("to_delete.rs"));
        assert!(!index.files_by_dir_component.contains_key("src"));
    }

    #[test]
    fn test_remove_file_nonexistent_is_noop() {
        let mut index = make_empty_live_index();
        // Set a known timestamp
        let known_ts = index.loaded_at_system;
        // Small sleep to ensure any timestamp update would be different
        std::thread::sleep(Duration::from_millis(5));

        index.remove_file("nonexistent.rs");

        assert_eq!(
            index.loaded_at_system, known_ts,
            "loaded_at_system must NOT change when removing non-existent file"
        );
    }

    #[test]
    fn test_file_count_after_mutations() {
        let mut index = make_empty_live_index();
        assert_eq!(index.file_count(), 0);

        index.add_file("a.rs".to_string(), make_indexed_file_for_mutation("a.rs"));
        assert_eq!(index.file_count(), 1);

        index.add_file("b.rs".to_string(), make_indexed_file_for_mutation("b.rs"));
        assert_eq!(index.file_count(), 2);

        index.update_file("a.rs".to_string(), make_indexed_file_for_mutation("a.rs"));
        assert_eq!(index.file_count(), 2, "update does not add a new entry");

        index.remove_file("a.rs");
        assert_eq!(index.file_count(), 1);

        index.remove_file("nonexistent.rs");
        assert_eq!(
            index.file_count(),
            1,
            "removing nonexistent does not change count"
        );
    }

    // --- Cross-reference fields and reverse index ---

    fn make_ref(name: &str, kind: ReferenceKind, line: u32) -> ReferenceRecord {
        ReferenceRecord {
            name: name.to_string(),
            qualified_name: None,
            kind,
            byte_range: (0, 1),
            line_range: (line, line),
            enclosing_symbol_index: None,
        }
    }

    fn make_indexed_file_with_refs(path: &str, refs: Vec<ReferenceRecord>) -> IndexedFile {
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path(path),
            content: b"fn test() {}".to_vec(),
            symbols: vec![],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 12,
            content_hash: "abc".to_string(),
            references: refs,
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        }
    }

    #[test]
    fn test_indexed_file_from_parse_result_transfers_refs_and_alias_map() {
        use std::collections::HashMap;
        let mut alias_map = HashMap::new();
        alias_map.insert("Map".to_string(), "HashMap".to_string());
        let refs = vec![make_ref("foo", ReferenceKind::Call, 1)];

        let result = FileProcessingResult {
            relative_path: "test.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("test.rs"),
            outcome: FileOutcome::Processed,
            parse_diagnostic: None,
            symbols: vec![],
            byte_len: 0,
            content_hash: "abc".to_string(),
            references: refs.clone(),
            alias_map: alias_map.clone(),
        };

        let indexed = IndexedFile::from_parse_result(result, vec![]);
        assert_eq!(indexed.references.len(), 1);
        assert_eq!(indexed.references[0].name, "foo");
        assert_eq!(
            indexed.alias_map.get("Map").map(|s| s.as_str()),
            Some("HashMap")
        );
    }

    #[test]
    fn publishing_and_removing_a_ref_source_bumps_registry_without_touching_current_lane() {
        let handle = SharedIndexHandle::new(LiveIndex::from_source_files(HashMap::new()));
        let before = handle.published_source_set();
        let before_registry = before.registry_generation;
        let current_id = before.current_source_id.clone();
        let current_lane = before.current_generation();
        let (before_pub, before_content, before_project) = (
            current_lane.publication_generation,
            current_lane.content_generation,
            current_lane.project_generation,
        );

        let ref_gen = handle.build_ref_source_generation(
            LiveIndex::from_source_files(HashMap::new()),
            crate::domain::index::RepositoryId::new("repo-under-test"),
            "refs/heads/feature",
            "0123456789abcdef0123456789abcdef01234567",
            crate::domain::CoverageStatus::Complete,
        );
        let ref_source_id = ref_gen
            .source
            .as_ref()
            .expect("ref source identity")
            .source_id
            .clone();
        assert_ne!(ref_source_id, current_id);
        handle.publish_ref_source(ref_gen);

        let after = handle.published_source_set();
        assert_eq!(
            after.registry_generation,
            before_registry + 1,
            "registry bumps"
        );
        assert_eq!(after.sources.len(), 2);
        assert!(after.sources.contains_key(&ref_source_id));
        assert_eq!(after.current_source_id, current_id);
        let after_current = after.current_generation();
        assert_eq!(after_current.publication_generation, before_pub);
        assert_eq!(after_current.content_generation, before_content);
        assert_eq!(
            after_current.project_generation, before_project,
            "a P1 ref add must not advance the current lane's generations"
        );

        assert!(handle.remove_ref_source(&ref_source_id));
        let removed = handle.published_source_set();
        assert_eq!(removed.registry_generation, before_registry + 2);
        assert_eq!(removed.sources.len(), 1);
        assert!(!removed.sources.contains_key(&ref_source_id));
        assert!(
            !handle.remove_ref_source(&current_id),
            "the current lane can never be removed as a ref source"
        );
    }

    #[test]
    fn p0_publishes_preserve_published_ref_lanes() {
        // L-R13 / L-G07 regression: a P0 (current-worktree) publish must replace
        // only the current lane and preserve every published P1 ref lane. Before
        // the fix, swap_and_publish / publish_prepared_{bridge,authority} rebuilt
        // the source map with only the current lane, silently dropping refs.
        let handle = SharedIndexHandle::new(LiveIndex::from_source_files(HashMap::new()));
        let current_id = handle.published_source_set().current_source_id.clone();

        let ref_gen = handle.build_ref_source_generation(
            LiveIndex::from_source_files(HashMap::new()),
            crate::domain::index::RepositoryId::new("repo-under-test"),
            "refs/heads/feature",
            "0123456789abcdef0123456789abcdef01234567",
            crate::domain::CoverageStatus::Complete,
        );
        let ref_source_id = ref_gen
            .source
            .as_ref()
            .expect("ref source identity")
            .source_id
            .clone();
        handle.publish_ref_source(ref_gen);
        assert_eq!(handle.published_source_set().sources.len(), 2);

        // A P0 content publish must keep the ref lane and advance the current lane.
        let before = handle.published_source_set();
        handle.swap_and_publish(LiveIndex::from_source_files(HashMap::new()));
        let after = handle.published_source_set();
        assert!(
            after.sources.contains_key(&ref_source_id),
            "a P0 content publish must not drop a published ref lane"
        );
        assert_eq!(after.current_source_id, current_id);
        assert!(
            after.registry_generation > before.registry_generation,
            "a source-map change advances registry_generation"
        );
        assert!(
            after.current_generation().publication_generation
                > before.current_generation().publication_generation,
            "the current lane advances on a P0 publish"
        );

        // A prepared-authority P0 publish must also keep the ref lane.
        let prepared = handle.prepare_authority_rebuild();
        assert!(handle.publish_prepared_authority(prepared));
        let after_auth = handle.published_source_set();
        assert!(
            after_auth.sources.contains_key(&ref_source_id),
            "a P0 authority publish must not drop a published ref lane"
        );
        assert_eq!(after_auth.sources.len(), 2);
    }

    #[test]
    fn test_rebuild_reverse_index_builds_name_to_locations() {
        let mut index = make_empty_live_index();

        let refs_a = vec![
            make_ref("process", ReferenceKind::Call, 5),
            make_ref("load", ReferenceKind::Call, 10),
        ];
        let refs_b = vec![make_ref("process", ReferenceKind::Call, 3)];

        index.add_file(
            "a.rs".to_string(),
            make_indexed_file_with_refs("a.rs", refs_a),
        );
        index.add_file(
            "b.rs".to_string(),
            make_indexed_file_with_refs("b.rs", refs_b),
        );

        // process appears in both files
        let locs = index
            .reverse_index
            .get("process")
            .expect("process should be in reverse index");
        assert_eq!(locs.len(), 2, "process referenced in 2 files");

        // load appears only in a.rs
        let locs_load = index
            .reverse_index
            .get("load")
            .expect("load should be in reverse index");
        assert_eq!(locs_load.len(), 1);
        assert_eq!(locs_load[0].file_path, "a.rs");
        assert_eq!(locs_load[0].reference_idx, 1);
    }

    #[test]
    fn test_rebuild_reverse_index_consistent_after_update_file() {
        let mut index = make_empty_live_index();

        let refs_old = vec![make_ref("old_func", ReferenceKind::Call, 1)];
        index.add_file(
            "src.rs".to_string(),
            make_indexed_file_with_refs("src.rs", refs_old),
        );
        assert!(index.reverse_index.contains_key("old_func"));

        let refs_new = vec![make_ref("new_func", ReferenceKind::Call, 1)];
        index.update_file(
            "src.rs".to_string(),
            make_indexed_file_with_refs("src.rs", refs_new),
        );

        assert!(
            !index.reverse_index.contains_key("old_func"),
            "stale entry should be gone"
        );
        assert!(
            index.reverse_index.contains_key("new_func"),
            "new entry should be present"
        );
    }

    #[test]
    fn test_rebuild_reverse_index_excludes_removed_file() {
        let mut index = make_empty_live_index();

        let refs = vec![make_ref("target_fn", ReferenceKind::Call, 2)];
        index.add_file(
            "will_delete.rs".to_string(),
            make_indexed_file_with_refs("will_delete.rs", refs),
        );
        assert!(index.reverse_index.contains_key("target_fn"));

        index.remove_file("will_delete.rs");
        assert!(
            !index.reverse_index.contains_key("target_fn"),
            "removed file's refs should be gone"
        );
    }

    #[test]
    fn test_empty_live_index_has_empty_reverse_index() {
        let index = make_empty_live_index();
        assert!(
            index.reverse_index.is_empty(),
            "fresh index should have empty reverse index"
        );
    }

    #[test]
    fn test_incremental_reverse_index_matches_full_rebuild() {
        let mut index = make_empty_live_index();

        // Add two files with overlapping references
        let refs_a = vec![
            make_ref("shared_fn", ReferenceKind::Call, 1),
            make_ref("only_a", ReferenceKind::Call, 5),
        ];
        let refs_b = vec![
            make_ref("shared_fn", ReferenceKind::Call, 2),
            make_ref("only_b", ReferenceKind::Call, 8),
        ];
        index.add_file(
            "a.rs".to_string(),
            make_indexed_file_with_refs("a.rs", refs_a),
        );
        index.add_file(
            "b.rs".to_string(),
            make_indexed_file_with_refs("b.rs", refs_b),
        );

        // Update a.rs with new references (triggers incremental update)
        let refs_a_new = vec![
            make_ref("shared_fn", ReferenceKind::Call, 1),
            make_ref("replaced_a", ReferenceKind::Call, 10),
        ];
        index.update_file(
            "a.rs".to_string(),
            make_indexed_file_with_refs("a.rs", refs_a_new),
        );

        // Snapshot the incremental result
        let incremental: HashMap<String, Vec<(String, u32)>> = index
            .reverse_index
            .iter()
            .map(|(k, v)| {
                let mut locs: Vec<(String, u32)> = v
                    .iter()
                    .map(|l| (l.file_path.clone(), l.reference_idx))
                    .collect();
                locs.sort();
                (k.clone(), locs)
            })
            .collect();

        // Now do a full rebuild and compare
        index.rebuild_reverse_index();
        let full_rebuild: HashMap<String, Vec<(String, u32)>> = index
            .reverse_index
            .iter()
            .map(|(k, v)| {
                let mut locs: Vec<(String, u32)> = v
                    .iter()
                    .map(|l| (l.file_path.clone(), l.reference_idx))
                    .collect();
                locs.sort();
                (k.clone(), locs)
            })
            .collect();

        assert_eq!(
            incremental, full_rebuild,
            "incremental update should produce same result as full rebuild"
        );

        // Verify specific expectations
        assert!(
            !index.reverse_index.contains_key("only_a"),
            "only_a should be gone after update"
        );
        assert!(
            index.reverse_index.contains_key("replaced_a"),
            "replaced_a should be present"
        );
        assert!(
            index.reverse_index.contains_key("only_b"),
            "only_b should still be present from b.rs"
        );
        let shared = index.reverse_index.get("shared_fn").unwrap();
        assert_eq!(shared.len(), 2, "shared_fn still referenced in both files");
    }

    #[test]
    fn test_incremental_reverse_index_remove() {
        let mut index = make_empty_live_index();

        let refs_a = vec![
            make_ref("common", ReferenceKind::Call, 1),
            make_ref("unique_a", ReferenceKind::Call, 3),
        ];
        let refs_b = vec![
            make_ref("common", ReferenceKind::Call, 2),
            make_ref("unique_b", ReferenceKind::Call, 4),
        ];
        index.add_file(
            "a.rs".to_string(),
            make_indexed_file_with_refs("a.rs", refs_a),
        );
        index.add_file(
            "b.rs".to_string(),
            make_indexed_file_with_refs("b.rs", refs_b),
        );

        // Remove a.rs
        index.remove_file("a.rs");

        // unique_a should be gone entirely
        assert!(
            !index.reverse_index.contains_key("unique_a"),
            "unique_a should be removed with a.rs"
        );
        // unique_b should remain
        assert!(
            index.reverse_index.contains_key("unique_b"),
            "unique_b should survive"
        );
        // common should only have b.rs
        let common_locs = index
            .reverse_index
            .get("common")
            .expect("common should still exist from b.rs");
        assert_eq!(common_locs.len(), 1);
        assert_eq!(common_locs[0].file_path, "b.rs");

        // Verify incremental matches full rebuild
        let incremental: HashMap<String, Vec<(String, u32)>> = index
            .reverse_index
            .iter()
            .map(|(k, v)| {
                let mut locs: Vec<(String, u32)> = v
                    .iter()
                    .map(|l| (l.file_path.clone(), l.reference_idx))
                    .collect();
                locs.sort();
                (k.clone(), locs)
            })
            .collect();

        index.rebuild_reverse_index();
        let full_rebuild: HashMap<String, Vec<(String, u32)>> = index
            .reverse_index
            .iter()
            .map(|(k, v)| {
                let mut locs: Vec<(String, u32)> = v
                    .iter()
                    .map(|l| (l.file_path.clone(), l.reference_idx))
                    .collect();
                locs.sort();
                (k.clone(), locs)
            })
            .collect();

        assert_eq!(
            incremental, full_rebuild,
            "incremental remove should match full rebuild"
        );
    }

    // --- CR2: circuit-breaker determinism test ---

    #[test]
    fn test_circuit_breaker_deterministic_after_sort() {
        // Simulate what the store does: collect parse results from par_iter (nondeterministic
        // order), sort by path, then walk sequentially recording success/failure.
        // We verify that two different orderings of the same results, after sorting,
        // produce the same trip point.

        // 10 entries: "a/f00.rs"–"a/f04.rs" succeed, "a/f05.rs"–"a/f09.rs" fail (50% failure).
        // After sorting alphabetically the failures are always in positions 5-9.
        // The circuit breaker threshold is 20%, min-file guard is 5.
        // After processing f05 (6 total, 1 fail so far) rate=16% → no trip.
        // After processing f06 (7 total, 2 fail) rate=28% → trips.

        let mut results: Vec<(String, bool)> = vec![
            ("a/f00.rs".to_string(), true),
            ("a/f01.rs".to_string(), true),
            ("a/f02.rs".to_string(), true),
            ("a/f03.rs".to_string(), true),
            ("a/f04.rs".to_string(), true),
            ("a/f05.rs".to_string(), false),
            ("a/f06.rs".to_string(), false),
            ("a/f07.rs".to_string(), false),
            ("a/f08.rs".to_string(), false),
            ("a/f09.rs".to_string(), false),
        ];

        // Helper: run CB logic over a slice and return the path where it tripped.
        let run_cb = |items: &[(String, bool)]| -> Option<String> {
            let cb = CircuitBreakerState::new(0.20);
            for (path, ok) in items {
                if *ok {
                    cb.record_success();
                } else {
                    cb.record_failure(path, "parse error");
                }
                if cb.should_abort() {
                    return Some(path.clone());
                }
            }
            None
        };

        // Sorted order → deterministic trip point.
        results.sort_by(|a, b| a.0.cmp(&b.0));
        let trip_sorted = run_cb(&results);

        // Reversed order (simulates a different par_iter ordering).
        results.reverse();
        results.sort_by(|a, b| a.0.cmp(&b.0)); // sort again — same as before
        let trip_sorted2 = run_cb(&results);

        // Both sorted runs must trip at the same file.
        assert_eq!(
            trip_sorted, trip_sorted2,
            "sorted runs must trip at the same path"
        );
        assert!(trip_sorted.is_some(), "circuit breaker should have tripped");

        // Without sorting (reverse order): failures come first, CB trips earlier.
        let mut reversed: Vec<(String, bool)> = results.clone();
        reversed.reverse(); // failures first
        let trip_unsorted = run_cb(&reversed);

        // The unsorted trip path differs from the sorted one, proving sort matters.
        // (Both will trip, but at different paths.)
        assert_ne!(
            trip_sorted, trip_unsorted,
            "unsorted order should trip at a different (earlier) path, proving sort is needed"
        );
    }

    #[test]
    fn circuit_breaker_tail_retains_aborted_dispositions() {
        let parse_results = (0..10)
            .map(|index| {
                let path = format!("a/f{index:02}.rs");
                let outcome = if index < 5 {
                    FileOutcome::Processed
                } else {
                    FileOutcome::Failed {
                        error: "parse failed".to_string(),
                    }
                };
                let mut result = make_result(outcome, vec![]);
                result.relative_path = path.clone();
                let indexed = IndexedFile::from_parse_result(result, b"fixture".to_vec());
                (path, indexed)
            })
            .collect();

        let folded = fold_parse_results_for_scope(
            parse_results,
            CircuitBreakerState::new(0.20),
            CircuitBreakerScope::new(
                PathBuf::from("source-a"),
                crate::domain::IndexTargets::Code,
                "parse",
            ),
        );
        let aborted_paths: Vec<_> = folded
            .dispositions
            .iter()
            .filter_map(|(path, disposition)| {
                matches!(
                    disposition,
                    crate::domain::FileDisposition::AbortedCircuitBreaker
                )
                .then_some(path.as_str())
            })
            .collect();

        assert_eq!(folded.dispositions.len(), 10);
        assert_eq!(aborted_paths, ["a/f07.rs", "a/f08.rs", "a/f09.rs"]);
        assert!(folded.files.contains_key("a/f06.rs"));
        assert!(!folded.files.contains_key("a/f07.rs"));
    }

    #[test]
    fn circuit_breaker_trip_is_scoped_and_degraded() {
        let results = |fail_after: Option<usize>| {
            (0..10)
                .map(|index| {
                    let path = format!("a/f{index:02}.rs");
                    let outcome = if fail_after.is_some_and(|start| index >= start) {
                        FileOutcome::Failed {
                            error: "parse failed".to_string(),
                        }
                    } else {
                        FileOutcome::Processed
                    };
                    let mut result = make_result(outcome, vec![]);
                    result.relative_path = path.clone();
                    (
                        path,
                        IndexedFile::from_parse_result(result, b"fixture".to_vec()),
                    )
                })
                .collect()
        };
        let tripped_scope = CircuitBreakerScope::new(
            PathBuf::from("source-a"),
            crate::domain::IndexTargets::Code,
            "parse",
        );
        let unaffected_scopes = [
            CircuitBreakerScope::new(
                PathBuf::from("source-a"),
                crate::domain::IndexTargets::Knowledge,
                "parse",
            ),
            CircuitBreakerScope::new(
                PathBuf::from("source-a"),
                crate::domain::IndexTargets::Code,
                "stable-read",
            ),
            CircuitBreakerScope::new(
                PathBuf::from("source-b"),
                crate::domain::IndexTargets::Code,
                "parse",
            ),
        ];

        let tripped = fold_parse_results_for_scope(
            results(Some(5)),
            CircuitBreakerState::new(0.20),
            tripped_scope.clone(),
        );
        assert_eq!(tripped.coverage, crate::domain::CoverageStatus::Degraded);
        assert_eq!(
            tripped
                .dispositions
                .iter()
                .filter(|(_, disposition)| matches!(
                    disposition,
                    crate::domain::FileDisposition::AbortedCircuitBreaker
                ))
                .count(),
            3
        );
        for scope in unaffected_scopes {
            let unaffected =
                fold_parse_results_for_scope(results(None), CircuitBreakerState::new(0.20), scope);
            assert_eq!(unaffected.coverage, crate::domain::CoverageStatus::Complete);
            assert_eq!(unaffected.files.len(), 10);
            assert!(
                unaffected
                    .dispositions
                    .iter()
                    .all(|(_, disposition)| !matches!(
                        disposition,
                        crate::domain::FileDisposition::AbortedCircuitBreaker
                    ))
            );
        }
    }

    /// SF-009: surfacing of indexed-but-untracked files, and the opt-in
    /// exclude-untracked admission policy. The mechanism in the original bug report
    /// (text scratch files inflating symbol counts) is REFUTED — these tests both
    /// document that the reported bug does not reproduce and exercise the real
    /// surfacing fix.
    mod sf009_untracked_surfacing {
        use super::*;
        use crate::discovery::{self, EXCLUDE_UNTRACKED_ENV};

        /// Serialize all tests that touch the process-global
        /// `SYMFORGE_EXCLUDE_UNTRACKED` env var.
        static EXCLUDE_UNTRACKED_ENV_LOCK: StdMutex<()> = StdMutex::new(());

        /// RAII guard for the process-global `SYMFORGE_EXCLUDE_UNTRACKED` env var.
        /// Restores the previous value on drop so the flag never leaks across tests.
        /// Callers must hold `EXCLUDE_UNTRACKED_ENV_LOCK` for the guard's lifetime.
        struct ExcludeUntrackedEnvGuard {
            previous: Option<String>,
        }

        #[allow(unsafe_code)] // test-only env guard serializes the exclude-untracked flag.
        impl ExcludeUntrackedEnvGuard {
            fn set(value: Option<&str>) -> Self {
                let previous = std::env::var(EXCLUDE_UNTRACKED_ENV).ok();
                // SAFETY: callers hold EXCLUDE_UNTRACKED_ENV_LOCK; these tests run single-threaded.
                unsafe {
                    match value {
                        Some(v) => std::env::set_var(EXCLUDE_UNTRACKED_ENV, v),
                        None => std::env::remove_var(EXCLUDE_UNTRACKED_ENV),
                    }
                }
                Self { previous }
            }

            /// Set the live env var to `value` WITHOUT changing the saved
            /// original, so restore-on-drop stays correct across phase
            /// transitions.
            fn apply(&self, value: Option<&str>) {
                // SAFETY: callers hold EXCLUDE_UNTRACKED_ENV_LOCK; these tests run single-threaded.
                unsafe {
                    match value {
                        Some(v) => std::env::set_var(EXCLUDE_UNTRACKED_ENV, v),
                        None => std::env::remove_var(EXCLUDE_UNTRACKED_ENV),
                    }
                }
            }
        }

        #[allow(unsafe_code)] // test-only env guard restores the serialized exclude-untracked flag.
        impl Drop for ExcludeUntrackedEnvGuard {
            fn drop(&mut self) {
                // SAFETY: callers hold EXCLUDE_UNTRACKED_ENV_LOCK; these tests run single-threaded.
                unsafe {
                    match self.previous.as_deref() {
                        Some(v) => std::env::set_var(EXCLUDE_UNTRACKED_ENV, v),
                        None => std::env::remove_var(EXCLUDE_UNTRACKED_ENV),
                    }
                }
            }
        }

        fn git(root: &Path, args: &[&str]) {
            let status = crate::process_util::hidden_command("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("git command should run");
            assert!(
                status.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&status.stderr)
            );
        }

        fn init_repo(root: &Path) {
            git(root, &["init"]);
            git(root, &["config", "user.email", "test@test.com"]);
            git(root, &["config", "user.name", "Test"]);
        }

        /// Documents that the report's stated mechanism does NOT reproduce:
        /// repository-owned dotfiles are deliberately discovered. Safe UTF-8
        /// text is generic knowledge and therefore resident, but still produces
        /// zero code symbols.
        #[test]
        fn report_bug_does_not_reproduce_generic_text_has_zero_code_symbols() {
            let tmp = TempDir::new().unwrap();
            init_repo(tmp.path());
            write_file(tmp.path(), "src/main.rs", "fn main() {}");
            write_file(tmp.path(), "notes.txt", "scratch notes, unknown ext");
            write_file(tmp.path(), ".probe.txt", "dotfile scratch");
            git(tmp.path(), &["add", "src/main.rs", "notes.txt"]);
            git(tmp.path(), &["commit", "-m", "init"]);

            let entries = discovery::discover_all_files(tmp.path()).unwrap();
            let paths: Vec<&str> = entries.iter().map(|e| e.relative_path.as_str()).collect();

            // Repository-owned hidden knowledge is discoverable; hidden-path
            // filtering is reserved for VCS/runtime internals.
            assert!(
                paths.contains(&".probe.txt"),
                "repository-owned dotfile should reach admission: {paths:?}"
            );
            // Both text files use the authoritative generic-text language.
            let notes = entries
                .iter()
                .find(|e| e.relative_path == "notes.txt")
                .expect("notes.txt should be discovered");
            assert_eq!(notes.language, Some(LanguageId::Text));
            let probe = entries
                .iter()
                .find(|e| e.relative_path == ".probe.txt")
                .expect(".probe.txt should be discovered");
            assert_eq!(probe.language, Some(LanguageId::Text));

            // Both files are resident knowledge, but neither contributes symbols.
            let shared = LiveIndex::load(tmp.path()).unwrap();
            let index = shared.read();
            for path in ["notes.txt", ".probe.txt"] {
                let file = index
                    .get_file(path)
                    .unwrap_or_else(|| panic!("generic knowledge file missing: {path}"));
                assert_eq!(file.language, LanguageId::Text);
                assert!(file.symbols.is_empty());
                assert!(matches!(
                    index
                        .manifest_entries
                        .iter()
                        .find(|entry| entry.path.normalized_utf8.as_deref() == Some(path))
                        .map(|entry| &entry.disposition),
                    Some(FileDisposition::Indexed {
                        targets: crate::domain::IndexTargets::Knowledge,
                        ..
                    })
                ));
            }
        }

        /// A non-dotfile untracked recognized-extension source file is surfaced as
        /// `untracked_indexed == 1` and rendered in the health line.
        #[test]
        fn untracked_recognized_ext_file_is_surfaced() {
            let tmp = TempDir::new().unwrap();
            init_repo(tmp.path());
            write_file(tmp.path(), "src/main.rs", "fn main() {}");
            git(tmp.path(), &["add", "src/main.rs"]);
            git(tmp.path(), &["commit", "-m", "init"]);
            // Untracked recognized-extension source (NOT git-added).
            write_file(tmp.path(), "scratch.rs", "fn scratch() {}");

            let shared = LiveIndex::load(tmp.path()).unwrap();
            let index = shared.read();
            let stats = index.health_stats();

            assert_eq!(
                stats.untracked_indexed, 1,
                "exactly one untracked recognized-ext indexed file expected"
            );

            // The health-report rendering lives in the server-gated `protocol`
            // module, so assert it only when `server` is compiled. The engine-side
            // `untracked_indexed` stat above is still exercised under `embed`.
            #[cfg(feature = "server")]
            {
                let report = crate::protocol::format::health_report_from_stats("Ready", &stats, 0);
                assert!(
                    report.contains("indexed untracked files: 1"),
                    "health line should surface the untracked count: {report}"
                );
            }
        }

        /// FAIL-OPEN: a plain tempdir with NO git repository must report
        /// `untracked_indexed == 0` — NOT every-file-counts.
        #[test]
        fn fail_open_no_git_repo_reports_zero() {
            let tmp = TempDir::new().unwrap();
            // No `git init`. Several recognized-extension source files.
            write_file(tmp.path(), "src/main.rs", "fn main() {}");
            write_file(tmp.path(), "src/lib.rs", "pub fn lib() {}");
            write_file(tmp.path(), "scratch.rs", "fn scratch() {}");

            let shared = LiveIndex::load(tmp.path()).unwrap();
            let index = shared.read();
            let stats = index.health_stats();

            assert_eq!(
                stats.untracked_indexed, 0,
                "with no git repo the feature must fail open to 0, not count every file"
            );
            // Server-gated formatter assertion (see note above); the engine-side
            // fail-open `untracked_indexed == 0` check above runs under `embed`.
            #[cfg(feature = "server")]
            {
                let report = crate::protocol::format::health_report_from_stats("Ready", &stats, 0);
                assert!(
                    !report.contains("indexed untracked files:"),
                    "no untracked line should appear when the count is 0: {report}"
                );
            }
        }

        /// A fully-tracked repo reports `untracked_indexed == 0`.
        #[test]
        fn fully_tracked_repo_reports_zero() {
            let tmp = TempDir::new().unwrap();
            init_repo(tmp.path());
            write_file(tmp.path(), "src/main.rs", "fn main() {}");
            write_file(tmp.path(), "src/lib.rs", "pub fn lib() {}");
            git(tmp.path(), &["add", "."]);
            git(tmp.path(), &["commit", "-m", "init"]);

            let shared = LiveIndex::load(tmp.path()).unwrap();
            let index = shared.read();
            let stats = index.health_stats();

            assert_eq!(
                stats.untracked_indexed, 0,
                "a fully-tracked repo must report zero untracked indexed files"
            );
        }

        /// Opt-in `SYMFORGE_EXCLUDE_UNTRACKED` demotes untracked recognized-ext
        /// files out of Tier-1; with the default OFF it is a strict no-op.
        #[test]
        fn exclude_untracked_env_gate_demotes_only_when_enabled() {
            let _lock = EXCLUDE_UNTRACKED_ENV_LOCK.lock().unwrap();
            // One RAII guard for the whole test: it captures the ORIGINAL value once
            // and restores it on drop (even on panic). Phase transitions use
            // `apply()`, which mutates the live env WITHOUT touching the saved
            // original, so the restore-on-drop is always correct.
            let env = ExcludeUntrackedEnvGuard::set(None);

            let tmp = TempDir::new().unwrap();
            init_repo(tmp.path());
            write_file(tmp.path(), "src/main.rs", "fn main() {}");
            git(tmp.path(), &["add", "src/main.rs"]);
            git(tmp.path(), &["commit", "-m", "init"]);
            write_file(tmp.path(), "scratch.rs", "fn scratch() {}");

            // Default OFF: untracked file is still admitted (Tier-1), only surfaced.
            {
                assert!(!discovery::exclude_untracked_enabled());
                let shared = LiveIndex::load(tmp.path()).unwrap();
                let index = shared.read();
                assert!(
                    index.files.contains_key("scratch.rs"),
                    "default policy must still index the untracked file (admission unchanged)"
                );
                assert_eq!(index.health_stats().untracked_indexed, 1);
            }

            // Opt-in ON: untracked recognized-ext file is demoted to Tier-2.
            env.apply(Some("1"));
            {
                assert!(discovery::exclude_untracked_enabled());
                let shared = LiveIndex::load(tmp.path()).unwrap();
                let index = shared.read();
                assert!(
                    !index.files.contains_key("scratch.rs"),
                    "with the opt-in policy ON the untracked file is demoted out of Tier-1"
                );
                assert!(
                    index.files.contains_key("src/main.rs"),
                    "tracked files remain Tier-1 under the opt-in policy"
                );
                // Demoted to Tier-2: recorded as a skipped file with the Untracked reason.
                assert!(
                    index
                        .compatibility_skipped_files()
                        .iter()
                        .any(|sf| sf.path == "scratch.rs"
                            && sf.reason() == Some(crate::domain::index::SkipReason::Untracked)),
                    "demoted file should be a Tier-2 skip with the Untracked reason"
                );
                // It is no longer a Tier-1 file, so it does not count as untracked-indexed.
                assert_eq!(index.health_stats().untracked_indexed, 0);
            }
            // `env` restores the original env state on drop.
        }
    }

    #[test]
    fn test_tier_counts() {
        let mut index = make_empty_live_index();
        assert_eq!(index.tier_counts(), (0, 0, 0));

        index.manifest_entries.extend([
            make_manifest_entry(
                "model.bin",
                1000,
                FileDisposition::MetadataOnly {
                    reason: MetadataOnlyReason::GeneratedOrVendor,
                },
            ),
            make_manifest_entry(
                "huge.dat",
                200_000_000,
                FileDisposition::HardSkip {
                    reason: HardSkipReason::PerFileCeiling,
                },
            ),
        ]);

        assert_eq!(index.tier_counts(), (0, 1, 1));
    }

    /// SF-012(A): a small, non-binary file whose extension maps to no supported
    /// grammar must be admitted Tier-2 (metadata-only / unsupported-language) by
    /// the real `LiveIndex::load` admission pipeline — not dropped into a
    /// contradictory Tier-1/Normal `SkippedFile` that vanishes from tier counts.
    /// This is the corpus case (redis `.tcl`/`.sh`, phoenix `.eex`, extensionless
    /// `LICENSE`/`Makefile`).
    #[test]
    fn load_routes_unknown_utf8_files_as_generic_knowledge() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "src/main.rs", "fn main() {}");
        write_file(
            tmp.path(),
            "tests/unit/foo.tcl",
            "proc foo {} { return 1 }\n",
        );
        write_file(tmp.path(), "scripts/setup.sh", "#!/bin/sh\necho hi\n");
        write_file(tmp.path(), "LICENSE", "MIT License\n");

        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();

        let (tier1, tier2, tier3) = index.tier_counts();
        assert_eq!(
            tier1, 4,
            "safe UTF-8 files must be resident Tier-1 evidence"
        );
        assert_eq!(tier2, 0);
        assert_eq!(tier3, 0);

        for path in ["tests/unit/foo.tcl", "scripts/setup.sh", "LICENSE"] {
            let file = index
                .get_file(path)
                .unwrap_or_else(|| panic!("generic knowledge file missing: {path}"));
            assert_eq!(file.language, LanguageId::Text);
            assert!(file.classification.is_text());
            assert!(file.symbols.is_empty());
            assert!(matches!(
                index
                    .manifest_entries
                    .iter()
                    .find(|entry| entry.path.normalized_utf8.as_deref() == Some(path))
                    .map(|entry| &entry.disposition),
                Some(crate::domain::FileDisposition::Indexed {
                    targets: crate::domain::IndexTargets::Knowledge,
                    ..
                })
            ));
        }
    }

    #[test]
    fn unknown_utf8_file_becomes_generic_knowledge() {
        let tmp = TempDir::new().unwrap();
        let exact = b"first fact\r\nsecond fact without final newline";
        let path = tmp.path().join("notes").join("facts.unknown-format");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, exact).unwrap();

        let shared = LiveIndex::load(tmp.path()).expect("generic UTF-8 load must succeed");
        let index = shared.read();
        let file = index
            .get_file("notes/facts.unknown-format")
            .expect("safe unknown UTF-8 must become resident knowledge");

        assert_eq!(file.language, LanguageId::Text);
        assert!(file.classification.is_text());
        assert_eq!(file.content.as_slice(), exact);
        assert!(file.symbols.is_empty());

        let disposition = index
            .manifest_entries
            .iter()
            .find(|entry| {
                entry.path.normalized_utf8.as_deref() == Some("notes/facts.unknown-format")
            })
            .map(|entry| &entry.disposition)
            .expect("generic knowledge must retain a manifest disposition");
        assert!(matches!(
            disposition,
            FileDisposition::Indexed {
                targets: crate::domain::IndexTargets::Knowledge,
                parse_status: crate::domain::index::ParseStatus::Parsed
            }
        ));
    }

    #[test]
    fn sensitive_files_are_indexed_masked_with_zero_value_leakage() {
        let tmp = TempDir::new().unwrap();
        let canary = runtime_canary();
        let password_kw = ["pass", "word"].concat();
        let token_kw = ["to", "ken"].concat();
        let env_text = format!("{password_kw}={canary}\n");
        write_file(tmp.path(), ".env", &env_text);
        write_file(
            tmp.path(),
            "notes/guide.txt",
            &format!("{token_kw}={canary}\n"),
        );

        let shared = LiveIndex::load(tmp.path()).expect("sensitive fixture must load safely");
        let index = shared.read();
        for path in [".env", "notes/guide.txt"] {
            let file = index
                .get_file(path)
                .unwrap_or_else(|| panic!("{path} must be indexed"));
            assert!(!file.masks().is_empty(), "{path} must carry its masks");
            assert!(
                !file
                    .content
                    .windows(canary.len())
                    .any(|window| window == canary.as_bytes()),
                "{path} must be served masked"
            );
        }
        assert_eq!(
            index.get_file(".env").unwrap().real_bytes(),
            env_text.as_bytes()
        );

        let serialized = serde_json::to_vec(&index.manifest_entries).unwrap();
        assert!(
            !serialized
                .windows(canary.len())
                .any(|window| window == canary.as_bytes())
        );
    }

    fn shared_value(seed: &str) -> String {
        ["Qz7Xk", "R2vTm", "9WbN4", seed, "pLs8H", "dJ3cY"].concat()
    }

    fn holds_value(bytes: &[u8], value: &str) -> bool {
        bytes
            .windows(value.len())
            .any(|window| window == value.as_bytes())
    }

    fn admitted(root: &Path, path: &str, text: &str) -> IndexedFile {
        IndexedFile::from_admitted_bytes(Some(root), path, text.as_bytes().to_vec(), |bytes| {
            crate::parsing::process_file(path, bytes, LanguageId::Python)
        })
    }

    #[test]
    fn a_masked_value_is_masked_in_every_file_that_repeats_it() {
        let tmp = TempDir::new().unwrap();
        let value = shared_value("load");
        let key = ["API", "_KEY"].concat();
        write_file(tmp.path(), "src/app.py", &format!("{key} = \"{value}\"\n"));
        write_file(
            tmp.path(),
            "src/other.py",
            &format!("EXPECTED = \"{value}\"\n"),
        );

        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        let other = index.get_file("src/other.py").unwrap();
        assert!(!holds_value(&other.content, &value));
        assert_eq!(other.content.len(), other.real_bytes().len());
        let masks = other.masks();
        assert_eq!(masks.len(), 1, "{masks:?}");
        assert_eq!(masks[0].line, 1);
        assert!(
            masks[0].shape.starts_with("same value as src/app.py:1, "),
            "{masks:?}"
        );
    }

    #[test]
    fn a_masked_json_value_is_masked_in_raw_and_decoded_repeats() {
        use crate::live_index::search::{
            SearchScope, TextDisplayLine, TextSearchOptions, search_text_with_options,
        };

        let tmp = TempDir::new().unwrap();
        let value = format!("{}\"\\{}\"", shared_value("origin"), shared_value("copy"));
        let encoded = serde_json::to_string(&value).unwrap();
        let encoded_body = &encoded[1..encoded.len() - 1];
        let key = ["API", "_KEY"].concat();
        let origin = format!("{{\"{key}\": {encoded}}}\n");
        let target = format!("ALIAS_MARKER {encoded_body}\r\nALIAS_MARKER {value}\r\n");
        write_file(tmp.path(), "config/app.json", &origin);
        write_file(tmp.path(), "notes/copy.txt", &target);

        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        let source = index.get_file("config/app.json").unwrap();
        let copy = index.get_file("notes/copy.txt").unwrap();
        assert!(
            source
                .masks()
                .iter()
                .any(|mask| mask.key_name.as_deref() == Some(key.as_str()))
        );
        assert!(!holds_value(&source.content, encoded_body));
        assert_eq!(copy.content.len(), target.len());
        assert!(!holds_value(&copy.content, encoded_body));
        assert!(!holds_value(&copy.content, &value));

        let options = TextSearchOptions {
            search_scope: SearchScope::All,
            context: Some(1),
            ..TextSearchOptions::default()
        };
        let result =
            search_text_with_options(&index, Some("ALIAS_MARKER"), None, false, &options).unwrap();
        assert_eq!(result.total_matches, 2);
        let found = &result.files[0];
        for line in &found.matches {
            assert!(line.line.starts_with("ALIAS_MARKER "));
            assert!(!line.line.contains(&value));
            assert!(!line.line.contains(encoded_body));
        }
        let context = found.rendered_lines.as_ref().unwrap();
        assert_eq!(context.len(), 2);
        for line in context {
            let TextDisplayLine::Line(line) = line else {
                panic!("expected a numbered search line");
            };
            assert!(line.line.starts_with("ALIAS_MARKER "));
            assert!(!line.line.contains(&value));
            assert!(!line.line.contains(encoded_body));
        }
    }

    #[test]
    fn alternate_json_escapes_share_masks_on_cold_load() {
        let tmp = TempDir::new().unwrap();
        let value = format!("{}/{}", shared_value("a"), shared_value("b"));
        let origin = value.replace('/', r"\/");
        let alias = value.replace('/', r"\u002F");
        let key = ["API", "_KEY"].concat();
        write_file(
            tmp.path(),
            "config/source.json",
            &format!("{{\"{key}\":\"{origin}\"}}\n"),
        );
        let copy = format!("{{\"display\":\"{alias}\"}}\n");
        write_file(tmp.path(), "config/copy.json", &copy);

        let shared = LiveIndex::load(tmp.path()).unwrap();
        let live = shared.read();
        let source = live.get_file("config/source.json").unwrap();
        assert!(
            source
                .masks()
                .iter()
                .any(|mask| mask.key_name.as_deref() == Some(&key))
        );
        let target = live.get_file("config/copy.json").unwrap();
        assert_eq!(target.content.len(), copy.len());
        assert!(holds_value(target.real_bytes(), &alias));
        assert!(
            !holds_value(&target.content, &alias),
            "alternate JSON spelling was served"
        );
        let start = copy.find(&alias).unwrap();
        assert_eq!(
            target.masks()[0].start..target.masks()[0].end,
            start..start + alias.len()
        );
    }

    #[test]
    fn alternate_json_escapes_share_masks_after_index_updates() {
        let tmp = TempDir::new().unwrap();
        let value = format!("{}/{}", shared_value("c"), shared_value("d"));
        let alias = value.replace('/', r"\u002f");
        let copy = format!("{{\"display\":\"{alias}\"}}\n");
        write_file(tmp.path(), "config/before.json", &copy);
        let shared = LiveIndex::load(tmp.path()).unwrap();
        assert!(holds_value(
            &shared
                .read()
                .get_file("config/before.json")
                .unwrap()
                .content,
            &alias
        ));

        let update = |path: &str, content: &str| {
            write_file(tmp.path(), path, content);
            let file = IndexedFile::from_admitted_bytes(
                Some(tmp.path()),
                path,
                content.as_bytes().to_vec(),
                |bytes| crate::parsing::process_file(path, bytes, LanguageId::Json),
            );
            shared.update_file(path.to_owned(), file);
        };
        let key = ["API", "_KEY"].concat();
        update(
            "config/source.json",
            &format!("{{\"{key}\":\"{value}\"}}\n"),
        );
        update("config/after.json", &copy);

        let live = shared.read();
        for path in ["config/before.json", "config/after.json"] {
            let target = live.get_file(path).unwrap();
            assert!(holds_value(target.real_bytes(), &alias));
            assert!(
                !holds_value(&target.content, &alias),
                "{path} served an alternate JSON spelling"
            );
        }
    }

    #[test]
    fn a_masked_value_reaches_files_indexed_before_and_after_it() {
        let tmp = TempDir::new().unwrap();
        let value = shared_value("late");
        let key = ["API", "_KEY"].concat();
        write_file(
            tmp.path(),
            "src/before.py",
            &format!("EXPECTED = \"{value}\"\n"),
        );
        write_file(tmp.path(), "src/plain.py", "x = 1\n");

        let shared = LiveIndex::load(tmp.path()).unwrap();
        assert!(holds_value(
            &shared.read().get_file("src/before.py").unwrap().content,
            &value
        ));
        let app = format!("{key} = \"{value}\"\n");
        write_file(tmp.path(), "src/app.py", &app);
        shared.update_file(
            "src/app.py".to_string(),
            admitted(tmp.path(), "src/app.py", &app),
        );
        let after = format!("assert token == \"{value}\"\n");
        write_file(tmp.path(), "src/after.py", &after);
        shared.update_file(
            "src/after.py".to_string(),
            admitted(tmp.path(), "src/after.py", &after),
        );

        let index = shared.read();
        for path in ["src/app.py", "src/before.py", "src/after.py"] {
            let file = index.get_file(path).unwrap();
            assert!(
                !holds_value(&file.content, &value),
                "{path} serves the value"
            );
            assert!(
                holds_value(file.real_bytes(), &value),
                "{path} lost its real bytes"
            );
        }
    }

    #[test]
    fn a_file_masked_for_a_repeated_value_is_parsed_from_its_masked_bytes() {
        let tmp = TempDir::new().unwrap();
        let value = shared_value("pars");
        let key = ["API", "_KEY"].concat();
        write_file(tmp.path(), "src/app.py", &format!("{key} = \"{value}\"\n"));
        write_file(
            tmp.path(),
            "notes/rotate.md",
            &format!("# Rotate {value}\n\nBody text.\n"),
        );
        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        let notes = index.get_file("notes/rotate.md").unwrap();
        assert!(!holds_value(&notes.content, &value));
        let names: Vec<&str> = notes.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(
            names.iter().all(|name| !name.contains(&value)),
            "a symbol name keeps the value"
        );
        assert!(
            names.iter().any(|name| name.contains("*****")),
            "the heading symbol comes from the masked bytes: {} symbols",
            names.len()
        );
    }

    #[test]
    fn a_human_chosen_password_from_a_secret_by_name_file_is_masked_where_it_repeats() {
        let tmp = TempDir::new().unwrap();
        let password = ["correct", "horse", "battery"].concat();
        let db_key = ["DB_PASS", "WORD"].concat();
        let postgres_key = ["POSTGRES_PASS", "WORD"].concat();
        write_file(tmp.path(), ".env", &format!("{db_key}={password}\n"));
        let compose = format!(
            "services:\n  db:\n    environment:\n      {postgres_key}: {password}\n      BACKUP_NAME: {password}_backup\n"
        );
        write_file(tmp.path(), "docker-compose.yml", &compose);
        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        let served = String::from_utf8(
            index
                .get_file("docker-compose.yml")
                .unwrap()
                .content
                .clone(),
        )
        .unwrap();
        assert!(
            served.contains(&format!(
                "POSTGRES_PASSWORD: {}\n",
                "*".repeat(password.len())
            )),
            "the repeated password is served"
        );
        assert!(
            served.contains(&format!("BACKUP_NAME: {password}_backup\n")),
            "a longer word that only contains the password is masked"
        );
    }

    #[test]
    fn a_plain_url_password_is_masked_where_it_repeats_as_a_whole_word_only() {
        let tmp = TempDir::new().unwrap();
        let password = ["sun", "flowers"].concat();
        write_file(
            tmp.path(),
            "tests/fixtures/conf.py",
            &format!(
                "url = \"{}admin:{password}@db.internal.corp/app\"\n",
                "postgres://"
            ),
        );
        let label = password.as_str();
        let garden = format!("{password}_planted = 3\nlabel = \"{label}\"\n");
        write_file(tmp.path(), "src/garden.py", &garden);
        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        assert!(
            !index
                .get_file("tests/fixtures/conf.py")
                .unwrap()
                .masks()
                .is_empty()
        );
        let served =
            String::from_utf8(index.get_file("src/garden.py").unwrap().content.clone()).unwrap();
        assert!(
            served.starts_with(&format!("{password}_planted = 3\n")),
            "an identifier that contains the password is masked"
        );
        assert!(
            served.ends_with(&format!("label = \"{}\"\n", "*".repeat(password.len()))),
            "the repeated password is served"
        );
    }

    #[test]
    fn short_credential_literals_are_masked_at_whole_word_repeats() {
        let tmp = TempDir::new().unwrap();
        let key = ["DB_PASS", "WORD"].concat();
        let short = ["q7", "ev"].concat();
        let short_uri = ["04", "27"].concat();
        let alias = short_uri.as_str();
        write_file(tmp.path(), ".env", &format!("{key}={short}\n"));
        write_file(
            tmp.path(),
            "connection.py",
            &format!("url = \"{}:{short_uri}@db.internal.corp/0\"\n", "redis://"),
        );
        write_file(
            tmp.path(),
            "references.py",
            &format!("{short}_name = \"{short}\"\nalias = \"{alias}\"\n"),
        );
        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        for path in [".env", "connection.py"] {
            assert!(!index.get_file(path).unwrap().masks().is_empty());
        }
        let copies = index.get_file("references.py").unwrap();
        let expected = format!("{short}_name = \"****\"\nalias = \"****\"\n");
        assert!(
            copies.content == expected.as_bytes(),
            "short repeats remain visible"
        );
    }

    #[test]
    fn a_plain_or_short_value_in_a_secret_by_name_file_is_not_hunted_elsewhere() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            ".env",
            "APP_ENV=production-eu\nDB_USER=deploy7\n",
        );
        let app = "region = \"production-eu\"\nuser = \"deploy7\"\n";
        write_file(tmp.path(), "src/app.py", app);
        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        assert!(!index.get_file(".env").unwrap().masks().is_empty());
        let file = index.get_file("src/app.py").unwrap();
        assert!(file.masks().is_empty(), "{:?}", file.masks());
        assert_eq!(file.content, app.as_bytes());
    }

    #[test]
    fn a_masked_value_moved_out_of_its_credential_line_stays_masked() {
        let tmp = TempDir::new().unwrap();
        let value = shared_value("move");
        let key = ["API", "_KEY"].concat();
        write_file(
            tmp.path(),
            "src/app.py",
            &format!("{key} = \"{value}\"\nx = 1\n"),
        );
        let shared = LiveIndex::load(tmp.path()).unwrap();
        assert!(
            !shared
                .read()
                .get_file("src/app.py")
                .unwrap()
                .masks()
                .is_empty()
        );

        let moved = format!("client = Client(\"{value}\")\nx = 1\n");
        write_file(tmp.path(), "src/app.py", &moved);
        shared.update_file(
            "src/app.py".to_string(),
            admitted(tmp.path(), "src/app.py", &moved),
        );

        let index = shared.read();
        let file = index.get_file("src/app.py").unwrap();
        assert!(!holds_value(&file.content, &value));
        assert_eq!(file.real_bytes(), moved.as_bytes());
        assert_eq!(file.masks()[0].key_name.as_deref(), Some(key.as_str()));
    }

    #[test]
    fn an_edit_keeping_a_masked_twin_run_writes_the_real_value_back() {
        let tmp = TempDir::new().unwrap();
        let value = shared_value("edit");
        let key = ["API", "_KEY"].concat();
        write_file(tmp.path(), "src/app.py", &format!("{key} = \"{value}\"\n"));
        write_file(
            tmp.path(),
            "src/other.py",
            &format!("EXPECTED = \"{value}\"\nx = 1\n"),
        );
        let shared = LiveIndex::load(tmp.path()).unwrap();
        let served = String::from_utf8(
            shared
                .read()
                .get_file("src/other.py")
                .unwrap()
                .content
                .clone(),
        )
        .unwrap();
        assert!(!served.contains(&value));

        let edited = served.replace("x = 1", "x = 2");
        let path = tmp.path().join("src/other.py");
        crate::edit_safety::atomic_write::atomic_write_file(
            tmp.path(),
            None,
            &path,
            edited.as_bytes(),
        )
        .expect("a kept masked run is written back");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("EXPECTED = \"{value}\"\nx = 2\n")
        );
    }

    #[test]
    fn safe_template_path_still_runs_content_detector() {
        let tmp = TempDir::new().unwrap();
        let kind = "PRIVATE";
        let canary = "synthetic-key-block-body";
        let password_kw = ["pass", "word"].concat();
        let credential = runtime_canary();
        let placeholder = format!("{password_kw}=example\n");
        let assignments = format!("{placeholder}{password_kw}={credential}\n");
        write_file(
            tmp.path(),
            ".env.example",
            &format!(
                "{assignments}-----BEGIN {kind} KEY-----\n{canary}\n-----END {kind} KEY-----\n"
            ),
        );

        let shared = LiveIndex::load(tmp.path()).expect("safe template fixture must load");
        let index = shared.read();
        let file = index
            .get_file(".env.example")
            .expect("a template is indexed like any text file");
        assert_eq!(file.masks().len(), 2);
        assert_eq!(file.masks()[0].rule_id, "secret.context-assignment");
        assert_eq!(file.masks()[1].rule_id, "secret.private-key-envelope");
        let expected = format!(
            "{placeholder}{password_kw}={}\n-----BEGIN {kind} KEY-----\n{}\n-----END {kind} KEY-----\n",
            "*".repeat(credential.len()),
            "*".repeat(canary.len())
        );
        assert!(
            file.content == expected.as_bytes(),
            "the placeholder must remain visible and both credential shapes must be masked"
        );
    }

    #[test]
    fn lfs_pointer_is_catalog_only_and_never_knowledge_searchable() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "docs/asset.txt",
            "version https://git-lfs.github.com/spec/v1\noid sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\nsize 42\n",
        );

        let shared = LiveIndex::load(tmp.path()).expect("LFS pointer fixture must load");
        let index = shared.read();
        let entry = index
            .manifest_entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some("docs/asset.txt"))
            .expect("pointer must remain cataloged");
        assert!(matches!(
            entry.disposition,
            FileDisposition::MetadataOnly {
                reason: MetadataOnlyReason::LfsPointer { .. }
            }
        ));
        assert!(entry.content_hash.is_none());
        assert!(index.get_file("docs/asset.txt").is_none());
    }

    #[test]
    fn non_utf8_text_is_catalog_only_without_lossy_evidence() {
        let tmp = TempDir::new().unwrap();
        let mut bytes = vec![b'a'; crate::domain::index::BINARY_SNIFF_BYTES];
        bytes.extend_from_slice(&[0xff, 0xfe, b'!']);
        let path = tmp.path().join("notes.txt");
        std::fs::write(&path, &bytes).unwrap();

        let shared = LiveIndex::load(tmp.path()).expect("invalid text must fail closed");
        let index = shared.read();
        let entry = index
            .manifest_entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some("notes.txt"))
            .expect("invalid text must remain cataloged");
        assert!(matches!(
            entry.disposition,
            FileDisposition::MetadataOnly {
                reason: MetadataOnlyReason::UnsupportedTextEncoding
            }
        ));
        assert!(entry.content_hash.is_none());
        assert!(index.get_file("notes.txt").is_none());
    }

    #[cfg(feature = "server")]
    #[test]
    fn restored_catalog_only_file_does_not_republish_unchanged_content() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("notes.txt");
        let mut bytes = vec![b'a'; crate::domain::index::BINARY_SNIFF_BYTES];
        bytes.push(0xff);
        std::fs::write(&path, &bytes).unwrap();
        let seed = LiveIndex::load(tmp.path()).unwrap();
        let restored = SharedIndexHandle::shared((*seed.read()).clone());
        assert!(restored.scout_plan().is_none());
        let before = restored.published_generation();
        assert!(before.live.get_file("notes.txt").is_none());

        crate::watcher::reconcile_stale_files(tmp.path(), &restored);

        let after = restored.published_generation();
        assert!(after.scout_plan.is_some());
        assert_eq!(before.content_generation, after.content_generation);
        assert!(Arc::ptr_eq(&before.bridge, &after.bridge));
        assert!(after.live.get_file("notes.txt").is_none());

        std::fs::write(&path, "valid text").unwrap();
        crate::watcher::reconcile_stale_files(tmp.path(), &restored);
        assert!(restored.read().get_file("notes.txt").is_some());
    }

    #[test]
    fn load_and_reload_publish_authoritative_scout_plan() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "src/main.rs", "fn main() {}\n");
        write_file(tmp.path(), "notes.txt", "repository knowledge\n");

        let shared = LiveIndex::load(tmp.path()).unwrap();
        let initial = shared
            .scout_plan()
            .expect("fresh load must retain its authoritative scout plan");
        assert_eq!(initial.entries.len(), 2);
        assert_eq!(
            shared
                .terminal_dispositions()
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            vec!["notes.txt", "src/main.rs"]
        );
        assert!(initial.entries.iter().any(|entry| {
            entry.path.normalized_utf8.as_deref() == Some("src/main.rs")
                && matches!(
                    entry.decision,
                    crate::domain::ScoutDecision::Ingest {
                        targets: crate::domain::IndexTargets::Code
                    }
                )
        }));
        assert!(initial.entries.iter().any(|entry| {
            entry.path.normalized_utf8.as_deref() == Some("notes.txt")
                && matches!(
                    entry.decision,
                    crate::domain::ScoutDecision::Ingest {
                        targets: crate::domain::IndexTargets::Knowledge
                    }
                )
        }));

        write_file(tmp.path(), "README.md", "# Added later\n");
        shared.reload(tmp.path()).unwrap();
        let reloaded = shared
            .scout_plan()
            .expect("reload must atomically replace the authoritative scout plan");
        assert_eq!(reloaded.entries.len(), 3);
        assert_eq!(
            shared
                .terminal_dispositions()
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            vec!["notes.txt", "README.md", "src/main.rs"]
        );
        assert!(
            reloaded
                .entries
                .iter()
                .any(|entry| entry.path.normalized_utf8.as_deref() == Some("README.md"))
        );
    }

    #[test]
    fn legacy_execution_projection_retains_one_outcome_per_scout_entry() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "src/main.rs", "fn main() {}\n");
        write_file(tmp.path(), "notes.txt", "repository knowledge\n");
        write_file(tmp.path(), "Cargo.lock", "version = 4\n");

        let scout = discovery::scout_repository(tmp.path()).unwrap();
        let projection = project_scout_for_legacy_execution(&scout);
        let accounted = projection.entries.len() + projection.terminal_dispositions.len();
        let mut paths: Vec<_> = projection
            .entries
            .iter()
            .map(|entry| entry.relative_path.as_str())
            .chain(
                projection
                    .terminal_dispositions
                    .iter()
                    .map(|(path, _)| path.as_str()),
            )
            .collect();
        paths.sort_unstable();
        paths.dedup();

        assert_eq!(accounted, scout.entries.len());
        assert_eq!(paths.len(), scout.entries.len());
    }

    #[test]
    fn compatibility_skips_are_projected_from_manifest_entries() {
        let mut index = make_empty_live_index();
        index.manifest_entries = vec![crate::domain::CatalogEntry {
            path: crate::domain::CatalogPath {
                public_id: "Cargo.lock".to_string(),
                normalized_utf8: Some("Cargo.lock".to_string()),
            },
            size: 128,
            language: Some(crate::domain::LanguageId::Toml),
            classification: crate::domain::FileClassification {
                class: crate::domain::FileClass::Text,
                is_generated: false,
                is_test: false,
                is_vendor: false,
                is_config: true,
            },
            disposition: crate::domain::FileDisposition::MetadataOnly {
                reason: crate::domain::MetadataOnlyReason::Lockfile,
            },
            content_hash: None,
        }];

        let projected = index.compatibility_skipped_files();
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].path, "Cargo.lock");
        assert_eq!(projected[0].size, 128);
        assert_eq!(
            projected[0].decision.reason,
            Some(SkipReason::DependencyLockfile)
        );
        assert_eq!(index.tier_counts(), (0, 1, 0));
    }

    /// SF-025 / SF-012: the health/admission counters must RECONCILE on any
    /// index instant. Two invariants, asserted on a synthetic index built from
    /// the public accessors:
    ///   1. tier1 + tier2 + tier3 == manifest entries
    ///      (every record lands in exactly one tier — no silent drops).
    ///   2. parsed + partial + failed == file_count
    ///      (every indexed file is in exactly one parse state).
    #[test]
    fn tier_and_parse_counters_reconcile_on_synthetic_index() {
        let mut index = make_empty_live_index();

        // Three Tier-1 files in distinct parse states.
        let mut parsed = make_indexed_file_for_mutation("src/parsed.rs");
        parsed.parse_status = ParseStatus::Parsed;
        index.update_file("src/parsed.rs".into(), parsed);

        let mut partial = make_indexed_file_for_mutation("src/partial.rs");
        partial.parse_status = ParseStatus::PartialParse {
            warning: "partial".into(),
        };
        index.update_file("src/partial.rs".into(), partial);

        let mut failed = make_indexed_file_for_mutation("src/failed.rs");
        failed.parse_status = ParseStatus::Failed {
            error: "boom".into(),
        };
        index.update_file("src/failed.rs".into(), failed);

        let manifest_entry = |path: &str, size: u64, disposition: FileDisposition| CatalogEntry {
            path: crate::domain::CatalogPath {
                public_id: path.to_string(),
                normalized_utf8: Some(path.to_string()),
            },
            size,
            language: None,
            classification: FileClassification {
                class: crate::domain::FileClass::Text,
                is_generated: false,
                is_test: false,
                is_vendor: false,
                is_config: false,
            },
            disposition,
            content_hash: None,
        };
        index.manifest_entries.extend([
            manifest_entry(
                "vendor.lock",
                100,
                FileDisposition::MetadataOnly {
                    reason: MetadataOnlyReason::Lockfile,
                },
            ),
            manifest_entry(
                "tests/foo.tcl",
                50,
                FileDisposition::MetadataOnly {
                    reason: MetadataOnlyReason::UnsupportedTextEncoding,
                },
            ),
            manifest_entry(
                "huge.bin",
                200_000_000,
                FileDisposition::HardSkip {
                    reason: HardSkipReason::PerFileCeiling,
                },
            ),
        ]);

        // Invariant 1: tier sum == total records (indexed + skipped).
        let (tier1, tier2, tier3) = index.tier_counts();
        let discovered = index.file_count() + index.compatibility_skipped_files().len();
        assert_eq!(
            tier1 + tier2 + tier3,
            discovered,
            "tier sum ({}+{}+{}) must equal discovered records ({})",
            tier1,
            tier2,
            tier3,
            discovered
        );
        assert_eq!(tier1, index.file_count(), "Tier-1 must equal indexed files");
        assert_eq!((tier1, tier2, tier3), (3, 2, 1));

        // Invariant 2: parse states partition the indexed files exactly.
        let stats = index.health_stats();
        assert_eq!(
            stats.parsed_count + stats.partial_parse_count + stats.failed_count,
            stats.file_count,
            "parsed+partial+failed must equal indexed file count"
        );
        assert_eq!(stats.file_count, 3);
        assert_eq!(stats.parsed_count, 1);
        assert_eq!(stats.partial_parse_count, 1);
        assert_eq!(stats.failed_count, 1);
    }

    #[test]
    fn deferred_knowledge_bridge_matches_the_synchronous_bridge() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("docs")).unwrap();
        fs::create_dir_all(root.path().join("src")).unwrap();
        fs::write(
            root.path().join("docs").join("guide.md"),
            "# Guide\n\n[library](../src/lib.rs)\n\n`launch` is exact.\n",
        )
        .unwrap();
        fs::write(
            root.path().join("src").join("lib.rs"),
            "pub fn launch() {}\n",
        )
        .unwrap();

        let sync = LiveIndex::load(root.path()).unwrap();
        let live = (*sync.read()).clone();
        let deferred = SharedIndexHandle::shared_deferring_knowledge_bridge(live);
        deferred.wait_until_knowledge_bridge_published();

        let sync_bridge = Arc::clone(&sync.published_generation().bridge);
        let deferred_published = deferred.published_generation();
        let deferred_bridge = &deferred_published.bridge;
        assert!(
            !matches!(deferred_bridge.coverage, DerivedCoverage::Loading),
            "deferred publication must leave the loading placeholder"
        );
        assert_eq!(sync_bridge.cards, deferred_bridge.cards);
        assert_eq!(sync_bridge.forward, deferred_bridge.forward);
        assert_eq!(sync_bridge.coverage, deferred_bridge.coverage);
        assert!(matches!(
            deferred.published_generation().authority.coverage,
            DerivedCoverage::Complete | DerivedCoverage::Truncated { .. }
        ));
    }

    struct ColdFillGateGuard;

    impl Drop for ColdFillGateGuard {
        fn drop(&mut self) {
            super::release_cold_knowledge_fill_gate();
        }
    }

    fn knowledge_fixture(root: &Path) {
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("docs").join("guide.md"),
            "# Guide\n\n[library](../src/lib.rs)\n\n`launch` is exact.\n",
        )
        .unwrap();
        fs::write(root.join("src").join("lib.rs"), "pub fn launch() {}\n").unwrap();
    }

    #[test]
    fn cold_publish_from_empty_bootstrap_is_ready_before_the_knowledge_bridge() {
        let _release = ColdFillGateGuard;
        super::hold_cold_knowledge_fill_gate();

        let root = TempDir::new().unwrap();
        knowledge_fixture(root.path());

        let index = LiveIndex::empty();
        index.arm_deferred_cold_knowledge();
        index.reload(root.path()).unwrap();

        let published = index.published_generation();
        assert_eq!(
            published.live.index_state(),
            IndexState::Ready,
            "code tools become Ready while the cold bridge is still loading"
        );
        assert!(
            matches!(published.bridge.coverage, DerivedCoverage::Loading),
            "the cold bridge must be the loading placeholder, not an empty complete bridge"
        );
        assert!(matches!(
            published.authority.coverage,
            DerivedCoverage::Loading
        ));
        assert!(published.live.file_count() > 0);

        super::release_cold_knowledge_fill_gate();
        index.wait_until_knowledge_bridge_published();

        let published = index.published_generation();
        let source = published
            .source
            .as_deref()
            .expect("cold publish captured a source");
        let expected = super::build_knowledge_bridge(
            &published.live,
            source,
            published.content_generation,
            &super::BridgeLimits::default(),
        );
        assert_eq!(published.bridge.cards, expected.cards);
        assert_eq!(published.bridge.forward, expected.forward);
        assert_eq!(published.bridge.coverage, expected.coverage);
        assert!(!matches!(
            published.authority.coverage,
            DerivedCoverage::Loading
        ));

        // The flag is one-shot. A second reload is an already-loaded project
        // and must not go back through the loading placeholder.
        super::hold_cold_knowledge_fill_gate();
        index.reload(root.path()).unwrap();
        let again = index.published_generation();
        assert_eq!(again.live.index_state(), IndexState::Ready);
        assert!(
            !matches!(again.bridge.coverage, DerivedCoverage::Loading),
            "a reload of an already-loaded project keeps the synchronous bridge"
        );
    }

    #[test]
    fn unarmed_empty_reload_publishes_the_knowledge_bridge_inline() {
        let _release = ColdFillGateGuard;
        super::hold_cold_knowledge_fill_gate();

        let root = TempDir::new().unwrap();
        knowledge_fixture(root.path());
        let index = LiveIndex::empty();
        index.reload(root.path()).unwrap();

        let published = index.published_generation();
        assert_eq!(published.live.index_state(), IndexState::Ready);
        assert!(
            !matches!(published.bridge.coverage, DerivedCoverage::Loading),
            "only the armed cold start defers the bridge"
        );
        assert!(!published.bridge.cards.is_empty());
    }

    #[cfg(all(feature = "embed", feature = "server"))]
    #[test]
    fn identical_bridge_republish_during_checkpoint_is_not_source_moved() {
        use crate::embed::ProcessIndexRuntime;
        use crate::embed::parity::host::{
            HostCheckpointOutcome, HostLimits, HostPhase, HostRequest, HostResponse, HostRights,
            HostRoom, HostRoomConfig, HostRoomGrant,
        };

        fn open_room(root: &std::path::Path, room_id: &str) -> HostRoom {
            let grant = HostRoomGrant::new(
                room_id.to_owned(),
                root.to_path_buf(),
                format!("{room_id}-guest-source"),
                HostRights {
                    checkpoint: true,
                    ..HostRights::read_only()
                },
            )
            .unwrap();
            let room = HostRoom::open(
                ProcessIndexRuntime::acquire().unwrap(),
                grant,
                HostRoomConfig {
                    room_id: room_id.to_owned(),
                    limits: HostLimits::default(),
                },
            )
            .unwrap();
            let control = room.control().unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let HostResponse::Status(status) =
                    room.dispatch(&HostRequest::Status, &control).unwrap()
                else {
                    unreachable!()
                };
                if status.phase == HostPhase::Current {
                    return room;
                }
                assert!(Instant::now() < deadline, "source failed to publish");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn publication_generation(room: &HostRoom) -> u64 {
            let control = room.control().unwrap();
            let HostResponse::Health(health) =
                room.dispatch(&HostRequest::Health, &control).unwrap()
            else {
                unreachable!()
            };
            health
                .current
                .expect("reopened source must expose a current publication")
                .proof
                .publication_generation
        }

        let _release = ColdFillGateGuard;
        let root = TempDir::new().unwrap();
        knowledge_fixture(root.path());

        let warm = open_room(root.path(), "warm-first");
        let control = warm.control().unwrap();
        let HostResponse::Checkpoint(warm_receipt) = warm
            .dispatch(
                &HostRequest::Checkpoint {
                    verify_after_write: true,
                    export_artifact: false,
                },
                &control,
            )
            .unwrap()
        else {
            panic!("checkpoint response");
        };
        assert_eq!(warm_receipt.outcome, HostCheckpointOutcome::WrittenCurrent);
        warm.close(&control).unwrap();
        warm.shutdown(&control).unwrap();
        drop(warm);

        let binding = match crate::discovery::resolve_root_candidate(
            root.path(),
            crate::domain::RootCandidateSource::LaunchCwd,
            crate::domain::RootRequestMode::Automatic,
        ) {
            crate::domain::RootResolution::Bound(binding) => binding,
            other => panic!("fixture root should bind: {other:?}"),
        };
        let placement = crate::discovery::resolve_state_placement(&binding);
        let inactive = placement
            .directory()
            .expect("fixture must have project state")
            .as_path()
            .to_path_buf();
        let active = std::fs::canonicalize(&inactive).unwrap().join("index.bin");
        assert!(
            active.is_file(),
            "warm checkpoint must write the active snapshot at {}",
            active.display()
        );

        // Restart-restore installs the code index with the knowledge bridge
        // Loading, and the deferred bridge thread parks on the cold gate.
        super::hold_cold_knowledge_fill_gate();
        let reopened = Arc::new(open_room(root.path(), "warm-second"));
        let before = publication_generation(&reopened);

        let (hook_reached_tx, hook_reached_rx) = std::sync::mpsc::channel();
        let (release_hook_tx, release_hook_rx) = std::sync::mpsc::channel::<()>();
        crate::live_index::persist::before_snapshot_write_for_test(active.clone(), move || {
            hook_reached_tx.send(()).unwrap();
            release_hook_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("test must release snapshot write hook");
        });
        let checkpoint_room = Arc::clone(&reopened);
        let checkpoint = std::thread::spawn(move || {
            let control = checkpoint_room.control().unwrap();
            checkpoint_room.dispatch(
                &HostRequest::Checkpoint {
                    verify_after_write: true,
                    export_artifact: false,
                },
                &control,
            )
        });

        hook_reached_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("checkpoint must reach the snapshot write hook");
        // Release the bridge while the checkpoint holds its captured snapshot:
        // the bridge publishes identical content with a new publication Arc.
        super::release_cold_knowledge_fill_gate();
        let started = Instant::now();
        loop {
            if publication_generation(&reopened) > before {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "deferred knowledge bridge did not publish after gate release"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        release_hook_tx.send(()).unwrap();

        let response = checkpoint.join().unwrap().expect("checkpoint dispatch");
        let HostResponse::Checkpoint(receipt) = response else {
            panic!("checkpoint response");
        };
        assert_ne!(
            receipt.outcome,
            HostCheckpointOutcome::WrittenButSourceMoved,
            "an identical bridge republish during checkpoint must not count as source moved: {receipt:?}"
        );

        let control = reopened.control().unwrap();
        let _ = reopened.close(&control);
        let _ = reopened.shutdown(&control);
    }

    #[cfg(all(feature = "embed", feature = "server"))]
    #[test]
    fn real_edit_during_checkpoint_still_reports_source_moved() {
        let (outcome, replaced) = outcome_of_checkpoint_with_a_real_edit(None);
        assert_eq!(
            outcome,
            crate::embed::parity::host::HostCheckpointOutcome::WrittenButSourceMoved
        );
        assert!(replaced, "the new snapshot must be the active one");
    }

    #[cfg(all(feature = "embed", feature = "server"))]
    #[test]
    fn failed_verification_is_not_reported_as_written_when_the_source_moved() {
        let (outcome, replaced) =
            outcome_of_checkpoint_with_a_real_edit(Some(|path: &std::path::Path| {
                std::fs::write(path, b"damaged").unwrap();
            }));
        assert!(!replaced, "the earlier snapshot must stay active");
        assert_eq!(
            outcome,
            crate::embed::parity::host::HostCheckpointOutcome::VerificationFailed
        );
    }

    /// The reported outcome, and whether the active snapshot file changed.
    #[cfg(all(feature = "embed", feature = "server"))]
    fn outcome_of_checkpoint_with_a_real_edit(
        mutate: Option<fn(&std::path::Path)>,
    ) -> (crate::embed::parity::host::HostCheckpointOutcome, bool) {
        use crate::embed::ProcessIndexRuntime;
        use crate::embed::parity::host::{
            HostCheckpointOutcome, HostLimits, HostPhase, HostRequest, HostResponse, HostRights,
            HostRoom, HostRoomConfig, HostRoomGrant,
        };

        fn open_room(root: &std::path::Path, room_id: &str) -> HostRoom {
            let grant = HostRoomGrant::new(
                room_id.to_owned(),
                root.to_path_buf(),
                format!("{room_id}-guest-source"),
                HostRights {
                    checkpoint: true,
                    refresh: true,
                    ..HostRights::read_only()
                },
            )
            .unwrap();
            let room = HostRoom::open(
                ProcessIndexRuntime::acquire().unwrap(),
                grant,
                HostRoomConfig {
                    room_id: room_id.to_owned(),
                    limits: HostLimits::default(),
                },
            )
            .unwrap();
            let control = room.control().unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let HostResponse::Status(status) =
                    room.dispatch(&HostRequest::Status, &control).unwrap()
                else {
                    unreachable!()
                };
                if status.phase == HostPhase::Current {
                    return room;
                }
                assert!(Instant::now() < deadline, "source failed to publish");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn health_generations(room: &HostRoom) -> Option<(u64, u64)> {
            let control = room.control().unwrap();
            let HostResponse::Health(health) =
                room.dispatch(&HostRequest::Health, &control).unwrap()
            else {
                unreachable!()
            };
            health.current.map(|current| {
                (
                    current.proof.publication_generation,
                    current.proof.content_generation,
                )
            })
        }

        let root = TempDir::new().unwrap();
        knowledge_fixture(root.path());
        let warm = open_room(root.path(), "edited-first");
        let control = warm.control().unwrap();
        let HostResponse::Checkpoint(warm_receipt) = warm
            .dispatch(
                &HostRequest::Checkpoint {
                    verify_after_write: true,
                    export_artifact: false,
                },
                &control,
            )
            .unwrap()
        else {
            panic!("checkpoint response");
        };
        assert_eq!(warm_receipt.outcome, HostCheckpointOutcome::WrittenCurrent);
        warm.close(&control).unwrap();
        warm.shutdown(&control).unwrap();
        drop(warm);

        let binding = match crate::discovery::resolve_root_candidate(
            root.path(),
            crate::domain::RootCandidateSource::LaunchCwd,
            crate::domain::RootRequestMode::Automatic,
        ) {
            crate::domain::RootResolution::Bound(binding) => binding,
            other => panic!("fixture root should bind: {other:?}"),
        };
        let placement = crate::discovery::resolve_state_placement(&binding);
        let inactive = placement
            .directory()
            .expect("fixture must have project state")
            .as_path()
            .to_path_buf();
        let active = std::fs::canonicalize(&inactive).unwrap().join("index.bin");
        let reopened = Arc::new(open_room(root.path(), "edited-second"));
        let (before_publication, before_content) =
            health_generations(&reopened).expect("source must expose a current publication");

        let (hook_reached_tx, hook_reached_rx) = std::sync::mpsc::channel();
        let (release_hook_tx, release_hook_rx) = std::sync::mpsc::channel::<()>();
        let earlier = std::fs::read(&active).unwrap();
        if let Some(mutate) = mutate {
            crate::live_index::persist::mutate_written_snapshot_for_test(active.clone(), mutate);
        }
        crate::live_index::persist::before_snapshot_write_for_test(active.clone(), move || {
            hook_reached_tx.send(()).unwrap();
            release_hook_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("test must release snapshot write hook");
        });
        let checkpoint_room = Arc::clone(&reopened);
        let checkpoint = std::thread::spawn(move || {
            let control = checkpoint_room.control().unwrap();
            checkpoint_room.dispatch(
                &HostRequest::Checkpoint {
                    verify_after_write: true,
                    export_artifact: false,
                },
                &control,
            )
        });

        hook_reached_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("checkpoint must reach the snapshot write hook");
        std::fs::write(
            root.path().join("src/lib.rs"),
            "pub fn edited_during_checkpoint() -> u32 { 1064 }\n",
        )
        .unwrap();
        let control = reopened.control().unwrap();
        let HostResponse::Refresh(_) = reopened.dispatch(&HostRequest::Refresh, &control).unwrap()
        else {
            panic!("refresh response");
        };
        let started = Instant::now();
        loop {
            if let Some((publication, content)) = health_generations(&reopened)
                && publication > before_publication
                && content > before_content
            {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "real edit refresh did not publish new content generation"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        release_hook_tx.send(()).unwrap();

        let response = checkpoint.join().unwrap().expect("checkpoint dispatch");
        let HostResponse::Checkpoint(receipt) = response else {
            panic!("checkpoint response");
        };
        let replaced = std::fs::read(&active).unwrap() != earlier;
        let _ = reopened.close(&control);
        let _ = reopened.shutdown(&control);
        (receipt.outcome, replaced)
    }

    #[cfg(all(feature = "embed", feature = "server"))]
    #[test]
    fn real_edit_with_current_phase_during_checkpoint_still_reports_source_moved() {
        use crate::embed::ProcessIndexRuntime;
        use crate::embed::parity::host::{
            HostCheckpointOutcome, HostLimits, HostPhase, HostRequest, HostResponse, HostRights,
            HostRoom, HostRoomConfig, HostRoomGrant,
        };

        fn open_room(root: &std::path::Path, room_id: &str) -> HostRoom {
            let grant = HostRoomGrant::new(
                room_id.to_owned(),
                root.to_path_buf(),
                format!("{room_id}-guest-source"),
                HostRights {
                    checkpoint: true,
                    refresh: true,
                    ..HostRights::read_only()
                },
            )
            .unwrap();
            let room = HostRoom::open(
                ProcessIndexRuntime::acquire().unwrap(),
                grant,
                HostRoomConfig {
                    room_id: room_id.to_owned(),
                    limits: HostLimits::default(),
                },
            )
            .unwrap();
            let control = room.control().unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let HostResponse::Status(status) =
                    room.dispatch(&HostRequest::Status, &control).unwrap()
                else {
                    unreachable!()
                };
                if status.phase == HostPhase::Current {
                    return room;
                }
                assert!(Instant::now() < deadline, "source failed to publish");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn current_generations(room: &HostRoom) -> Option<(u64, u64)> {
            let control = room.control().unwrap();
            let HostResponse::Health(health) =
                room.dispatch(&HostRequest::Health, &control).unwrap()
            else {
                unreachable!()
            };
            if health.status.phase != HostPhase::Current {
                return None;
            }
            health.current.map(|current| {
                (
                    current.proof.publication_generation,
                    current.proof.content_generation,
                )
            })
        }

        let root = TempDir::new().unwrap();
        knowledge_fixture(root.path());
        let warm = open_room(root.path(), "edited-current-first");
        let control = warm.control().unwrap();
        let HostResponse::Checkpoint(warm_receipt) = warm
            .dispatch(
                &HostRequest::Checkpoint {
                    verify_after_write: true,
                    export_artifact: false,
                },
                &control,
            )
            .unwrap()
        else {
            panic!("checkpoint response");
        };
        assert_eq!(warm_receipt.outcome, HostCheckpointOutcome::WrittenCurrent);
        warm.close(&control).unwrap();
        warm.shutdown(&control).unwrap();
        drop(warm);

        let binding = match crate::discovery::resolve_root_candidate(
            root.path(),
            crate::domain::RootCandidateSource::LaunchCwd,
            crate::domain::RootRequestMode::Automatic,
        ) {
            crate::domain::RootResolution::Bound(binding) => binding,
            other => panic!("fixture root should bind: {other:?}"),
        };
        let placement = crate::discovery::resolve_state_placement(&binding);
        let inactive = placement
            .directory()
            .expect("fixture must have project state")
            .as_path()
            .to_path_buf();
        let active = std::fs::canonicalize(&inactive).unwrap().join("index.bin");
        let reopened = Arc::new(open_room(root.path(), "edited-current-second"));
        let (before_publication, before_content) =
            current_generations(&reopened).expect("source must expose a current publication");

        let (hook_reached_tx, hook_reached_rx) = std::sync::mpsc::channel();
        let (release_hook_tx, release_hook_rx) = std::sync::mpsc::channel::<()>();
        crate::live_index::persist::before_snapshot_write_for_test(active, move || {
            hook_reached_tx.send(()).unwrap();
            release_hook_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("test must release snapshot write hook");
        });
        let checkpoint_room = Arc::clone(&reopened);
        let checkpoint = std::thread::spawn(move || {
            let control = checkpoint_room.control().unwrap();
            checkpoint_room.dispatch(
                &HostRequest::Checkpoint {
                    verify_after_write: false,
                    export_artifact: false,
                },
                &control,
            )
        });

        hook_reached_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("checkpoint must reach the snapshot write hook");
        std::fs::write(
            root.path().join("src/lib.rs"),
            "pub fn edited_with_current_phase() -> u32 { 1082 }\n",
        )
        .unwrap();
        let control = reopened.control().unwrap();
        let HostResponse::Refresh(_) = reopened.dispatch(&HostRequest::Refresh, &control).unwrap()
        else {
            panic!("refresh response");
        };
        // Release only once the source reports Current at the new content
        // generation; the old phase-only comparison cannot catch this edit.
        let started = Instant::now();
        loop {
            if let Some((publication, content)) = current_generations(&reopened)
                && publication > before_publication
                && content > before_content
            {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "real edit refresh did not publish Current at new content generation"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        release_hook_tx.send(()).unwrap();

        let response = checkpoint.join().unwrap().expect("checkpoint dispatch");
        let HostResponse::Checkpoint(receipt) = response else {
            panic!("checkpoint response");
        };
        assert_eq!(
            receipt.outcome,
            HostCheckpointOutcome::WrittenButSourceMoved,
            "a Current-phase real edit during checkpoint must still count as source moved: {receipt:?}"
        );
        assert_eq!(
            receipt.proof, None,
            "a moved checkpoint must not carry the earlier captured proof: {receipt:?}"
        );
        let _ = reopened.close(&control);
        let _ = reopened.shutdown(&control);
    }
}

/// Ledger 33: which publication may replace or retire the copy from before an edit.
#[cfg(test)]
mod ledger33_copy_replacement {
    use super::*;

    const BEFORE: &str = "pub fn connect() {}\n";
    const AFTER: &str = "pub fn connect() {}\npub fn close() {}\n";

    fn edit(root: &std::path::Path, shared: &SharedIndex, name: &str, content: &str) {
        let path = root.join(name);
        std::fs::write(&path, content).expect("write");
        let receipt = crate::live_index::single_file::admit_and_index_single_path_with_receipt(
            name,
            &path,
            shared,
            shared.current_project_generation(),
        );
        assert_eq!(
            receipt.outcome,
            crate::live_index::single_file::ReindexOutcome::Reindexed
        );
    }

    /// Each file indexed as `BEFORE`, then edited to `AFTER`: one copy each.
    fn edited(names: &[&str]) -> (tempfile::TempDir, SharedIndex) {
        let root = tempfile::tempdir().expect("root");
        for name in names {
            std::fs::write(root.path().join(name), BEFORE).expect("seed");
        }
        let shared = LiveIndex::load(root.path()).expect("cold load");
        for name in names {
            edit(root.path(), &shared, name, AFTER);
        }
        (root, shared)
    }

    /// The names in the stored copy and the publication that owns it.
    fn copy_of(shared: &SharedIndex, name: &str) -> Option<(Vec<String>, PublicationFence)> {
        shared
            .peek_pre_update_snapshot_at_generation(name, shared.current_project_generation())
            .map(|(copy, fence)| {
                let names = copy.symbols.iter().map(|s| s.name.clone()).collect();
                (names, fence)
            })
    }

    fn published_file(shared: &SharedIndex, name: &str) -> IndexedFile {
        shared.read().get_file(name).expect("indexed").clone()
    }

    #[test]
    fn republishing_the_same_bytes_keeps_the_copy_from_before_the_edit() {
        let (_root, shared) = edited(&["db.rs"]);
        let kept = copy_of(&shared, "db.rs").expect("the edit left a copy");
        assert_eq!(kept.0, ["connect"]);
        let before = shared.published_generation().publication_generation;

        shared.update_file("db.rs".to_string(), published_file(&shared, "db.rs"));

        assert!(
            shared.published_generation().publication_generation > before,
            "a real publication, not a hash skip"
        );
        assert_eq!(copy_of(&shared, "db.rs").as_ref(), Some(&kept));
        let generation = shared.current_project_generation();
        let take = || {
            shared
                .take_pre_update_snapshot_for_publication_at_generation("db.rs", generation, kept.1)
        };
        assert!(take().is_some(), "the copy is still usable");
        assert!(take().is_none(), "and only once");
    }

    #[test]
    fn a_receipt_for_the_same_bytes_claims_no_new_copy() {
        let (root, shared) = edited(&["db.rs"]);
        let kept = copy_of(&shared, "db.rs").expect("the edit left a copy");
        let file = published_file(&shared, "db.rs");
        let scouted = crate::discovery::scout_single_path("db.rs", &root.path().join("db.rs"))
            .expect("scout");
        let targets = match &scouted.decision {
            crate::domain::ScoutDecision::Ingest { targets } => *targets,
            other => panic!("expected an ingest decision, got {other:?}"),
        };
        let state_generation = shared.published_generation().health.generation;

        let receipt = shared
            .publish_indexed_file_at_generation(
                "db.rs",
                file,
                scouted,
                targets,
                shared.current_project_generation(),
                state_generation,
            )
            .expect("published");

        assert!(!receipt.snapshot_created, "nothing changed to copy");
        assert_eq!(copy_of(&shared, "db.rs"), Some(kept));
    }

    #[test]
    fn a_verify_batch_retires_only_the_changed_files_copy() {
        let (root, shared) = edited(&["db.rs", "peer.rs"]);
        let peer = copy_of(&shared, "peer.rs").expect("the peer's copy");
        assert!(copy_of(&shared, "db.rs").is_some());

        let path = root.path().join("db.rs");
        let bytes = b"pub fn connect() {}\npub fn open() {}\n".to_vec();
        std::fs::write(&path, &bytes).expect("third content");
        let scouted = crate::discovery::scout_single_path("db.rs", &path).expect("scout");
        let published = shared.published_generation();
        let verified = crate::live_index::single_file::prepare_snapshot_verify_from_observation(
            "db.rs",
            scouted,
            Some(bytes),
            published.live.files.get("db.rs"),
            Some(root.path()),
            |targets, bytes| crate::knowledge::classify_stable_content("db.rs", targets, bytes),
        )
        .expect("a settled observation");
        let receipt = shared
            .publish_snapshot_verify_at_generation(
                shared.current_project_generation(),
                &[],
                vec![verified],
                None,
            )
            .expect("same project");
        assert_eq!(receipt.indexed, ["db.rs"]);

        assert_eq!(
            copy_of(&shared, "db.rs"),
            None,
            "the copy from before an earlier publication is obsolete"
        );
        assert_eq!(copy_of(&shared, "peer.rs"), Some(peer));
    }
}

#[cfg(test)]
mod ledger33_impact_tickets {
    use super::*;
    use std::time::Duration;

    #[test]
    fn pending_impact_tickets_settle_expire_and_drain() {
        let shared = LiveIndex::empty();
        let later = Instant::now() + Duration::from_secs(60);
        drop(shared.queue_impact_path_observation("src/skipped.rs", later));
        let expired = shared.queue_impact_path_observation("src/skipped.rs", Instant::now());
        let first = shared.queue_impact_path_observation("src/shared.rs", later);
        let second = shared.queue_impact_path_observation("src/shared.rs", later);

        assert!(shared.finish_impact_path_observation(&expired).is_none());
        let first = shared
            .finish_impact_path_observation(&first)
            .expect("a live ticket in the same batch settles");
        let second = shared
            .finish_impact_path_observation(&second)
            .expect("a live ticket in the same batch settles");
        assert!(Arc::ptr_eq(&first.version, &second.version));

        let paths = shared.impact_path_versions.lock();
        assert!(
            !paths.versions.contains_key("src/skipped.rs"),
            "a dropped or expired ticket registers nothing"
        );
        assert!(matches!(
            paths.pending.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    /// Ledger 37. Workers are plain threads, so this measures the registry lock
    /// and the drain, not the Tokio blocking pool.
    #[test]
    #[ignore = "measurement for ledger 37; sets no time bound"]
    fn measure_impact_ticket_burst() {
        for count in [16_usize, 64, 256] {
            let shared = LiveIndex::empty();
            let (reached, at_gate) = mpsc::channel();
            let (release, released) = mpsc::channel::<()>();
            let (settled, drained) = mpsc::channel();
            let _before = set_test_impact_publish_gate(
                &shared,
                ImpactPublishPoint::BeforeSettle,
                Box::new(move || {
                    reached.send(()).unwrap();
                    let _ = released.recv();
                }),
            );
            let _after = set_test_impact_publish_gate(
                &shared,
                ImpactPublishPoint::AfterSettle,
                Box::new(move || settled.send(Instant::now()).unwrap()),
            );
            let writer = shared.clone();
            let publisher = std::thread::spawn(move || {
                let next = (*writer.live.load_full()).clone();
                let _writer = writer.write_mutex.lock();
                writer.swap_and_publish(next);
            });
            at_gate.recv_timeout(Duration::from_secs(5)).unwrap();

            let later = Instant::now() + Duration::from_secs(60);
            let (started, starting) = mpsc::channel();
            let mut tickets = Vec::new();
            let workers: Vec<_> = (0..count)
                .map(|index| {
                    let ticket =
                        shared.queue_impact_path_observation(&format!("{index}.rs"), later);
                    tickets.push(ticket.clone());
                    let shared = shared.clone();
                    let started = started.clone();
                    std::thread::spawn(move || {
                        started.send(()).unwrap();
                        assert!(shared.finish_impact_path_observation(&ticket).is_some());
                    })
                })
                .collect();
            for _ in 0..count {
                starting.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            let parked = workers
                .iter()
                .filter(|worker| !worker.is_finished())
                .count();
            let unsettled = tickets
                .iter()
                .filter(|ticket| ticket.observation.get().is_none())
                .count();
            let released_at = Instant::now();
            drop(release);
            let drain = drained
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .duration_since(released_at);
            publisher.join().unwrap();
            for worker in workers {
                worker.join().unwrap();
            }
            eprintln!(
                "impact burst tickets={count} parked={parked} unsettled={unsettled} \
                 drain={drain:?} last_worker={:?}",
                released_at.elapsed()
            );
        }
    }
}

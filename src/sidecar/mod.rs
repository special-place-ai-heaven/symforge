pub mod governor;
pub mod handlers;
pub mod port_file;
pub mod router;
pub mod server;

pub use governor::RequestGovernor;
pub use server::spawn_sidecar;

use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use serde::Serialize;

/// Handle returned by `spawn_sidecar`. Dropping this or sending on `shutdown_tx`
/// gracefully stops the background axum server and cleans up port/PID files.
///
/// Prefer `shutdown_and_join().await` over a bare `shutdown_tx.send(())`: the
/// helper awaits the server task's completion so the listener is fully dropped
/// before the caller proceeds. This matters in tests where rapid teardown +
/// rebind cycles must not race a still-open listener.
pub struct SidecarHandle {
    /// The ephemeral port the sidecar bound to.
    pub port: u16,
    /// Send `()` on this channel to initiate graceful shutdown.
    pub shutdown_tx: tokio::sync::oneshot::Sender<()>,
    /// Join handle for the spawned axum-serve task. Awaiting this after sending
    /// on `shutdown_tx` guarantees the listener has been dropped.
    pub server_join: tokio::task::JoinHandle<()>,
    /// Shared token stats for the sidecar session.
    /// Pass this `Arc` to `SymForgeServer::new()` so the health tool can report savings.
    pub token_stats: Arc<TokenStats>,
}

impl SidecarHandle {
    /// Signal graceful shutdown and await server-task completion.
    ///
    /// Consumes the handle; the listener and port/PID files are fully released
    /// by the time this returns. Tests should prefer this over a bare
    /// `shutdown_tx.send(())` followed by an arbitrary sleep.
    pub async fn shutdown_and_join(self) {
        let _ = self.shutdown_tx.send(());
        let _ = self.server_join.await;
    }
}

// ---------------------------------------------------------------------------
// TokenStats — per-session atomic counters for hook fire counts and token savings
// ---------------------------------------------------------------------------

/// Lightweight snapshot of all token stats counters. Returned by `/stats`.
#[derive(Debug, Clone, Serialize)]
pub struct StatsSnapshot {
    pub read_fires: usize,
    pub read_saved_tokens: u64,
    pub edit_fires: usize,
    pub edit_saved_tokens: u64,
    pub write_fires: usize,
    pub grep_fires: usize,
    pub grep_saved_tokens: u64,
}

/// In-memory atomic counters tracking hook fires and estimated token savings per hook type.
///
/// All counters start at zero; incremented by handlers on each successful response.
/// Token savings are estimated as `(file_bytes - output_bytes) / 4` (bytes-per-token heuristic).
pub struct TokenStats {
    pub read_fires: AtomicUsize,
    pub read_saved_tokens: AtomicU64,
    pub edit_fires: AtomicUsize,
    pub edit_saved_tokens: AtomicU64,
    /// Write fires track new-file indexing; no savings because it's additive context.
    pub write_fires: AtomicUsize,
    pub grep_fires: AtomicUsize,
    pub grep_saved_tokens: AtomicU64,
    /// Per-tool invocation counts since daemon start.
    pub tool_calls: Mutex<HashMap<String, usize>>,
    /// Per-tool token tracking: tool_name -> (tokens_served, tokens_saved).
    pub tool_token_details: Mutex<HashMap<String, (u64, u64)>>,
    /// Total tokens served across all tool calls this session.
    pub total_tokens_served: AtomicU64,
    /// Total estimated naive-equivalent tokens (what raw file reads would cost).
    pub total_tokens_naive: AtomicU64,
}

impl TokenStats {
    /// Create a new `Arc<TokenStats>` with all counters at zero.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            read_fires: AtomicUsize::new(0),
            read_saved_tokens: AtomicU64::new(0),
            edit_fires: AtomicUsize::new(0),
            edit_saved_tokens: AtomicU64::new(0),
            write_fires: AtomicUsize::new(0),
            grep_fires: AtomicUsize::new(0),
            grep_saved_tokens: AtomicU64::new(0),
            tool_calls: Mutex::new(HashMap::new()),
            tool_token_details: Mutex::new(HashMap::new()),
            total_tokens_served: AtomicU64::new(0),
            total_tokens_naive: AtomicU64::new(0),
        })
    }

    /// Record a Read hook fire. Savings vs competent-manual windowed-read baseline.
    pub fn record_read(&self, file_bytes: u64, output_bytes: u64) {
        self.read_fires.fetch_add(1, Ordering::Relaxed);
        let saved = crate::protocol::format::saved_tokens_vs_competent_manual(
            output_bytes as usize,
            file_bytes as usize,
        );
        self.read_saved_tokens.fetch_add(saved, Ordering::Relaxed);
    }

    /// Record an Edit hook fire. Savings vs competent-manual windowed-read baseline.
    pub fn record_edit(&self, file_bytes: u64, output_bytes: u64) {
        self.edit_fires.fetch_add(1, Ordering::Relaxed);
        let saved = crate::protocol::format::saved_tokens_vs_competent_manual(
            output_bytes as usize,
            file_bytes as usize,
        );
        self.edit_saved_tokens.fetch_add(saved, Ordering::Relaxed);
    }

    /// Record a Write hook fire (new-file indexing). No savings — additive context.
    pub fn record_write(&self) {
        self.write_fires.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a Grep hook fire. Savings vs competent-manual grep+window baseline.
    pub fn record_grep(&self, _file_bytes: u64, output_bytes: u64) {
        self.grep_fires.fetch_add(1, Ordering::Relaxed);
        let baseline_chars =
            crate::protocol::format::estimate_listing_baseline_chars(output_bytes as usize)
                .max(output_bytes as usize);
        let saved = crate::protocol::format::saved_tokens_vs_competent_manual(
            output_bytes as usize,
            baseline_chars,
        );
        self.grep_saved_tokens.fetch_add(saved, Ordering::Relaxed);
    }

    /// Record a single MCP tool invocation by name.
    pub fn record_tool_call(&self, name: &str) {
        let mut map = self.tool_calls.lock();
        *map.entry(name.to_string()).or_insert(0) += 1;
    }

    /// Record per-tool token details: tokens served and tokens saved.
    pub fn record_tool_tokens(&self, tool_name: &str, tokens_served: u64, tokens_saved: u64) {
        let mut map = self.tool_token_details.lock();
        let entry = map.entry(tool_name.to_string()).or_insert((0, 0));
        entry.0 += tokens_served;
        entry.1 += tokens_saved;
        self.total_tokens_served
            .fetch_add(tokens_served, Ordering::Relaxed);
        self.total_tokens_naive
            .fetch_add(tokens_served + tokens_saved, Ordering::Relaxed);
    }

    /// Return per-tool token details sorted by tokens saved descending.
    pub fn tool_token_details(&self) -> Vec<(String, u64, u64)> {
        let map = self.tool_token_details.lock();
        let mut details: Vec<(String, u64, u64)> = map
            .iter()
            .map(|(k, (served, saved))| (k.clone(), *served, *saved))
            .collect();
        details.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        details
    }

    /// Return per-tool invocation counts sorted by count descending, then name ascending.
    pub fn tool_call_counts(&self) -> Vec<(String, usize)> {
        let map = self.tool_calls.lock();
        let mut counts: Vec<(String, usize)> = map.iter().map(|(k, v)| (k.clone(), *v)).collect();
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        counts
    }

    /// Read all counter values atomically (Relaxed ordering — display only).
    pub fn summary(&self) -> StatsSnapshot {
        StatsSnapshot {
            read_fires: self.read_fires.load(Ordering::Relaxed),
            read_saved_tokens: self.read_saved_tokens.load(Ordering::Relaxed),
            edit_fires: self.edit_fires.load(Ordering::Relaxed),
            edit_saved_tokens: self.edit_saved_tokens.load(Ordering::Relaxed),
            write_fires: self.write_fires.load(Ordering::Relaxed),
            grep_fires: self.grep_fires.load(Ordering::Relaxed),
            grep_saved_tokens: self.grep_saved_tokens.load(Ordering::Relaxed),
        }
    }
}

// ---------------------------------------------------------------------------
// SymbolSnapshot — lightweight copy of a symbol for pre/post diff in impact handler
// ---------------------------------------------------------------------------

pub use crate::index_lifecycle::guidance::file_impact::SymbolSnapshot;

/// Public cache shape retained for sidecar embedders.
pub type SymbolSnapshotCache = HashMap<String, Vec<SymbolSnapshot>>;

// ---------------------------------------------------------------------------
// SidecarState — bundles index + stats + symbol cache for all handlers
// ---------------------------------------------------------------------------

/// Axum state type bundling the shared index, token statistics, and pre-edit symbol cache.
///
/// Passed to every handler via `State<SidecarState>`. Replaces bare `SharedIndex` as the
/// axum state type in Plan 06-01. Since C4 (Feature 020 Slice 4, D1) the
/// index is held through the typed `ProjectRuntimeHandle` — the frozen
/// publication_roots census retires bare `SharedIndex` state fields.
#[derive(Clone)]
pub struct SidecarState {
    pub index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle,
    pub token_stats: Arc<TokenStats>,
    /// Canonical project root for file-system reads during impact analysis.
    /// `None` falls back to process cwd for local test setups.
    pub repo_root: Option<PathBuf>,
    /// Per-file symbol snapshot cache for impact diff.
    /// Key: relative file path. Value: symbol list captured after the last impact.
    /// Cache census (C4c): every handler read is fenced by
    /// `ensure_symbol_cache_generation` — a hit is served only at the
    /// generation the cache was associated with, and a generation move
    /// clears it deterministically.
    pub symbol_cache: Arc<RwLock<SymbolSnapshotCache>>,
    pub impact_follow_ups: Arc<ImpactFollowUps>,
}

const IMPACT_FOLLOW_UP_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const IMPACT_FOLLOW_UP_LIMIT: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingImpact {
    pub hook_session: String,
    pub root: PathBuf,
    pub path: String,
    pub content_hash: String,
    pub byte_len: u64,
    pub new_file: bool,
    recorded_at: std::time::Instant,
    record_order: u64,
    project_generation: Option<u64>,
    pub(crate) observation: Option<crate::live_index::store::ImpactPathObservation>,
}

impl PendingImpact {
    fn same_file(&self, other: &PendingImpact) -> bool {
        self.hook_session == other.hook_session
            && self.root == other.root
            && self.path == other.path
            && self.project_generation == other.project_generation
    }

    fn claim_key(&self) -> ImpactClaimKey {
        (
            self.hook_session.clone(),
            (
                self.root.clone(),
                self.path.clone(),
                self.project_generation,
            ),
        )
    }

    fn order(&self) -> ImpactRequestOrder {
        (self.recorded_at, self.record_order)
    }
}

type ImpactFileKey = (PathBuf, String, Option<u64>);
type ImpactClaimKey = (String, ImpactFileKey);
type ImpactRequestOrder = (std::time::Instant, u64);

#[derive(Debug, Default)]
struct PendingImpacts {
    entries: Vec<PendingImpact>,
    forgotten_through: HashMap<ImpactFileKey, std::time::Instant>,
    // Keep request order after a claim leaves the pending queue.
    latest_claimed: HashMap<ImpactClaimKey, ImpactRequestOrder>,
    record_order: u64,
}

impl PendingImpacts {
    fn is_forgotten(&self, entry: &PendingImpact) -> bool {
        self.forgotten_through
            .get(&(
                entry.root.clone(),
                entry.path.clone(),
                entry.project_generation,
            ))
            .is_some_and(|cutoff| entry.recorded_at <= *cutoff)
    }

    fn has_newer_claim(&self, entry: &PendingImpact) -> bool {
        self.latest_claimed
            .get(&entry.claim_key())
            .is_some_and(|order| *order > entry.order())
    }
}

#[derive(Debug, Default)]
pub struct ImpactFollowUps {
    pending: Mutex<PendingImpacts>,
}

pub struct ClaimedImpacts {
    pub entries: Vec<PendingImpact>,
}

impl ImpactFollowUps {
    pub fn record(
        &self,
        hook_session: &str,
        root: &std::path::Path,
        path: &str,
        content_hash: &str,
        byte_len: u64,
        new_file: bool,
    ) {
        self.record_at(
            hook_session,
            root,
            path,
            content_hash,
            byte_len,
            new_file,
            std::time::Instant::now(),
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_at(
        &self,
        hook_session: &str,
        root: &std::path::Path,
        path: &str,
        content_hash: &str,
        byte_len: u64,
        new_file: bool,
        recorded_at: std::time::Instant,
        project_generation: Option<u64>,
    ) {
        self.record_observed_at(
            hook_session,
            root,
            path,
            content_hash,
            byte_len,
            new_file,
            recorded_at,
            project_generation,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_observed_at(
        &self,
        hook_session: &str,
        root: &std::path::Path,
        path: &str,
        content_hash: &str,
        byte_len: u64,
        new_file: bool,
        recorded_at: std::time::Instant,
        project_generation: Option<u64>,
        observation: Option<crate::live_index::store::ImpactPathObservation>,
    ) {
        if recorded_at.elapsed() >= IMPACT_FOLLOW_UP_TTL {
            return;
        }
        let mut entry = PendingImpact {
            hook_session: hook_session.to_string(),
            root: root.to_path_buf(),
            path: path.to_string(),
            content_hash: content_hash.to_string(),
            byte_len,
            new_file,
            recorded_at,
            record_order: 0,
            project_generation,
            observation,
        };
        let mut pending = self.pending.lock();
        // Request start determines order. Serialize records to break timestamp ties.
        pending.record_order += 1;
        entry.record_order = pending.record_order;
        if pending.is_forgotten(&entry)
            || pending.has_newer_claim(&entry)
            || pending
                .entries
                .iter()
                .any(|held| held.same_file(&entry) && held.recorded_at > recorded_at)
        {
            return;
        }
        pending.entries.retain(|held| !held.same_file(&entry));
        push_bounded(&mut pending.entries, entry);
    }

    #[cfg(test)]
    pub fn forget(&self, root: &std::path::Path, path: &str) {
        self.forget_through(root, path, std::time::Instant::now(), None);
    }

    pub(crate) fn forget_through(
        &self,
        root: &std::path::Path,
        path: &str,
        cutoff: std::time::Instant,
        project_generation: Option<u64>,
    ) {
        let mut pending = self.pending.lock();
        pending.entries.retain(|entry| {
            entry.root != root
                || entry.path != path
                || entry.recorded_at > cutoff
                || (entry.project_generation.is_some()
                    && entry.project_generation != project_generation)
        });
        pending
            .forgotten_through
            .retain(|_, prior| prior.elapsed() < IMPACT_FOLLOW_UP_TTL);
        pending
            .forgotten_through
            .entry((root.to_path_buf(), path.to_string(), project_generation))
            .and_modify(|previous| *previous = (*previous).max(cutoff))
            .or_insert(cutoff);
    }

    pub fn claim(&self, hook_session: &str, root: &std::path::Path) -> ClaimedImpacts {
        self.claim_matching(hook_session, root, None, None)
    }

    pub(crate) fn claim_for_generation(
        &self,
        hook_session: &str,
        root: &std::path::Path,
        generation: u64,
        skip_path: Option<&str>,
    ) -> ClaimedImpacts {
        self.claim_matching(hook_session, root, Some(generation), skip_path)
    }

    fn claim_matching(
        &self,
        hook_session: &str,
        root: &std::path::Path,
        generation: Option<u64>,
        skip_path: Option<&str>,
    ) -> ClaimedImpacts {
        let mut pending = self.pending.lock();
        pending
            .entries
            .retain(|entry| entry.recorded_at.elapsed() < IMPACT_FOLLOW_UP_TTL);
        pending
            .latest_claimed
            .retain(|_, (recorded_at, _)| recorded_at.elapsed() < IMPACT_FOLLOW_UP_TTL);
        let (entries, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut pending.entries)
            .into_iter()
            .partition(|entry| {
                entry.hook_session == hook_session
                    && entry.root == root
                    && skip_path != Some(entry.path.as_str())
                    && (generation.is_none()
                        || entry.project_generation.is_none()
                        || entry.project_generation == generation)
            });
        pending.entries = kept;
        for entry in &entries {
            pending
                .latest_claimed
                .insert(entry.claim_key(), entry.order());
        }
        ClaimedImpacts { entries }
    }

    pub fn restore(&self, claimed: &ClaimedImpacts, entry: PendingImpact) {
        if entry.recorded_at.elapsed() >= IMPACT_FOLLOW_UP_TTL {
            return;
        }
        let mut pending = self.pending.lock();
        if pending.is_forgotten(&entry)
            || pending.has_newer_claim(&entry)
            || !claimed.entries.contains(&entry)
            || pending.entries.iter().any(|held| held.same_file(&entry))
        {
            return;
        }
        push_bounded(&mut pending.entries, entry);
    }
}

fn push_bounded(entries: &mut Vec<PendingImpact>, entry: PendingImpact) {
    if entries.len() >= IMPACT_FOLLOW_UP_LIMIT {
        entries.remove(0);
    }
    entries.push(entry);
}

// ---------------------------------------------------------------------------
// build_with_budget — truncate a list of lines at a byte boundary
// ---------------------------------------------------------------------------

/// Join `items` with newlines, stopping before exceeding `max_bytes`.
///
/// If `max_bytes` is 0, all items are returned without truncation.
///
/// Returns `(text, remaining_count)` where `remaining_count` is 0 when no
/// truncation occurred. A canonical truncation suffix is appended when
/// items were dropped.
pub fn build_with_budget(items: &[String], max_bytes: u64) -> (String, usize) {
    crate::index_lifecycle::guidance::read_context::build_with_budget(items, max_bytes)
}

// ---------------------------------------------------------------------------
// Unit tests for Task 1
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // --- TokenStats ---

    #[test]
    fn test_token_stats_new_all_zeros() {
        let stats = TokenStats::new();
        let snap = stats.summary();
        assert_eq!(snap.read_fires, 0);
        assert_eq!(snap.read_saved_tokens, 0);
        assert_eq!(snap.edit_fires, 0);
        assert_eq!(snap.edit_saved_tokens, 0);
        assert_eq!(snap.write_fires, 0);
        assert_eq!(snap.grep_fires, 0);
        assert_eq!(snap.grep_saved_tokens, 0);
    }

    #[test]
    fn test_token_stats_record_read() {
        let stats = TokenStats::new();
        stats.record_read(1000, 200);
        let snap = stats.summary();
        assert_eq!(snap.read_fires, 1);
        // (1000 - 200) / 4 = 200
        assert_eq!(snap.read_saved_tokens, 200);
    }

    #[test]
    fn test_token_stats_record_edit() {
        let stats = TokenStats::new();
        stats.record_edit(800, 300);
        let snap = stats.summary();
        assert_eq!(snap.edit_fires, 1);
        // (800 - 300) / 4 = 125
        assert_eq!(snap.edit_saved_tokens, 125);
    }

    #[test]
    fn test_token_stats_record_write_no_savings() {
        let stats = TokenStats::new();
        stats.record_write();
        let snap = stats.summary();
        assert_eq!(snap.write_fires, 1);
        // No savings fields for write
    }

    #[test]
    fn test_token_stats_record_grep() {
        let stats = TokenStats::new();
        stats.record_grep(2000, 100);
        let snap = stats.summary();
        assert_eq!(snap.grep_fires, 1);
        let expected = crate::protocol::format::saved_tokens_vs_competent_manual(
            100,
            crate::protocol::format::estimate_listing_baseline_chars(100),
        );
        assert_eq!(snap.grep_saved_tokens, expected);
    }

    #[test]
    fn test_token_stats_records_tool_calls() {
        let stats = TokenStats::new();

        stats.record_tool_call("search_text");
        stats.record_tool_call("search_text");
        stats.record_tool_call("get_file_context");

        let counts = stats.tool_call_counts();

        // search_text has the highest count and should appear first.
        assert_eq!(counts[0], ("search_text".to_string(), 2));
        assert_eq!(counts[1], ("get_file_context".to_string(), 1));
        assert_eq!(counts.len(), 2);
    }

    #[test]
    fn test_token_stats_saturating_sub_no_underflow() {
        // output_bytes > file_bytes — should not underflow
        let stats = TokenStats::new();
        stats.record_read(100, 500);
        let snap = stats.summary();
        assert_eq!(
            snap.read_saved_tokens, 0,
            "saturating_sub prevents underflow"
        );
    }

    #[test]
    fn test_token_stats_accumulates_multiple_fires() {
        let stats = TokenStats::new();
        stats.record_read(1000, 200);
        stats.record_read(800, 400);
        let snap = stats.summary();
        assert_eq!(snap.read_fires, 2);
        // 200 + 100 = 300
        assert_eq!(snap.read_saved_tokens, 300);
    }

    // --- build_with_budget ---

    #[test]
    fn test_build_with_budget_no_truncation_when_fits() {
        let items: Vec<String> = vec![
            "line1".to_string(),
            "line2".to_string(),
            "line3".to_string(),
        ];
        let (text, remaining) = build_with_budget(&items, 1000);
        assert_eq!(text, "line1\nline2\nline3");
        assert_eq!(remaining, 0, "no truncation when all items fit");
    }

    #[test]
    fn test_build_with_budget_truncates_at_logical_boundary() {
        // "line1\nline2\nline3" = 5+1+5+1+5 = 17 bytes
        // max_bytes=12 means line1(5+1=6) + line2(5+1=6) = 12 bytes fits,
        // but adding line3(5) would be 12+5=17 > 12
        let items: Vec<String> = vec![
            "line1".to_string(),
            "line2".to_string(),
            "line3".to_string(),
        ];
        let (text, remaining) = build_with_budget(&items, 12);
        assert!(text.contains("line1"), "line1 should be included");
        assert!(text.contains("line2"), "line2 should be included");
        assert!(text.contains("truncated"), "should have truncation suffix");
        assert_eq!(remaining, 1, "1 item was truncated");
    }

    #[test]
    fn test_build_with_budget_zero_means_unlimited() {
        let items: Vec<String> = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let (text, remaining) = build_with_budget(&items, 0);
        assert_eq!(text, "a\nb\nc");
        assert_eq!(remaining, 0);
    }

    #[test]
    fn test_build_with_budget_empty_items() {
        let items: Vec<String> = vec![];
        let (text, remaining) = build_with_budget(&items, 100);
        assert_eq!(text, "");
        assert_eq!(remaining, 0);
    }

    #[test]
    fn test_build_with_budget_truncation_suffix_format() {
        let items: Vec<String> = vec![
            "line1".to_string(),
            "line2".to_string(),
            "line3".to_string(),
            "line4".to_string(),
        ];
        let (text, remaining) = build_with_budget(&items, 12);
        assert!(
            text.ends_with(
                "[truncated] Truncated at ~3 tokens. 2 additional output line(s) not shown."
            ),
            "suffix should use canonical truncation marker and mention 2 remaining items, got: {text}"
        );
        assert_eq!(remaining, 2);
    }

    // --- SidecarState construction ---

    #[test]
    fn test_sidecar_state_constructs() {
        use crate::live_index::store::{CircuitBreakerState, LiveIndex};
        use parking_lot::RwLock;
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::time::{Duration, Instant, SystemTime};

        let index = crate::live_index::SharedIndexHandle::shared(LiveIndex {
            files: HashMap::new(),
            loaded_at: Instant::now(),
            loaded_at_system: SystemTime::now(),
            load_duration: Duration::ZERO,
            cb_state: CircuitBreakerState::new(0.20),
            is_empty: true,
            load_source: crate::live_index::store::IndexLoadSource::EmptyBootstrap,
            snapshot_verify_state: crate::live_index::store::SnapshotVerifyState::NotNeeded,
            reverse_index: HashMap::new(),
            callable_values: Default::default(),
            files_by_basename: HashMap::new(),
            files_by_dir_component: HashMap::new(),
            trigram_index: crate::live_index::trigram::TrigramIndex::new(),
            gitignore: None,
            manifest_entries: Vec::new(),
            coupling_store: None,
            local_empty_reason: std::sync::Arc::new(parking_lot::RwLock::new(None)),
            indexed_root: None,
            restore_unproven_paths: Vec::new(),
        });

        let state = SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                index,
            ),
            token_stats: TokenStats::new(),
            repo_root: None,
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        };

        // Clone must work (derived Clone)
        let _cloned = state.clone();
    }

    #[test]
    fn a_follow_up_is_handed_to_one_answer_and_returns_only_while_nothing_replaced_it() {
        let root = std::path::Path::new("project");
        let follow_ups = ImpactFollowUps::default();
        follow_ups.record("session-a", root, "src/a.rs", "h1", 1, false);
        follow_ups.record("session-b", root, "src/a.rs", "h1", 1, false);

        let first = follow_ups.claim("session-a", root);
        assert_eq!(first.entries.len(), 1);
        assert!(follow_ups.claim("session-a", root).entries.is_empty());
        assert!(
            follow_ups
                .claim("session-a", std::path::Path::new("other"))
                .entries
                .is_empty()
        );

        follow_ups.restore(&first, first.entries[0].clone());
        let second = follow_ups.claim("session-a", root);
        assert_eq!(second.entries, first.entries);

        follow_ups.record("session-a", root, "src/a.rs", "h2", 2, false);
        follow_ups.restore(&second, second.entries[0].clone());
        let newer = follow_ups.claim("session-a", root);
        assert_eq!(newer.entries.len(), 1);
        assert_eq!(newer.entries[0].content_hash, "h2");

        follow_ups.forget(root, "src/b.rs");
        follow_ups.forget(std::path::Path::new("other"), "src/a.rs");
        follow_ups.restore(&newer, newer.entries[0].clone());
        let unrelated = follow_ups.claim("session-a", root);
        assert_eq!(
            unrelated.entries, newer.entries,
            "an answer for another file must not drop this note"
        );

        follow_ups.forget(root, "src/a.rs");
        follow_ups.restore(&unrelated, unrelated.entries[0].clone());
        assert!(follow_ups.claim("session-a", root).entries.is_empty());
        assert_eq!(follow_ups.claim("session-b", root).entries.len(), 0);
    }
}

// Test clock for note lifetimes. A by-value `elapsed` is picked before
// `Instant::elapsed(&self)`, so the queue's own lines read it unchanged.
// It moves only forward, only on this thread, and only while a test holds it.
#[cfg(test)]
thread_local! {
    static CLOCK_AHEAD: std::cell::Cell<std::time::Duration> =
        const { std::cell::Cell::new(std::time::Duration::ZERO) };
}

#[cfg(test)]
trait AheadElapsed {
    fn elapsed(self) -> std::time::Duration;
}

#[cfg(test)]
impl AheadElapsed for std::time::Instant {
    fn elapsed(self) -> std::time::Duration {
        (std::time::Instant::now() + CLOCK_AHEAD.get()).saturating_duration_since(self)
    }
}

#[cfg(test)]
struct ClockAhead;

#[cfg(test)]
impl ClockAhead {
    fn by(ahead: std::time::Duration) -> Self {
        CLOCK_AHEAD.set(ahead);
        Self
    }
}

#[cfg(test)]
impl Drop for ClockAhead {
    fn drop(&mut self) {
        CLOCK_AHEAD.set(std::time::Duration::ZERO);
    }
}

/// Ledger 33: the pending-note queue keeps request order and project
/// generations apart, whenever a request gets round to writing. Times are
/// explicit; nothing waits.
#[cfg(test)]
mod follow_up_request_order {
    use super::*;
    use std::{
        path::Path,
        time::{Duration, Instant},
    };

    struct Queue {
        follow_ups: ImpactFollowUps,
        start: Instant,
    }

    impl Queue {
        fn new() -> Self {
            Self {
                follow_ups: ImpactFollowUps::default(),
                start: Instant::now(),
            }
        }

        fn at(&self, second: u64) -> Instant {
            self.start + Duration::from_secs(second)
        }

        /// The request that started at `second`, in `generation`, leaves `hash`
        /// owed for `path`.
        fn record_in(&self, generation: u64, path: &str, hash: &str, second: u64) {
            self.follow_ups.record_at(
                "session-a",
                Path::new("root"),
                path,
                hash,
                1,
                false,
                self.at(second),
                Some(generation),
            );
        }

        fn record(&self, hash: &str, second: u64) {
            self.record_in(1, "src/db.rs", hash, second);
        }

        fn claim_in(&self, generation: u64, skip_path: Option<&str>) -> ClaimedImpacts {
            self.follow_ups.claim_for_generation(
                "session-a",
                Path::new("root"),
                generation,
                skip_path,
            )
        }

        fn claim(&self) -> ClaimedImpacts {
            self.claim_in(1, None)
        }

        fn restore(&self, claimed: &ClaimedImpacts) {
            for entry in &claimed.entries {
                self.follow_ups.restore(claimed, entry.clone());
            }
        }

        fn forget_in(&self, generation: u64, second: u64) {
            self.follow_ups.forget_through(
                Path::new("root"),
                "src/db.rs",
                self.at(second),
                Some(generation),
            );
        }

        /// What `generation` is still owed, taking it.
        fn owed_in(&self, generation: u64) -> Vec<String> {
            hashes(&self.claim_in(generation, None))
        }

        fn owed(&self) -> Vec<String> {
            self.owed_in(1)
        }
    }

    fn hashes(claimed: &ClaimedImpacts) -> Vec<String> {
        claimed
            .entries
            .iter()
            .map(|entry| entry.content_hash.clone())
            .collect()
    }

    #[test]
    fn an_earlier_request_does_not_evict_a_newer_pending_edit() {
        let queue = Queue::new();
        queue.record("newer", 2);
        queue.record("older", 1);
        assert_eq!(queue.owed(), ["newer"]);
    }

    #[test]
    fn an_earlier_claim_is_not_restored_over_a_newer_pending_edit() {
        let queue = Queue::new();
        queue.record("older", 1);
        let older = queue.claim();
        queue.record("newer", 2);
        queue.restore(&older);
        assert_eq!(queue.owed(), ["newer"]);
    }

    #[test]
    fn an_earlier_claim_is_not_restored_after_the_newer_edit_was_claimed() {
        let queue = Queue::new();
        queue.record("older", 1);
        let older = queue.claim();
        queue.record("newer", 2);
        assert_eq!(queue.owed(), ["newer"]);
        queue.restore(&older);
        assert_eq!(queue.owed(), Vec::<String>::new());
    }

    #[test]
    fn an_earlier_request_recording_late_does_not_follow_a_claimed_newer_edit() {
        let queue = Queue::new();
        queue.record("newer", 2);
        assert_eq!(queue.owed(), ["newer"]);
        queue.record("older", 1);
        assert_eq!(queue.owed(), Vec::<String>::new());
    }

    #[test]
    fn forgetting_through_a_delivered_request_keeps_only_later_edits() {
        let queue = Queue::new();
        queue.record("later", 3);
        queue.forget_in(1, 2);
        queue.record("older", 1);
        assert_eq!(queue.owed(), ["later"]);

        let queue = Queue::new();
        queue.record("older", 1);
        let older = queue.claim();
        queue.forget_in(1, 3);
        queue.forget_in(1, 1);
        queue.restore(&older);
        queue.record("between", 2);
        assert_eq!(queue.owed(), Vec::<String>::new());
        queue.record("later", 4);
        assert_eq!(queue.owed(), ["later"]);
    }

    #[test]
    fn a_project_generation_is_owed_only_its_own_notes() {
        let queue = Queue::new();
        queue.record_in(1, "src/db.rs", "before-the-switch", 2);
        queue.record_in(2, "src/db.rs", "after-the-switch", 1);
        assert_eq!(queue.owed_in(2), ["after-the-switch"]);
        assert_eq!(queue.owed_in(1), ["before-the-switch"]);
    }

    #[test]
    fn a_delivery_in_one_generation_forgets_nothing_in_another() {
        let queue = Queue::new();
        queue.record_in(1, "src/db.rs", "first", 1);
        queue.record_in(2, "src/db.rs", "second", 1);
        queue.forget_in(2, 3);
        queue.record_in(2, "src/db.rs", "second-late", 2);
        assert_eq!(queue.owed_in(2), Vec::<String>::new());
        assert_eq!(queue.owed_in(1), ["first"]);
        queue.record_in(1, "src/db.rs", "first-late", 2);
        assert_eq!(queue.owed_in(1), ["first-late"]);
    }

    #[test]
    fn the_file_an_answer_reports_itself_stays_owed() {
        let queue = Queue::new();
        queue.record("answered-here", 1);
        queue.record_in(1, "src/other.rs", "elsewhere", 1);
        assert_eq!(hashes(&queue.claim_in(1, Some("src/db.rs"))), ["elsewhere"]);
        assert_eq!(queue.owed(), ["answered-here"]);
    }

    impl Queue {
        fn record_for(&self, session: &str, path: &str, hash: &str, recorded_at: Instant) {
            self.follow_ups.record_at(
                session,
                Path::new("root"),
                path,
                hash,
                1,
                false,
                recorded_at,
                Some(1),
            );
        }

        fn claim_by(&self, session: &str) -> ClaimedImpacts {
            self.follow_ups
                .claim_for_generation(session, Path::new("root"), 1, None)
        }

        /// As many live notes as the queue holds, one per file.
        fn fill_to_the_limit(&self) -> Vec<String> {
            (0..IMPACT_FOLLOW_UP_LIMIT)
                .map(|n| {
                    let hash = format!("live-{n}");
                    let path = format!("src/file{n}.rs");
                    self.record_for("session-a", &path, &hash, self.at(LATER + 1));
                    hash
                })
                .collect()
        }
    }

    /// Two answers hold a claim on the same file, both are cancelled, and the
    /// older one gives its note back first.
    fn both_cancelled_older_restored_first(older_second: u64, newer_second: u64) {
        let queue = Queue::new();
        queue.record("older", older_second);
        let older = queue.claim();
        queue.record("newer", newer_second);
        let newer = queue.claim();
        queue.restore(&older);
        queue.restore(&newer);
        assert_eq!(queue.owed(), ["newer"]);
        assert_eq!(queue.owed(), Vec::<String>::new());
    }

    #[test]
    fn a_cancelled_older_claim_restored_first_leaves_the_newer_note_owed_once() {
        both_cancelled_older_restored_first(1, 2);
    }

    #[test]
    fn cancelled_claims_from_the_same_instant_owe_the_later_record_once() {
        both_cancelled_older_restored_first(1, 1);
    }

    #[test]
    fn a_newer_claim_in_one_session_does_not_bar_another_sessions_note() {
        let queue = Queue::new();
        queue.record("a-older", 1);
        let older = queue.claim();
        queue.record("a-newer", 3);
        assert_eq!(queue.owed(), ["a-newer"]);
        queue.restore(&older);
        queue.record_for("session-b", "src/db.rs", "b-note", queue.at(2));
        let other = queue.claim_by("session-b");
        assert_eq!(hashes(&other), ["b-note"]);
        queue.restore(&other);
        assert_eq!(hashes(&queue.claim_by("session-b")), ["b-note"]);
    }

    /// Seconds after a test's start: once the clock is this far ahead, a note
    /// from the first seconds has expired and one from `LATER + 1` is live.
    const LATER: u64 = 3600;

    #[test]
    fn an_expired_record_displaces_nothing_at_the_limit() {
        let queue = Queue::new();
        let _clock = ClockAhead::by(Duration::from_secs(LATER));
        assert!(
            queue.at(1).elapsed() >= IMPACT_FOLLOW_UP_TTL,
            "the test clock moved"
        );
        let live = queue.fill_to_the_limit();
        queue.record_for("session-a", "src/db.rs", "expired", queue.at(1));
        assert_eq!(queue.owed(), live);
    }

    #[test]
    fn an_expired_restore_displaces_nothing_at_the_limit() {
        let queue = Queue::new();
        queue.record("expiring", 1);
        let claimed = queue.claim();
        assert_eq!(hashes(&claimed), ["expiring"]);
        let _clock = ClockAhead::by(Duration::from_secs(LATER));
        assert!(
            queue.at(1).elapsed() >= IMPACT_FOLLOW_UP_TTL,
            "the test clock moved"
        );
        let live = queue.fill_to_the_limit();
        queue.restore(&claimed);
        assert_eq!(queue.owed(), live);
    }
}

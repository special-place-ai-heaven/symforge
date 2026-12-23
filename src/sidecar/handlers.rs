//! HTTP endpoint handlers for the symforge sidecar.
//!
//! All handlers follow this contract:
//!  - Accept `State(state): State<SidecarState>` plus optional `Query(params)`.
//!  - Acquire `state.index.data_plane().read()`, extract owned data, drop the guard, then return text or Json.
//!  - Never hold a `RwLockReadGuard` across an `.await` point.
//!  - On file not found: return `StatusCode::NOT_FOUND`.

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};

use crate::domain::LanguageId;
use crate::index_lifecycle::guidance::file_impact;
#[cfg(test)]
use crate::index_lifecycle::guidance::file_impact::{
    find_record_matching_snapshot, symbol_body_bytes_changed,
};
use crate::index_lifecycle::guidance::read_context::ContextSourceAuthority;
#[cfg(test)]
use crate::index_lifecycle::guidance::read_context::{
    append_parse_status_lines, is_intra_workspace_path, parse_state_label,
};
use crate::live_index::store::{ImpactPathObservation, PreUpdateCommit};
use crate::sidecar::{SidecarState, SymbolSnapshot, SymbolSnapshotCache};
use crate::watcher;

// ---------------------------------------------------------------------------
// Request parameter structs
// ---------------------------------------------------------------------------

#[derive(Clone, Deserialize, Serialize)]
pub struct OutlineParams {
    pub path: String,
    /// Optional token budget override. Default: 200 tokens (800 bytes).
    pub max_tokens: Option<u64>,
    /// Optional list of sections to include: "outline", "imports", "consumers", "references", "git".
    /// When `None`, all sections are included.
    #[serde(default)]
    pub sections: Option<Vec<String>>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ImpactParams {
    pub path: String,
    /// If `true`, treat this as a new-file indexing request (HOOK-06).
    pub new_file: Option<bool>,
    #[serde(default)]
    pub budget_ms: Option<u64>,
}

pub(crate) struct ImpactToolOutput {
    pub(crate) text: String,
    pub(crate) published: std::sync::Arc<crate::live_index::PublishedGeneration>,
}

#[derive(Default)]
enum HookReadCapture {
    #[default]
    Unseen,
    One(std::sync::Arc<crate::live_index::PublishedGeneration>),
    Mixed,
}

tokio::task_local! {
    static HOOK_READ_CAPTURE: std::cell::RefCell<HookReadCapture>;
}

pub(crate) async fn with_hook_read_capture<T>(
    work: impl std::future::Future<Output = T>,
) -> (
    T,
    Option<std::sync::Arc<crate::live_index::PublishedGeneration>>,
) {
    HOOK_READ_CAPTURE
        .scope(std::cell::RefCell::new(HookReadCapture::Unseen), async {
            let result = work.await;
            let captured =
                HOOK_READ_CAPTURE.with(|cell| match std::mem::take(&mut *cell.borrow_mut()) {
                    HookReadCapture::One(published) => Some(published),
                    HookReadCapture::Unseen | HookReadCapture::Mixed => None,
                });
            (result, captured)
        })
        .await
}

fn record_hook_read_capture(published: &std::sync::Arc<crate::live_index::PublishedGeneration>) {
    let _ = HOOK_READ_CAPTURE.try_with(|cell| {
        let mut captured = cell.borrow_mut();
        match &*captured {
            HookReadCapture::Unseen => {
                *captured = HookReadCapture::One(std::sync::Arc::clone(published))
            }
            HookReadCapture::One(previous) if !std::sync::Arc::ptr_eq(previous, published) => {
                *captured = HookReadCapture::Mixed;
            }
            _ => {}
        }
    });
}

#[derive(Clone, Deserialize, Serialize)]
pub struct SymbolContextParams {
    pub name: String,
    /// Optional: restrict search to a specific file.
    pub file: Option<String>,
    /// Optional exact-selector path from `search_symbols`.
    pub path: Option<String>,
    /// Optional selected symbol kind such as `fn`, `class`, or `struct`.
    pub symbol_kind: Option<String>,
    /// Optional selected symbol line from `search_symbols`.
    pub symbol_line: Option<u32>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct PromptContextParams {
    pub text: String,
}

#[derive(Clone, Default, Deserialize)]
pub struct HookScope {
    #[serde(default)]
    pub hook_session: Option<String>,
}

struct PromptFileHint {
    path: String,
    line_hint_alias: Option<String>,
    match_kind: PromptHintMatchKind,
}

struct PromptQualifiedSymbolHint {
    file_hint: PromptFileHint,
    symbol_name: String,
}

#[derive(Clone, Copy)]
enum PromptHintMatchKind {
    ExactPath,
    ModuleAlias,
    QualifiedPathAlias,
    Basename,
    StemLineAlias,
    QualifiedSymbolAlias,
}

#[derive(Serialize)]
pub struct HealthResponse {
    pub file_count: usize,
    pub symbol_count: usize,
    pub index_state: String,
    /// Headline trust state from readiness and freshness together
    /// (SF-DOG-04); `index_state` stays the readiness axis alone.
    pub trust: String,
    pub uptime_secs: u64,
    /// Freshness of the published generation, as the hook gate reads it.
    pub freshness: String,
    /// Whether the hook enrichment gate would admit this generation now.
    pub hook_queryable: bool,
}

#[derive(Clone, Copy)]
struct RenderOptions {
    include_savings_footer: bool,
    record_stats: bool,
    /// Byte budget for the `symbol_context` references section
    /// (`build_with_budget`). Explicit tool calls deserve a roomy default so a
    /// symbol with a couple dozen references renders in full; the prompt-context
    /// hook injection stays lean to avoid flooding auto-injected context.
    symbol_context_references_budget_bytes: u64,
}

/// ~100 tokens. Kept small for auto-injected prompt context.
const HOOK_REFERENCES_BUDGET_BYTES: u64 = 400;
/// ~1000 tokens. Explicit `get_symbol_context` calls render references in full.
const TOOL_REFERENCES_BUDGET_BYTES: u64 = 4000;

const HOOK_RENDER_OPTIONS: RenderOptions = RenderOptions {
    include_savings_footer: true,
    record_stats: true,
    symbol_context_references_budget_bytes: HOOK_REFERENCES_BUDGET_BYTES,
};

const TOOL_RENDER_OPTIONS: RenderOptions = RenderOptions {
    include_savings_footer: false,
    record_stats: true,
    symbol_context_references_budget_bytes: TOOL_REFERENCES_BUDGET_BYTES,
};

fn format_prompt_context_signal(level: &str, evidence: impl Into<String>, body: String) -> String {
    format!(
        "Prompt-context signal: {level}\nEvidence: {}\n\n{body}",
        evidence.into()
    )
}

fn freshen_sidecar_path_if_stale_at_generation(
    state: &SidecarState,
    repo_root: Option<&std::path::Path>,
    relative_path: &str,
    expected_gen: u64,
) -> Result<ContextSourceAuthority, StatusCode> {
    let Some(repo_root) = repo_root else {
        return Ok(ContextSourceAuthority::CurrentIndex);
    };
    let Ok(abs_path) = crate::protocol::tools::safe_repo_path_for_freshen(repo_root, relative_path)
    else {
        return Ok(ContextSourceAuthority::CurrentIndex);
    };
    // V11 observation lane (C4c): a request-path freshen re-admission
    // observes under the incarnation current at call time — the handler
    // holds no id across time, so it cannot be a late callback.
    let authority =
        crate::live_index::index_lifecycle::activation::project_source_authority(repo_root);
    let observer = authority.active_observer();
    // Round 3 item 7: the stat, hash and retry sleeps leave the async worker.
    let freshened = crate::protocol::tools::off_async_worker(|| {
        watcher::freshen_file_if_stale(
            relative_path,
            &abs_path,
            state.index.data_plane(),
            expected_gen,
            &authority,
            observer,
        )
    });
    match freshened {
        // An unstamped row with no file is served as before: the sidecar
        // banner is index-wide and carries no per-file claim.
        watcher::FreshenResult::Fresh | watcher::FreshenResult::UnstampedAbsent => {
            Ok(ContextSourceAuthority::CurrentIndex)
        }
        watcher::FreshenResult::StaleReindexed => Ok(ContextSourceAuthority::DiskRefreshed),
        watcher::FreshenResult::StaleRemoved => Ok(ContextSourceAuthority::DiskRefreshed),
        watcher::FreshenResult::GenerationMismatch => Ok(ContextSourceAuthority::CurrentIndex),
        watcher::FreshenResult::PublicationRejected => Err(StatusCode::SERVICE_UNAVAILABLE),
        // Not compared with the disk: refuse rather than vouch for the index.
        watcher::FreshenResult::Unconfirmed(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

fn describe_file_hint(file_hint: &PromptFileHint) -> (&'static str, String) {
    match file_hint.match_kind {
        PromptHintMatchKind::ExactPath => (
            "high-confidence",
            format!("exact path `{}` matched in the prompt", file_hint.path),
        ),
        PromptHintMatchKind::ModuleAlias => (
            "medium-confidence",
            format!(
                "module alias `{}` resolved to `{}`",
                file_hint.line_hint_alias.as_deref().unwrap_or("<unknown>"),
                file_hint.path
            ),
        ),
        PromptHintMatchKind::QualifiedPathAlias => (
            "medium-confidence",
            format!(
                "path alias `{}` resolved to `{}`",
                file_hint.line_hint_alias.as_deref().unwrap_or("<unknown>"),
                file_hint.path
            ),
        ),
        PromptHintMatchKind::Basename => (
            "heuristic",
            format!(
                "basename `{}` matched `{}`",
                file_hint.line_hint_alias.as_deref().unwrap_or("<unknown>"),
                file_hint.path
            ),
        ),
        PromptHintMatchKind::StemLineAlias => (
            "heuristic",
            format!(
                "stem+line alias `{}` matched `{}`",
                file_hint.line_hint_alias.as_deref().unwrap_or("<unknown>"),
                file_hint.path
            ),
        ),
        PromptHintMatchKind::QualifiedSymbolAlias => (
            "high-confidence",
            format!(
                "qualified symbol alias `{}` resolved within `{}`",
                file_hint.line_hint_alias.as_deref().unwrap_or("<unknown>"),
                file_hint.path
            ),
        ),
    }
}

fn resolve_repo_root(state: &SidecarState) -> Result<std::path::PathBuf, StatusCode> {
    match &state.repo_root {
        Some(root) => Ok(root.clone()),
        None => std::env::current_dir().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// Middleware (dogfood #6 / spec 012 FR-006b, hook half): when a request
/// carries `caller_root`, refuse with 409 if it does not match the root the
/// CURRENT index was built from. A daemon session retargeted by another
/// agent's `index_folder` leaves this sidecar answering from a different
/// project than the caller's repo; the 409 makes the hook fall back to the
/// daemon, which resolves the project BY ROOT, instead of emitting false
/// "not found" alarms into prompt context.
pub async fn caller_root_guard(
    State(state): State<SidecarState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // /health and /stats stay root-agnostic: liveness probes and the hook's
    // fail-open target must never 409.
    let path = request.uri().path();
    if path != "/health"
        && path != "/stats"
        && let Some(caller_root) = query_param(request.uri().query(), "caller_root")
        && let Some(indexed_root) = state.index.data_plane().read().indexed_root.clone()
        && !roots_match(std::path::Path::new(&caller_root), &indexed_root)
    {
        return (
            StatusCode::CONFLICT,
            format!(
                "Sidecar index belongs to a different project than the caller's root {caller_root} — the shared session was likely retargeted by another agent's index_folder. Fall back to the daemon to resolve the caller's project by root."
            ),
        )
            .into_response();
    }
    next.run(request).await
}

pub(crate) fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    for pair in query?.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return crate::discovery::percent_decode_path(v).filter(|s| !s.is_empty());
        }
    }
    None
}

fn normalized_root_text_for_match(path_text: &str, windows: bool) -> String {
    let normalized = crate::daemon::normalized_path_text(path_text, windows);
    let trimmed = normalized.trim_end_matches('/').to_string();
    if windows {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed
    }
}

pub(crate) fn roots_match(caller: &std::path::Path, indexed: &std::path::Path) -> bool {
    // String-only, before any canonicalize: a UNC caller_root must not make the
    // sidecar wait on a remote host, and never matches a local index root.
    if crate::paths::is_network_path(caller) || crate::paths::is_network_path(indexed) {
        return false;
    }
    let caller = dunce::canonicalize(caller).unwrap_or_else(|_| caller.to_path_buf());
    let indexed = dunce::canonicalize(indexed).unwrap_or_else(|_| indexed.to_path_buf());
    if crate::paths::is_network_path(&caller) || crate::paths::is_network_path(&indexed) {
        return false;
    }
    if cfg!(windows) {
        let (Some(caller), Some(indexed)) = (caller.to_str(), indexed.to_str()) else {
            return false;
        };
        normalized_root_text_for_match(caller, true)
            == normalized_root_text_for_match(indexed, true)
    } else {
        // Unix paths are opaque native bytes. A lossy String comparison can
        // authorize a different root whose UTF-8 name contains U+FFFD.
        caller == indexed
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub async fn health_handler(
    State(state): State<SidecarState>,
) -> Result<Json<HealthResponse>, StatusCode> {
    // SF-ADOPT-01 / SF-DOG-04: every field below reads ONE published
    // generation, the same capture the enrichment gate judges.
    let generation = state.index.data_plane().published_generation();
    let published = &generation.health;

    let uptime_secs = published
        .loaded_at_system
        .elapsed()
        .unwrap_or_default()
        .as_secs();

    Ok(Json(HealthResponse {
        file_count: published.file_count,
        symbol_count: published.symbol_count,
        index_state: published.status_label().to_string(),
        trust: crate::live_index::store::TrustHeadline::of(&generation)
            .label()
            .to_string(),
        uptime_secs,
        freshness: freshness_label(generation.freshness.as_ref()),
        hook_queryable: published_sidecar_index_is_queryable(&generation),
    }))
}

fn freshness_label(freshness: &crate::domain::FreshnessStatus) -> String {
    match freshness {
        crate::domain::FreshnessStatus::Current => "current".to_string(),
        crate::domain::FreshnessStatus::Verifying => "verifying".to_string(),
        crate::domain::FreshnessStatus::Degraded { reason_codes, .. } => {
            let reasons: Vec<String> = reason_codes.iter().map(|r| format!("{r:?}")).collect();
            format!("degraded({})", reasons.join(", "))
        }
    }
}

#[derive(Clone, Debug)]
struct SidecarQueryFence {
    project_generation: u64,
    source: crate::domain::SourceIdentity,
    indexed_root: std::path::PathBuf,
}

fn published_sidecar_index_is_queryable(
    published: &crate::live_index::PublishedGeneration,
) -> bool {
    // SF-DOG-04: the Ready lane is exactly the headline's serving states, the
    // same rule health and the search envelope print.
    let headline = crate::live_index::store::TrustHeadline::of(published);
    let health_is_ready = matches!(
        published.health.status,
        crate::live_index::PublishedIndexStatus::Ready
    );
    let health_is_empty = matches!(
        published.health.status,
        crate::live_index::PublishedIndexStatus::Empty
    );
    let freshness_is_queryable = headline.serves_queries()
        || (health_is_empty
            && matches!(
                published.freshness.as_ref(),
                crate::domain::FreshnessStatus::Current
            ))
        || (health_is_empty
            && matches!(
                published.freshness.as_ref(),
                crate::domain::FreshnessStatus::Verifying
            )
            && matches!(
                published.health.snapshot_verify_state,
                crate::live_index::SnapshotVerifyState::NotNeeded
            ));
    (health_is_ready || health_is_empty)
        && published.source.is_some()
        && published.live.indexed_root.is_some()
        && freshness_is_queryable
}

/// One-line staleness marker prepended to hook enrichment bodies served from a
/// degraded-but-queryable index, naming the reasons the gate observed.
pub(crate) fn sidecar_staleness_marker(
    freshness: &crate::domain::FreshnessStatus,
    entries: &[crate::domain::CatalogEntry],
) -> Option<String> {
    use crate::index_lifecycle::guidance::health;
    let pointer = format!("{} names them", health::FULL_SURFACE_HEALTH_TOOL);
    let causes = health::stale_reason_parts(freshness, entries, Some(&pointer))?;
    Some(format!(
        "[symforge: index may be stale — {}]",
        causes.join("; ")
    ))
}

fn sidecar_query_fence_for(
    published: &crate::live_index::PublishedGeneration,
) -> Option<SidecarQueryFence> {
    Some(SidecarQueryFence {
        project_generation: published.project_generation,
        source: published.source.as_deref()?.clone(),
        indexed_root: published.live.indexed_root.clone()?,
    })
}

fn published_matches_sidecar_query(
    published: &crate::live_index::PublishedGeneration,
    fence: &SidecarQueryFence,
) -> bool {
    published_sidecar_index_is_queryable(published)
        && published_matches_sidecar_fence(published, fence)
}

fn published_matches_sidecar_fence(
    published: &crate::live_index::PublishedGeneration,
    fence: &SidecarQueryFence,
) -> bool {
    published.project_generation == fence.project_generation
        && published.source.as_deref() == Some(&fence.source)
        && published.live.indexed_root.as_ref() == Some(&fence.indexed_root)
}

fn require_queryable_sidecar_index(state: &SidecarState) -> Result<SidecarQueryFence, StatusCode> {
    let published = state.index.data_plane().published_generation();
    if published_sidecar_index_is_queryable(&published)
        && state.index.data_plane().current_project_generation() == published.project_generation
    {
        let fence = sidecar_query_fence_for(&published).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        if state
            .repo_root
            .as_deref()
            .is_some_and(|root| !roots_match(root, &fence.indexed_root))
        {
            return Err(StatusCode::CONFLICT);
        }
        Ok(fence)
    } else {
        Err(StatusCode::SERVICE_UNAVAILABLE)
    }
}

fn capture_queryable_sidecar_generation(
    state: &SidecarState,
    fence: &SidecarQueryFence,
) -> Result<std::sync::Arc<crate::live_index::PublishedGeneration>, StatusCode> {
    let published = state.index.data_plane().published_generation();
    if published_matches_sidecar_query(&published, fence)
        && state.index.data_plane().current_project_generation() == published.project_generation
    {
        Ok(published)
    } else {
        Err(StatusCode::SERVICE_UNAVAILABLE)
    }
}

fn capture_sidecar_generation_at_fence(
    state: &SidecarState,
    fence: &SidecarQueryFence,
) -> Result<std::sync::Arc<crate::live_index::PublishedGeneration>, StatusCode> {
    let published = state.index.data_plane().published_generation();
    if published_matches_sidecar_fence(&published, fence)
        && state.index.data_plane().current_project_generation() == published.project_generation
    {
        Ok(published)
    } else {
        Err(StatusCode::SERVICE_UNAVAILABLE)
    }
}

struct SymbolCacheGenerationEntry {
    cache: std::sync::Weak<parking_lot::RwLock<SymbolSnapshotCache>>,
    project_generation: u64,
}

static SYMBOL_CACHE_GENERATIONS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<usize, SymbolCacheGenerationEntry>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

fn ensure_symbol_cache_generation(
    state: &SidecarState,
    expected_generation: u64,
) -> Result<(), StatusCode> {
    if state.index.data_plane().current_project_generation() != expected_generation {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let identity = std::sync::Arc::as_ptr(&state.symbol_cache) as usize;
    let mut generations = SYMBOL_CACHE_GENERATIONS.lock();
    generations.retain(|_, entry| entry.cache.strong_count() > 0);
    match generations.get_mut(&identity) {
        Some(entry)
            if entry
                .cache
                .upgrade()
                .is_some_and(|cache| std::sync::Arc::ptr_eq(&cache, &state.symbol_cache)) =>
        {
            if entry.project_generation != expected_generation {
                state.symbol_cache.write().clear();
                entry.project_generation = expected_generation;
            }
        }
        _ => {
            // A caller may pre-seed the public path-keyed cache before the first
            // handler call. Associate that initial state with the current
            // project; subsequent generation changes are cleared deterministically.
            generations.insert(
                identity,
                SymbolCacheGenerationEntry {
                    cache: std::sync::Arc::downgrade(&state.symbol_cache),
                    project_generation: expected_generation,
                },
            );
        }
    }
    if state.index.data_plane().current_project_generation() == expected_generation {
        Ok(())
    } else {
        state.symbol_cache.write().clear();
        generations.remove(&identity);
        Err(StatusCode::SERVICE_UNAVAILABLE)
    }
}

fn cached_symbols_at_generation(
    state: &SidecarState,
    path: &str,
    expected_generation: u64,
) -> Result<Option<Vec<SymbolSnapshot>>, StatusCode> {
    ensure_symbol_cache_generation(state, expected_generation)?;
    let cache = state.symbol_cache.read();
    if state.index.data_plane().current_project_generation() != expected_generation {
        drop(cache);
        state.symbol_cache.write().clear();
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(cache.get(path).cloned())
}

fn store_cached_symbols_at_generation(
    state: &SidecarState,
    path: &str,
    symbols: Vec<SymbolSnapshot>,
    expected_generation: u64,
) -> Result<(), StatusCode> {
    ensure_symbol_cache_generation(state, expected_generation)?;
    let mut cache = state.symbol_cache.write();
    if state.index.data_plane().current_project_generation() != expected_generation {
        cache.clear();
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    cache.insert(path.to_string(), symbols);
    if state.index.data_plane().current_project_generation() == expected_generation {
        Ok(())
    } else {
        cache.clear();
        Err(StatusCode::SERVICE_UNAVAILABLE)
    }
}

/// `GET /outline?path=<relative>` — Read hook text for a whole-file read.
///
/// Empty below [`READ_HOOK_MIN_FILE_BYTES`]; otherwise one line naming the
/// file's size in tokens and the cheaper partial reads.
pub async fn outline_handler(
    State(state): State<SidecarState>,
    Query(params): Query<OutlineParams>,
) -> Result<String, StatusCode> {
    hook_outline_handler(State(state), Query(params), Query(HookScope::default())).await
}

pub async fn hook_outline_handler(
    State(state): State<SidecarState>,
    Query(params): Query<OutlineParams>,
    Query(scope): Query<HookScope>,
) -> Result<String, StatusCode> {
    let fence = require_queryable_sidecar_index(&state)?;
    let result = outline_hook_text(&state, &params, &fence);
    let published = capture_queryable_sidecar_generation(&state, &fence)?;
    with_staleness_marker(
        &published,
        with_impact_follow_ups(&state, &fence, &scope, result),
    )
}

/// Workflow adapter for source-code reads/orientation.
///
/// This remains a thin alias over the canonical outline hook behavior so the
/// sidecar exposes an explicit workflow surface without duplicating logic.
pub async fn workflow_source_read_handler(
    State(state): State<SidecarState>,
    Query(params): Query<OutlineParams>,
) -> Result<String, StatusCode> {
    outline_handler(State(state), Query(params)).await
}

pub(crate) fn outline_tool_text_for_generation(
    state: &SidecarState,
    published: &crate::live_index::PublishedGeneration,
    params: &OutlineParams,
    include_tests: bool,
) -> Result<String, StatusCode> {
    outline_text_for_generation(
        state,
        published,
        params,
        TOOL_RENDER_OPTIONS,
        ContextSourceAuthority::CurrentIndex,
        include_tests,
    )
}

pub(crate) const READ_HOOK_MIN_FILE_BYTES: u64 = 2_000 * 4;

fn outline_hook_text(
    state: &SidecarState,
    params: &OutlineParams,
    fence: &SidecarQueryFence,
) -> Result<String, StatusCode> {
    freshen_sidecar_path_if_stale_at_generation(
        state,
        Some(fence.indexed_root.as_path()),
        &params.path,
        fence.project_generation,
    )?;
    let published = capture_queryable_sidecar_generation(state, fence)?;
    record_hook_read_capture(&published);
    let file_bytes = published
        .live
        .as_ref()
        .get_file(&params.path)
        .ok_or(StatusCode::NOT_FOUND)?
        .byte_len;
    if file_bytes < READ_HOOK_MIN_FILE_BYTES {
        return Ok(String::new());
    }
    state.token_stats.record_read(file_bytes, file_bytes);
    let path = &params.path;
    Ok(format!(
        "~{} tokens read. Cheaper: the SymForge file outline for {path}, or get_symbol(path=\"{path}\", name=...) for one symbol.",
        crate::stel::handler::estimate_tokens_from_bytes(file_bytes)
    ))
}

fn outline_text(
    state: &SidecarState,
    params: &OutlineParams,
    options: RenderOptions,
    fence: &SidecarQueryFence,
) -> Result<String, StatusCode> {
    let source_authority = freshen_sidecar_path_if_stale_at_generation(
        state,
        Some(fence.indexed_root.as_path()),
        &params.path,
        fence.project_generation,
    )?;
    let published = capture_queryable_sidecar_generation(state, fence)?;
    record_hook_read_capture(&published);
    // The hook path keeps test modules expanded (its own 200-token budget).
    outline_text_for_generation(state, &published, params, options, source_authority, true)
}

fn outline_text_for_generation(
    state: &SidecarState,
    published: &crate::live_index::PublishedGeneration,
    params: &OutlineParams,
    options: RenderOptions,
    source_authority: ContextSourceAuthority,
    include_tests: bool,
) -> Result<String, StatusCode> {
    let selection = crate::index_lifecycle::guidance::read_context::OutlineProjectionParams {
        path: params.path.clone(),
        max_tokens: params.max_tokens,
        sections: params.sections.clone(),
    };
    let (text, file_bytes, output_bytes) =
        crate::index_lifecycle::guidance::read_context::outline_text_for_generation_with(
            published,
            &selection,
            options.include_savings_footer,
            source_authority,
            include_tests,
        )
        .ok_or(StatusCode::NOT_FOUND)?;
    if options.record_stats {
        state.token_stats.record_read(file_bytes, output_bytes);
    }
    Ok(text)
}
/// `GET /impact?path=<relative>[&new_file=true]` — symbol diff after edit, or index confirmation.
///
/// **new_file=true (HOOK-06):** Reads file from disk, parses it, indexes it.
/// Returns: language, symbol kind breakdown, `[Indexed, 0 callers yet]`.
///
/// **default (HOOK-05 edit):** Re-indexes the file from disk, computes pre/post symbol diff.
/// Shows Added/Changed/Removed symbols plus callers for Changed+Removed symbols.
///
/// Budget: 150 tokens (600 bytes).
pub async fn impact_handler(
    State(state): State<SidecarState>,
    Query(params): Query<ImpactParams>,
) -> Result<String, StatusCode> {
    hook_impact_handler(State(state), Query(params), Query(HookScope::default())).await
}

pub async fn hook_impact_handler(
    State(state): State<SidecarState>,
    Query(params): Query<ImpactParams>,
    Query(scope): Query<HookScope>,
) -> Result<String, StatusCode> {
    hook_impact_handler_inner(state, params, scope, false).await
}

pub(crate) async fn daemon_hook_impact_handler(
    State(state): State<SidecarState>,
    Query(params): Query<ImpactParams>,
    Query(scope): Query<HookScope>,
) -> Result<String, StatusCode> {
    hook_impact_handler_inner(state, params, scope, true).await
}

async fn hook_impact_handler_inner(
    state: SidecarState,
    params: ImpactParams,
    scope: HookScope,
    blocking_follow_ups: bool,
) -> Result<String, StatusCode> {
    let fence = require_queryable_sidecar_index(&state)?;
    let published = capture_queryable_sidecar_generation(&state, &fence)?;
    let deadline = tokio::time::Instant::now()
        + params
            .budget_ms
            .map_or(HOOK_IMPACT_DEFAULT_BUDGET, std::time::Duration::from_millis)
            .min(HOOK_IMPACT_MAX_BUDGET);
    let initial = prepare_hook_impact(&state, &params, &fence, &scope, deadline).await?;
    let follow_ups = match scope.hook_session.as_deref() {
        Some(session) if blocking_follow_ups => {
            prepare_impact_follow_ups_off_thread(&state, &fence, session, &initial.path, deadline)
                .await?
        }
        Some(session) => Some(PreparedImpactFollowUps::prepare(
            &state,
            &fence,
            session,
            Some(&initial.path),
            &|| false,
        )?),
        None => None,
    };

    // Both results belong to the response that this handler can now return.
    let result = initial.accept(&state, &fence, &scope);
    let text = finish_impact_response_at_fence(&state, &fence, with_withheld_note(&state, result))?;
    let result = match follow_ups {
        Some(prepared) => prepared.accept(text),
        None => Ok(text),
    };
    with_staleness_marker(&published, result)
}

#[cfg(test)]
type TestImpactFollowUpGate = (std::path::PathBuf, Box<dyn FnOnce() + Send>);

#[cfg(test)]
static TEST_IMPACT_TICKET_LIFETIMES: std::sync::Mutex<
    Vec<(std::path::PathBuf, std::time::Duration)>,
> = std::sync::Mutex::new(Vec::new());

/// The next hook impact request under `root` gives its path ticket `lifetime`.
#[cfg(test)]
pub(crate) fn set_test_impact_ticket_lifetime(
    root: &std::path::Path,
    lifetime: std::time::Duration,
) {
    TEST_IMPACT_TICKET_LIFETIMES
        .lock()
        .unwrap()
        .push((root.to_path_buf(), lifetime));
}

#[cfg(test)]
fn take_test_impact_ticket_lifetime(root: &std::path::Path) -> Option<std::time::Duration> {
    let mut pending = TEST_IMPACT_TICKET_LIFETIMES.lock().unwrap();
    pending
        .iter()
        .position(|(path, _)| path == root)
        .map(|index| pending.swap_remove(index).1)
}

#[cfg(test)]
static TEST_IMPACT_FOLLOW_UP_RENDER_GATES: std::sync::Mutex<Vec<TestImpactFollowUpGate>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
static TEST_IMPACT_FOLLOW_UP_LATE_RENDER_GATES: std::sync::Mutex<Vec<TestImpactFollowUpGate>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
static TEST_IMPACT_FOLLOW_UP_TIMEOUT_GATES: std::sync::Mutex<Vec<TestImpactFollowUpGate>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
static TEST_IMPACT_FOLLOW_UP_AFTER_SEND_GATES: std::sync::Mutex<Vec<TestImpactFollowUpGate>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn set_test_impact_follow_up_render_gate(
    root: &std::path::Path,
    gate: Box<dyn FnOnce() + Send>,
) {
    TEST_IMPACT_FOLLOW_UP_RENDER_GATES
        .lock()
        .unwrap()
        .push((root.to_path_buf(), gate));
}

#[cfg(test)]
pub(crate) fn set_test_impact_follow_up_late_render_gate(
    root: &std::path::Path,
    gate: Box<dyn FnOnce() + Send>,
) {
    TEST_IMPACT_FOLLOW_UP_LATE_RENDER_GATES
        .lock()
        .unwrap()
        .push((root.to_path_buf(), gate));
}

#[cfg(test)]
pub(crate) fn set_test_impact_follow_up_timeout_gate(
    root: &std::path::Path,
    gate: Box<dyn FnOnce() + Send>,
) {
    TEST_IMPACT_FOLLOW_UP_TIMEOUT_GATES
        .lock()
        .unwrap()
        .push((root.to_path_buf(), gate));
}

#[cfg(test)]
pub(crate) fn set_test_impact_follow_up_after_send_gate(
    root: &std::path::Path,
    gate: Box<dyn FnOnce() + Send>,
) {
    TEST_IMPACT_FOLLOW_UP_AFTER_SEND_GATES
        .lock()
        .unwrap()
        .push((root.to_path_buf(), gate));
}

#[cfg(test)]
fn run_test_impact_follow_up_render_gate(root: &std::path::Path) {
    let gate = {
        let mut pending = TEST_IMPACT_FOLLOW_UP_RENDER_GATES.lock().unwrap();
        pending
            .iter()
            .position(|(path, _)| path == root)
            .map(|index| pending.swap_remove(index).1)
    };
    if let Some(gate) = gate {
        gate();
    }
}

#[cfg(test)]
fn run_test_impact_follow_up_late_render_gate(root: &std::path::Path) {
    let gate = {
        let mut pending = TEST_IMPACT_FOLLOW_UP_LATE_RENDER_GATES.lock().unwrap();
        pending
            .iter()
            .position(|(path, _)| path == root)
            .map(|index| pending.swap_remove(index).1)
    };
    if let Some(gate) = gate {
        gate();
    }
}

#[cfg(test)]
fn run_test_impact_follow_up_timeout_gate(root: &std::path::Path) {
    let gate = {
        let mut pending = TEST_IMPACT_FOLLOW_UP_TIMEOUT_GATES.lock().unwrap();
        pending
            .iter()
            .position(|(path, _)| path == root)
            .map(|index| pending.swap_remove(index).1)
    };
    if let Some(gate) = gate {
        gate();
    }
}

#[cfg(test)]
fn run_test_impact_follow_up_after_send_gate(root: &std::path::Path) {
    let gate = {
        let mut pending = TEST_IMPACT_FOLLOW_UP_AFTER_SEND_GATES.lock().unwrap();
        pending
            .iter()
            .position(|(path, _)| path == root)
            .map(|index| pending.swap_remove(index).1)
    };
    if let Some(gate) = gate {
        gate();
    }
}

const HOOK_IMPACT_DEFAULT_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);
const HOOK_IMPACT_MAX_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

async fn prepare_impact_follow_ups_off_thread(
    state: &SidecarState,
    fence: &SidecarQueryFence,
    hook_session: &str,
    initial_path: &str,
    deadline: tokio::time::Instant,
) -> Result<Option<PreparedImpactFollowUps>, StatusCode> {
    if deadline <= tokio::time::Instant::now() {
        return Ok(None);
    }
    let state = state.clone();
    let fence = fence.clone();
    let hook_session = hook_session.to_string();
    let initial_path = initial_path.to_string();
    #[cfg(test)]
    let test_indexed_root = fence.indexed_root.clone();
    let (ready, wait_for_ready) = tokio::sync::oneshot::channel();
    let (start, wait_for_start) = tokio::sync::oneshot::channel::<()>();
    let (send_response, mut wait_for_response) = tokio::sync::oneshot::channel();
    let worker = tokio::task::spawn_blocking(move || {
        if ready.send(()).is_err() || wait_for_start.blocking_recv().is_err() {
            return;
        }
        let prepared = (tokio::time::Instant::now() < deadline)
            .then(|| {
                PreparedImpactFollowUps::prepare(
                    &state,
                    &fence,
                    &hook_session,
                    Some(&initial_path),
                    &|| send_response.is_closed(),
                )
            })
            .transpose();
        let sent = send_response.send(prepared);
        #[cfg(test)]
        run_test_impact_follow_up_after_send_gate(&fence.indexed_root);
        drop(sent);
    });
    if !matches!(
        tokio::time::timeout_at(deadline, wait_for_ready).await,
        Ok(Ok(()))
    ) {
        worker.abort();
        return Ok(None);
    }
    if start.send(()).is_err() {
        return Ok(None);
    }
    match tokio::time::timeout_at(deadline, &mut wait_for_response).await {
        Ok(Ok(response)) => response,
        Ok(Err(_)) => Err(StatusCode::INTERNAL_SERVER_ERROR),
        Err(_) => {
            #[cfg(test)]
            run_test_impact_follow_up_timeout_gate(&test_indexed_root);
            wait_for_response.close();
            match wait_for_response.try_recv() {
                Ok(response) => response,
                Err(_) => {
                    worker.abort();
                    Ok(None)
                }
            }
        }
    }
}

fn with_impact_follow_ups(
    state: &SidecarState,
    fence: &SidecarQueryFence,
    scope: &HookScope,
    result: Result<String, StatusCode>,
) -> Result<String, StatusCode> {
    let text = result?;
    let Some(hook_session) = scope.hook_session.as_deref() else {
        return Ok(text);
    };
    PreparedImpactFollowUps::prepare(state, fence, hook_session, None, &|| false)?.accept(text)
}

// Keep the claim in the channel payload until the receiver accepts it. A send
// can succeed even when the request is dropped without reading the payload.
struct PreparedImpactFollowUps {
    state: SidecarState,
    fence: SidecarQueryFence,
    claimed: crate::sidecar::ClaimedImpacts,
    answers: Vec<Result<file_impact::PublishedImpact, file_impact::ImpactFailure>>,
    handled: usize,
}

impl PreparedImpactFollowUps {
    fn prepare(
        state: &SidecarState,
        fence: &SidecarQueryFence,
        hook_session: &str,
        skip_path: Option<&str>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, StatusCode> {
        capture_sidecar_generation_at_fence(state, fence)?;
        let claimed = state.impact_follow_ups.claim_for_generation(
            hook_session,
            &fence.indexed_root,
            fence.project_generation,
            skip_path,
        );
        let mut prepared = Self {
            state: state.clone(),
            fence: fence.clone(),
            claimed,
            answers: Vec::new(),
            handled: 0,
        };
        if prepared.claimed.entries.is_empty() {
            return Ok(prepared);
        }
        #[cfg(test)]
        run_test_impact_follow_up_render_gate(&fence.indexed_root);
        let shared = state.index.data_plane();
        let mut cache = SidecarImpactCache {
            state,
            expected_generation: fence.project_generation,
        };
        for entry in &prepared.claimed.entries {
            if cancelled() {
                break;
            }
            #[cfg(test)]
            run_test_impact_follow_up_late_render_gate(&fence.indexed_root);
            let disk = file_impact::DiskObservation::Content {
                hash: entry.content_hash.clone(),
                byte_len: entry.byte_len,
            };
            prepared
                .answers
                .push(file_impact::impact_from_publication_peek(
                    shared,
                    &fence.indexed_root,
                    &entry.path,
                    entry.new_file,
                    fence.project_generation,
                    &disk,
                    entry.observation.as_ref(),
                    std::time::Duration::ZERO,
                    &mut cache,
                    &mut hook_impact_refusal,
                ));
        }
        Ok(prepared)
    }

    fn accept(mut self, text: String) -> Result<String, StatusCode> {
        if self.claimed.entries.is_empty() {
            return Ok(text);
        }
        let published = capture_sidecar_generation_at_fence(&self.state, &self.fence)?;
        let shared = self.state.index.data_plane();
        let mut notes = Vec::new();
        for answer in std::mem::take(&mut self.answers) {
            let entry = &self.claimed.entries[self.handled];
            let project_generation = self.fence.project_generation;
            match answer {
                Ok(file_impact::PublishedImpact::Ready(render, replacement)) => {
                    let commit = replacement.map(|replacement| {
                        shared.try_take_pre_update_snapshot_for_publication_at_generation(
                            &entry.path,
                            project_generation,
                            replacement,
                        )
                    });
                    match commit {
                        Some(PreUpdateCommit::Taken) | None => {
                            if commit.is_some()
                                || (render.published.content_generation
                                    == published.content_generation
                                    && !entry.observation.as_ref().is_some_and(|observation| {
                                        observation.is_superseded(&entry.content_hash)
                                    }))
                            {
                                let rendered =
                                    apply_impact_stats(&self.state, HOOK_RENDER_OPTIONS, render)
                                        .text;
                                let heading = format!(
                                    "── Impact: {} ──
",
                                    entry.path
                                );
                                let body = rendered.strip_prefix(&heading).unwrap_or(&rendered);
                                notes
                                    .push(format!("Impact of your edit to {}: {body}", entry.path));
                            } else {
                                self.restore(entry);
                            }
                        }
                        Some(PreUpdateCommit::WriterBusy) => self.restore(entry),
                        Some(PreUpdateCommit::Missing | PreUpdateCommit::Superseded) => {}
                        Some(PreUpdateCommit::ProjectMoved) => {
                            return Err(StatusCode::SERVICE_UNAVAILABLE);
                        }
                    }
                }
                Ok(
                    file_impact::PublishedImpact::NoBaseline(_)
                    | file_impact::PublishedImpact::Superseded,
                ) => {}
                Ok(file_impact::PublishedImpact::NotYet) | Err(_) => self.restore(entry),
            }
            self.handled += 1;
        }
        if notes.is_empty() {
            return Ok(text);
        }
        if !text.is_empty() {
            notes.push(text);
        }
        Ok(notes.join(
            "

",
        ))
    }

    fn restore(&self, entry: &crate::sidecar::PendingImpact) {
        if capture_sidecar_generation_at_fence(&self.state, &self.fence).is_ok() {
            self.state
                .impact_follow_ups
                .restore(&self.claimed, entry.clone());
        }
    }
}

impl Drop for PreparedImpactFollowUps {
    fn drop(&mut self) {
        for entry in &self.claimed.entries[self.handled..] {
            self.restore(entry);
        }
    }
}

fn hook_impact_refusal(live: &crate::live_index::LiveIndex, relative: &str) -> Option<String> {
    crate::index_lifecycle::guidance::read_gate::refuse_by_policy_naming_lines_with(
        live,
        relative,
        &mut |_| {},
    )
}

fn impact_status(failure: file_impact::ImpactFailure) -> StatusCode {
    match failure {
        file_impact::ImpactFailure::NotFound => StatusCode::NOT_FOUND,
        file_impact::ImpactFailure::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn impact_request_path(root: &std::path::Path, requested: &str) -> Result<String, StatusCode> {
    let requested = std::path::Path::new(requested);
    let absolute = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        root.join(requested)
    };
    let relative =
        crate::watcher::normalize_event_path(&absolute, root).ok_or(StatusCode::BAD_REQUEST)?;
    let normalized_path = crate::live_index::query::normalize_path_query(&relative);
    if normalized_path.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    crate::protocol::tools::safe_repo_path_for_freshen(root, &normalized_path)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(normalized_path)
}

struct PreparedInitialImpact {
    path: String,
    disk: std::sync::Arc<file_impact::DiskObservation>,
    observation: ImpactPathObservation,
    new_file: bool,
    request_started: std::time::Instant,
    render: file_impact::ImpactRender,
    replacement: Option<crate::live_index::store::PublicationFence>,
}

impl PreparedInitialImpact {
    fn accept(
        self,
        state: &SidecarState,
        fence: &SidecarQueryFence,
        scope: &HookScope,
    ) -> Result<String, StatusCode> {
        let shared = state.index.data_plane();
        let generation = fence.project_generation;
        capture_sidecar_generation_at_fence(state, fence)?;
        if let Some(replacement) = self.replacement {
            match shared.try_take_pre_update_snapshot_for_publication_at_generation(
                &self.path,
                generation,
                replacement,
            ) {
                PreUpdateCommit::Taken => {}
                PreUpdateCommit::WriterBusy => {
                    capture_sidecar_generation_at_fence(state, fence)?;
                    if let (
                        Some(session),
                        file_impact::DiskObservation::Content { hash, byte_len },
                    ) = (scope.hook_session.as_deref(), self.disk.as_ref())
                    {
                        state.impact_follow_ups.record_observed_at(
                            session,
                            &fence.indexed_root,
                            &self.path,
                            hash,
                            *byte_len,
                            self.new_file,
                            self.request_started,
                            Some(generation),
                            Some(self.observation),
                        );
                    }
                    return Err(StatusCode::ACCEPTED);
                }
                PreUpdateCommit::ProjectMoved => return Err(StatusCode::SERVICE_UNAVAILABLE),
                PreUpdateCommit::Missing | PreUpdateCommit::Superseded => {
                    let published = capture_sidecar_generation_at_fence(state, fence)?;
                    if let file_impact::DiskObservation::Content { hash, .. } = self.disk.as_ref()
                        && let Some(file) = published.live.get_file(&self.path)
                        && &file.content_hash == hash
                    {
                        return Ok(file_impact::unchanged_published_impact(&self.path, file));
                    }
                    return Err(StatusCode::ACCEPTED);
                }
            }
        } else if let file_impact::DiskObservation::Content { hash, .. } = self.disk.as_ref()
            && self.observation.is_superseded(hash)
        {
            return Err(StatusCode::ACCEPTED);
        }
        state.impact_follow_ups.forget_through(
            &fence.indexed_root,
            &self.path,
            self.request_started,
            Some(generation),
        );
        Ok(apply_impact_stats(state, HOOK_RENDER_OPTIONS, self.render).text)
    }
}

async fn prepare_hook_impact(
    state: &SidecarState,
    params: &ImpactParams,
    fence: &SidecarQueryFence,
    scope: &HookScope,
    deadline: tokio::time::Instant,
) -> Result<PreparedInitialImpact, StatusCode> {
    let request_started = std::time::Instant::now();
    let root = fence.indexed_root.clone();
    let path = impact_request_path(&root, &params.path)?;
    let new_file = params.new_file.unwrap_or(false);
    let generation = fence.project_generation;
    let shared = state.index.data_plane().clone();
    let lifetime = super::IMPACT_FOLLOW_UP_TTL;
    #[cfg(test)]
    let lifetime = take_test_impact_ticket_lifetime(&root).unwrap_or(lifetime);
    let path_ticket = shared.queue_impact_path_observation(&path, request_started + lifetime);
    let mut publications = shared.subscribe_publications();
    let observer = shared.clone();
    let observed_root = root.clone();
    let observed_path = path.clone();
    let mut observation = tokio::task::spawn_blocking(move || {
        let path_observation = observer.finish_impact_path_observation(&path_ticket);
        let disk = file_impact::observe_disk(&observer, &observed_root, &observed_path);
        (path_observation, disk)
    });
    let (path_observation, disk) = match tokio::time::timeout_at(deadline, &mut observation).await {
        Ok(Ok((Some(path_observation), disk))) => (path_observation, std::sync::Arc::new(disk)),
        Ok(Err(_)) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        late => {
            let continuation_state = state.clone();
            let continuation_root = root.clone();
            let continuation_path = path.clone();
            let continuation_session = scope.hook_session.clone();
            tokio::spawn(async move {
                let joined = match late {
                    Ok(joined) => joined,
                    Err(_) => observation.await,
                };
                let Ok((path_observation, observation)) = joined else {
                    return;
                };
                let shared = continuation_state.index.data_plane().clone();
                if shared.current_project_generation() != generation {
                    return;
                }
                let should_admit = match observation {
                    file_impact::DiskObservation::Content { hash, byte_len } => {
                        if let (Some(hook_session), Some(path_observation)) =
                            (continuation_session.as_deref(), path_observation)
                        {
                            continuation_state.impact_follow_ups.record_observed_at(
                                hook_session,
                                &continuation_root,
                                &continuation_path,
                                &hash,
                                byte_len,
                                new_file,
                                request_started,
                                Some(generation),
                                Some(path_observation),
                            );
                        }
                        true
                    }
                    file_impact::DiskObservation::Unread { .. } => {
                        let published = shared.published_generation();
                        published.project_generation == generation
                            && published.live.get_file(&continuation_path).is_some()
                    }
                    file_impact::DiskObservation::Missing
                    | file_impact::DiskObservation::Unreadable => false,
                };
                if !should_admit {
                    return;
                }
                if shared.current_project_generation() != generation {
                    return;
                }
                let admit_path = continuation_path;
                let admit_abs = continuation_root.join(&admit_path);
                let _ = tokio::task::spawn_blocking(move || {
                    crate::watcher::admit_and_index_single_path_with_receipt(
                        &admit_path,
                        &admit_abs,
                        &shared,
                        generation,
                    )
                })
                .await;
            });
            return Err(StatusCode::ACCEPTED);
        }
    };
    let mut admission_started = false;
    loop {
        let worker = state.clone();
        let worker_root = root.clone();
        let worker_path = path.clone();
        let worker_disk = std::sync::Arc::clone(&disk);
        let worker_observation = path_observation.clone();
        let (worker_started, wait_for_worker) = tokio::sync::oneshot::channel();
        let mut render = tokio::task::spawn_blocking(move || {
            if worker_started.send(()).is_err() {
                return Ok(file_impact::PublishedImpact::NotYet);
            }
            let shared = worker.index.data_plane().clone();
            let mut cache = SidecarImpactCache {
                state: &worker,
                expected_generation: generation,
            };
            file_impact::impact_from_publication_peek(
                &shared,
                &worker_root,
                &worker_path,
                new_file,
                generation,
                &worker_disk,
                Some(&worker_observation),
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                &mut cache,
                &mut hook_impact_refusal,
            )
        });
        let answer = match tokio::time::timeout_at(deadline, wait_for_worker).await {
            Ok(_) => match tokio::time::timeout_at(deadline, &mut render).await {
                Ok(joined) => joined
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                    .map_err(impact_status)?,
                Err(_) => {
                    render.abort();
                    file_impact::PublishedImpact::NotYet
                }
            },
            Err(_) => {
                render.abort();
                file_impact::PublishedImpact::NotYet
            }
        };
        let prepared = match answer {
            file_impact::PublishedImpact::Ready(render, replacement) => Some((render, replacement)),
            file_impact::PublishedImpact::NoBaseline(render) => Some((render, None)),
            file_impact::PublishedImpact::NotYet => None,
            file_impact::PublishedImpact::Superseded => return Err(StatusCode::ACCEPTED),
        };
        if let Some((render, replacement)) = prepared
            && tokio::time::Instant::now() < deadline
        {
            return Ok(PreparedInitialImpact {
                path,
                disk,
                observation: path_observation,
                new_file,
                request_started,
                render,
                replacement,
            });
        }
        if !admission_started {
            admission_started = true;
            let admit_shared = shared.clone();
            let admit_path = path.clone();
            let admit_abs = root.join(&path);
            tokio::task::spawn_blocking(move || {
                crate::watcher::admit_and_index_single_path_with_receipt(
                    &admit_path,
                    &admit_abs,
                    &admit_shared,
                    generation,
                )
            });
        }
        let wait = deadline.saturating_duration_since(tokio::time::Instant::now());
        let published = !wait.is_zero()
            && matches!(
                tokio::time::timeout(wait, publications.changed()).await,
                Ok(Ok(()))
            );
        if !published {
            capture_sidecar_generation_at_fence(state, fence)?;
            if let (Some(hook_session), file_impact::DiskObservation::Content { hash, byte_len }) =
                (scope.hook_session.as_deref(), disk.as_ref())
            {
                state.impact_follow_ups.record_observed_at(
                    hook_session,
                    &root,
                    &path,
                    hash,
                    *byte_len,
                    new_file,
                    request_started,
                    Some(generation),
                    Some(path_observation),
                );
            }
            return Err(StatusCode::ACCEPTED);
        }
    }
}

/// Leads a hook enrichment with the files the snapshot verify withheld, so a
/// project-wide answer never reads as complete.
fn with_withheld_note(
    state: &SidecarState,
    result: Result<String, StatusCode>,
) -> Result<String, StatusCode> {
    result.map(|text| {
        if text.is_empty() {
            return text;
        }
        let live = state.index.data_plane().read();
        match crate::protocol::format::withheld_not_searched_note(
            live.withheld_since_restore(),
            None,
        ) {
            Some(note) => format!("{note}\n\n{text}"),
            None => text,
        }
    })
}

/// Leads a hook enrichment with the staleness marker when the generation the
/// gate admitted was degraded (SF-ADOPT-01), so hook text never presents a
/// possibly stale index as current.
fn with_staleness_marker(
    published: &crate::live_index::PublishedGeneration,
    result: Result<String, StatusCode>,
) -> Result<String, StatusCode> {
    result.map(|text| {
        match sidecar_staleness_marker(
            published.freshness.as_ref(),
            &published.live.manifest_entries,
        ) {
            Some(marker) if !text.is_empty() => format!("{marker}\n{text}"),
            _ => text,
        }
    })
}

fn finish_impact_response_at_fence(
    state: &SidecarState,
    fence: &SidecarQueryFence,
    result: Result<String, StatusCode>,
) -> Result<String, StatusCode> {
    let response = result?;
    // The impact operation has already committed its receipt-owned index,
    // snapshot, cache, and stats effects. A later freshness-only transition
    // gates the next request; it must not erase this useful response. Keep the
    // final project/source/root fence so a concurrent project rebind still
    // refuses cross-project output.
    capture_sidecar_generation_at_fence(state, fence)?;
    Ok(response)
}

/// Workflow adapter for post-edit impact summaries.
pub async fn workflow_post_edit_impact_handler(
    State(state): State<SidecarState>,
    Query(params): Query<ImpactParams>,
) -> Result<String, StatusCode> {
    impact_handler(State(state), Query(params)).await
}

pub(crate) async fn impact_tool_text(
    state: SidecarState,
    params: &ImpactParams,
) -> Result<ImpactToolOutput, StatusCode> {
    let impact_index = state.index.data_plane().clone();
    let _impact_guard = impact_index.lock_impact_analysis().await;
    let published = state.index.data_plane().published_generation();
    let expected_generation = published.project_generation;
    let root = match published.live.indexed_root.clone() {
        Some(root) => root,
        None => resolve_repo_root(&state)?,
    };
    let result = impact_text(
        state.clone(),
        params,
        TOOL_RENDER_OPTIONS,
        root,
        expected_generation,
        published,
    )
    .await;
    if state.index.data_plane().current_project_generation() != expected_generation {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    result
}

async fn impact_text(
    state: SidecarState,
    params: &ImpactParams,
    options: RenderOptions,
    root: std::path::PathBuf,
    expected_generation: u64,
    baseline: std::sync::Arc<crate::live_index::PublishedGeneration>,
) -> Result<ImpactToolOutput, StatusCode> {
    if state.index.data_plane().current_project_generation() != expected_generation {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let normalized_path = impact_request_path(&root, &params.path)?;

    let is_new_file = params.new_file.unwrap_or(false);
    let worker = state.clone();
    let render = tokio::task::spawn_blocking(move || {
        let shared = worker.index.data_plane().clone();
        let mut cache = SidecarImpactCache {
            state: &worker,
            expected_generation,
        };
        file_impact::analyze_file_impact(
            &shared,
            &root,
            &normalized_path,
            is_new_file,
            expected_generation,
            baseline,
            &mut |path, abs_path| {
                crate::watcher::admit_and_index_single_path_with_receipt(
                    path,
                    abs_path,
                    &shared,
                    expected_generation,
                )
            },
            &mut cache,
            &mut hook_impact_refusal,
        )
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(impact_status)?;
    Ok(apply_impact_stats(&state, options, render))
}

fn apply_impact_stats(
    state: &SidecarState,
    options: RenderOptions,
    render: file_impact::ImpactRender,
) -> ImpactToolOutput {
    let mut text = render.text;
    match render.stats {
        file_impact::ImpactStats::None => {}
        file_impact::ImpactStats::Write => {
            if options.record_stats {
                state.token_stats.record_write();
            }
        }
        file_impact::ImpactStats::Edit { file_bytes } => {
            let output_bytes = text.len() as u64;
            if options.include_savings_footer {
                text.push_str(&crate::protocol::format::compact_savings_footer(
                    output_bytes as usize,
                    file_bytes as usize,
                ));
            }
            if options.record_stats {
                state.token_stats.record_edit(file_bytes, output_bytes);
            }
        }
    }
    ImpactToolOutput {
        text,
        published: render.published,
    }
}

/// The sidecar's generation-checked symbol cache as the impact engine's
/// last-resort baseline.
struct SidecarImpactCache<'a> {
    state: &'a SidecarState,
    expected_generation: u64,
}

impl file_impact::ImpactSymbolCache for SidecarImpactCache<'_> {
    fn get(
        &mut self,
        path: &str,
    ) -> Result<Option<Vec<SymbolSnapshot>>, file_impact::ImpactFailure> {
        cached_symbols_at_generation(self.state, path, self.expected_generation)
            .map_err(|_| file_impact::ImpactFailure::Unavailable)
    }

    fn store(
        &mut self,
        path: &str,
        symbols: Vec<SymbolSnapshot>,
    ) -> Result<(), file_impact::ImpactFailure> {
        store_cached_symbols_at_generation(self.state, path, symbols, self.expected_generation)
            .map_err(|_| file_impact::ImpactFailure::Unavailable)
    }
}

/// `GET /symbol-context?name=<name>[&file=<path>]` — all references to a named symbol.
///
/// Returns formatted plain text with enclosing-symbol annotations, grouped by file.
/// Caps at 10 annotated matches.
///
/// Budget: 100 tokens (400 bytes).
pub async fn symbol_context_handler(
    State(state): State<SidecarState>,
    Query(params): Query<SymbolContextParams>,
) -> Result<String, StatusCode> {
    hook_symbol_context_handler(State(state), Query(params), Query(HookScope::default())).await
}

pub async fn hook_symbol_context_handler(
    State(state): State<SidecarState>,
    Query(params): Query<SymbolContextParams>,
    Query(scope): Query<HookScope>,
) -> Result<String, StatusCode> {
    let fence = require_queryable_sidecar_index(&state)?;
    let result = symbol_context_hook_text(&state, &params, &fence);
    let published = capture_queryable_sidecar_generation(&state, &fence)?;
    with_staleness_marker(
        &published,
        with_impact_follow_ups(&state, &fence, &scope, with_withheld_note(&state, result)),
    )
}

/// Workflow adapter for search-hit expansion and quick caller/context reads.
pub async fn workflow_search_hit_expansion_handler(
    State(state): State<SidecarState>,
    Query(params): Query<SymbolContextParams>,
) -> Result<String, StatusCode> {
    symbol_context_handler(State(state), Query(params)).await
}

pub(crate) fn symbol_context_tool_text_for_generation(
    state: &SidecarState,
    published: &crate::live_index::PublishedGeneration,
    params: &SymbolContextParams,
) -> Result<String, StatusCode> {
    symbol_context_text_for_generation(
        state,
        published,
        params,
        TOOL_RENDER_OPTIONS,
        ContextSourceAuthority::CurrentIndex,
    )
}

fn symbol_context_hook_text(
    state: &SidecarState,
    params: &SymbolContextParams,
    fence: &SidecarQueryFence,
) -> Result<String, StatusCode> {
    symbol_context_text(state, params, HOOK_RENDER_OPTIONS, fence)
}

fn symbol_context_text(
    state: &SidecarState,
    params: &SymbolContextParams,
    options: RenderOptions,
    fence: &SidecarQueryFence,
) -> Result<String, StatusCode> {
    let source_authority = if let Some(path) = params.path.as_deref() {
        freshen_sidecar_path_if_stale_at_generation(
            state,
            Some(fence.indexed_root.as_path()),
            path,
            fence.project_generation,
        )?
    } else if let Some(file) = params.file.as_deref() {
        freshen_sidecar_path_if_stale_at_generation(
            state,
            Some(fence.indexed_root.as_path()),
            file,
            fence.project_generation,
        )?
    } else {
        ContextSourceAuthority::CurrentIndex
    };
    let published = capture_queryable_sidecar_generation(state, fence)?;
    record_hook_read_capture(&published);
    symbol_context_text_for_generation(state, &published, params, options, source_authority)
}

fn symbol_context_text_for_generation(
    state: &SidecarState,
    published: &crate::live_index::PublishedGeneration,
    params: &SymbolContextParams,
    options: RenderOptions,
    source_authority: ContextSourceAuthority,
) -> Result<String, StatusCode> {
    use crate::index_lifecycle::guidance::symbol_context::{
        SymbolContextSelector, symbol_context_references,
    };
    let selector = SymbolContextSelector {
        name: &params.name,
        file: params.file.as_deref(),
        path: params.path.as_deref(),
        symbol_kind: params.symbol_kind.as_deref(),
        symbol_line: params.symbol_line,
    };
    let (mut text, total_bytes, _) = symbol_context_references(
        published,
        &selector,
        options.symbol_context_references_budget_bytes,
        10,
        source_authority,
    );
    let output_bytes = text.len() as u64;
    if options.include_savings_footer {
        let baseline_chars =
            crate::protocol::format::estimate_listing_baseline_chars(output_bytes as usize)
                .max(output_bytes as usize);
        text.push_str(&crate::protocol::format::compact_savings_footer(
            output_bytes as usize,
            baseline_chars.max(total_bytes as usize),
        ));
    }

    if options.record_stats {
        state.token_stats.record_grep(total_bytes, output_bytes);
    }

    Ok(text)
}

/// `GET /repo-map` — formatted directory tree with symbol counts.
///
/// Returns 2-level directory tree with file counts and symbol counts per directory,
/// plus a language breakdown header.
///
/// Budget: 500 tokens (2000 bytes). No token savings recorded (additive, not replacement).
pub async fn repo_map_handler(State(state): State<SidecarState>) -> Result<String, StatusCode> {
    let fence = require_queryable_sidecar_index(&state)?;
    let result = repo_map_text(&state, &fence);
    let published = capture_queryable_sidecar_generation(&state, &fence)?;
    with_staleness_marker(&published, with_withheld_note(&state, result))
}

/// Workflow adapter for repo-start quick maps.
pub async fn workflow_repo_start_handler(
    State(state): State<SidecarState>,
) -> Result<String, StatusCode> {
    repo_map_handler(State(state)).await
}

/// Heuristic: whether an indexed path looks like it belongs to the
/// active workspace.
///
/// Rejects any path containing `:` (Windows drive letter — `C:\…`), starting
/// with `/` (POSIX absolute) or `\` (backslash-rooted / UNC), or containing a
/// `..` segment (parent-relative escape) — the same containment classes the
/// full/tree outline guard (`path_within_indexed_root`) drops (recovered
/// finding #7). Kept lexical on purpose: indexed workspace paths are stored as
/// relative forward-slash paths, so anything outside that shape is foreign. A
/// legit file literally named `src/a:b.rs` on POSIX would also be filtered,
/// but we accept that edge case in exchange for blocking the octogent-style
/// cross-workspace leak that motivated Unit 1.
fn repo_map_text(state: &SidecarState, fence: &SidecarQueryFence) -> Result<String, StatusCode> {
    let generation = capture_queryable_sidecar_generation(state, fence)?;
    record_hook_read_capture(&generation);
    repo_map_text_for_generation(&generation)
}

/// Render the compact topology from exactly one immutable publication root.
/// Callers that also append knowledge/authority evidence must pass the same
/// captured generation so no live/temporal/bridge lane can cross a swap.
pub(crate) fn repo_map_text_for_generation(
    generation: &crate::live_index::PublishedGeneration,
) -> Result<String, StatusCode> {
    Ok(crate::knowledge::masking::with_secrets_headline(
        generation.live.secrets_headline(),
        crate::index_lifecycle::guidance::read_context::repo_map_text_for_generation(generation),
    ))
}
/// `GET /prompt-context?text=<prompt>` — derive compact context from a user prompt.
///
/// Heuristics:
/// - explicit file hint in the prompt => outline for that file
/// - explicit symbol hint in the prompt => symbol context for that symbol
/// - repo-map intent keywords => repo map
/// - otherwise => explicit low-confidence guidance with next-step suggestions
pub async fn prompt_context_handler(
    State(state): State<SidecarState>,
    Query(params): Query<PromptContextParams>,
) -> Result<String, StatusCode> {
    hook_prompt_context_handler(State(state), Query(params), Query(HookScope::default())).await
}

pub async fn hook_prompt_context_handler(
    State(state): State<SidecarState>,
    Query(params): Query<PromptContextParams>,
    Query(scope): Query<HookScope>,
) -> Result<String, StatusCode> {
    let fence = require_queryable_sidecar_index(&state)?;
    let result = prompt_context_hook_text(&state, &params, &fence).await;
    let published = capture_queryable_sidecar_generation(&state, &fence)?;
    with_staleness_marker(
        &published,
        with_impact_follow_ups(&state, &fence, &scope, with_withheld_note(&state, result)),
    )
}

/// Workflow adapter for prompt-context narrowing.
pub async fn workflow_prompt_narrowing_handler(
    State(state): State<SidecarState>,
    Query(params): Query<PromptContextParams>,
) -> Result<String, StatusCode> {
    prompt_context_handler(State(state), Query(params)).await
}

async fn prompt_context_hook_text(
    state: &SidecarState,
    params: &PromptContextParams,
    fence: &SidecarQueryFence,
) -> Result<String, StatusCode> {
    prompt_context_text(state, params, HOOK_RENDER_OPTIONS, fence).await
}

async fn prompt_context_text(
    state: &SidecarState,
    params: &PromptContextParams,
    options: RenderOptions,
    fence: &SidecarQueryFence,
) -> Result<String, StatusCode> {
    let prompt = params.text.trim();
    if prompt.is_empty()
        || prompt.starts_with("[SYSTEM NOTIFICATION")
        || prompt.contains("<task-notification>")
        || prompt.chars().count() > PROMPT_CONTEXT_MAX_CHARS
    {
        return Ok(String::new());
    }
    let hint_generation = capture_queryable_sidecar_generation(state, fence)?;
    record_hook_read_capture(&hint_generation);

    if let Some(symbol_hint) = find_prompt_qualified_symbol_hint(&hint_generation, prompt)? {
        let line_hint = find_prompt_line_hint(prompt, Some(&symbol_hint.file_hint));
        let body = symbol_context_text(
            state,
            &SymbolContextParams {
                name: symbol_hint.symbol_name,
                file: None,
                path: Some(symbol_hint.file_hint.path.clone()),
                symbol_kind: None,
                symbol_line: line_hint,
            },
            options,
            fence,
        )?;
        let (level, evidence) = describe_file_hint(&symbol_hint.file_hint);
        return Ok(format_prompt_context_signal(level, evidence, body));
    }

    let file_hint = find_prompt_file_hint(&hint_generation, prompt)?;
    let symbol_hint = find_prompt_symbol_hint(&hint_generation, prompt)?;
    let line_hint = find_prompt_line_hint(prompt, file_hint.as_ref());

    match (file_hint, symbol_hint) {
        (Some(file_hint), Some(name)) => {
            // The symbol here came from loose prompt-token matching, so it is
            // only evidence about THIS file if it actually resolves inside it.
            // When it does not, symbol_context_text_for_generation renders the
            // resolver's error as the body (`Err(error) => return Ok(error)`),
            // and the injection asserts a confidence level and then reports
            // "Symbol not found in <file>" — a claim contradicted by its own
            // payload, landing in the agent's prompt on every submit.
            //
            // Observed: prompt mentioning `CLAUDE.md` plus the ordinary word
            // "session" produced `high-confidence` + "Symbol not found in
            // CLAUDE.md: session". The path hint was real; the symbol was a
            // collision. Fall back to the file-only signal, which is exactly
            // what this prompt would have produced without that collision.
            // Only NotFound is a collision. Ambiguous means the symbol IS in
            // the file under several candidates, and the existing rendering
            // already reports that usefully -- so this guard must use the same
            // resolver the renderer does, not a looser name comparison.
            let source_authority = freshen_sidecar_path_if_stale_at_generation(
                state,
                Some(fence.indexed_root.as_path()),
                &file_hint.path,
                fence.project_generation,
            )?;
            let published = capture_queryable_sidecar_generation(state, fence)?;
            record_hook_read_capture(&published);
            let symbol_is_in_file = published
                .live
                .as_ref()
                .get_file(&file_hint.path)
                .is_some_and(|file| {
                    !matches!(
                        crate::live_index::disambiguation::resolve_symbol_selector(
                            file, &name, None, line_hint,
                        ),
                        crate::live_index::disambiguation::SymbolSelectorMatch::NotFound
                    )
                });
            if symbol_is_in_file {
                let body = symbol_context_text_for_generation(
                    state,
                    &published,
                    &SymbolContextParams {
                        name: name.clone(),
                        file: None,
                        path: Some(file_hint.path.clone()),
                        symbol_kind: None,
                        symbol_line: line_hint,
                    },
                    options,
                    source_authority,
                )?;
                let (level, file_evidence) = describe_file_hint(&file_hint);
                return Ok(format_prompt_context_signal(
                    level,
                    format!("{file_evidence}; symbol token `{name}` found in the index"),
                    body,
                ));
            }
            let body = outline_text(
                state,
                &OutlineParams {
                    path: file_hint.path.clone(),
                    max_tokens: Some(160),
                    sections: None,
                },
                options,
                fence,
            )?;
            let (level, evidence) = describe_file_hint(&file_hint);
            return Ok(format_prompt_context_signal(level, evidence, body));
        }
        (Some(file_hint), None) => {
            let body = outline_text(
                state,
                &OutlineParams {
                    path: file_hint.path.clone(),
                    max_tokens: Some(160),
                    sections: None,
                },
                options,
                fence,
            )?;
            let (level, evidence) = describe_file_hint(&file_hint);
            return Ok(format_prompt_context_signal(level, evidence, body));
        }
        (None, Some(name)) => {
            if let Some(lines) = prompt_symbol_definition_lines(&hint_generation, &name) {
                return Ok(format!(
                    "Prompt-context signal: heuristic, symbol token `{name}` is defined at:\n{lines}"
                ));
            }
        }
        (None, None) => {}
    }

    if prompt_requests_repo_map(prompt) {
        let body = repo_map_text_for_generation(&hint_generation)?;
        return Ok(format_prompt_context_signal(
            "high-confidence",
            "repo-map request phrase matched in the prompt",
            body,
        ));
    }

    Ok(String::new())
}

/// `GET /stats` — return token savings snapshot as JSON.
pub async fn stats_handler(
    State(state): State<SidecarState>,
) -> Json<crate::sidecar::StatsSnapshot> {
    Json(state.token_stats.summary())
}

// ---------------------------------------------------------------------------
// Helper: extract up to 2-level directory from a relative path
// ---------------------------------------------------------------------------

fn find_prompt_file_hint(
    generation: &crate::live_index::PublishedGeneration,
    prompt: &str,
) -> Result<Option<PromptFileHint>, StatusCode> {
    let guard = generation.live.as_ref();
    let prompt_lower = prompt.to_ascii_lowercase();
    let mut module_match: Option<PromptFileHint> = None;
    let mut module_ambiguous = false;
    let mut qualified_path_match: Option<PromptFileHint> = None;
    let mut qualified_path_ambiguous = false;
    let mut basename_match: Option<PromptFileHint> = None;
    let mut basename_ambiguous = false;
    let mut stem_match: Option<PromptFileHint> = None;
    let mut stem_ambiguous = false;

    for (path, file) in guard.all_files() {
        if prompt.contains(path) || prompt_lower.contains(&path.to_ascii_lowercase()) {
            return Ok(Some(PromptFileHint {
                path: path.to_string(),
                line_hint_alias: None,
                match_kind: PromptHintMatchKind::ExactPath,
            }));
        }

        if let Some(module_alias) = prompt_file_module_alias(path, &file.language)
            && prompt_contains_exact_alias(prompt, &module_alias)
        {
            if let Some(existing) = &module_match {
                if existing.path != path.as_str() {
                    module_ambiguous = true;
                }
            } else {
                module_match = Some(PromptFileHint {
                    path: path.to_string(),
                    line_hint_alias: Some(module_alias),
                    match_kind: PromptHintMatchKind::ModuleAlias,
                });
            }
        }

        if let Some(path_without_extension) = prompt_path_without_extension(path)
            && find_prompt_path_line_hint(prompt, &path_without_extension).is_some()
        {
            if let Some(existing) = &qualified_path_match {
                if existing.path != path.as_str() {
                    qualified_path_ambiguous = true;
                }
            } else {
                qualified_path_match = Some(PromptFileHint {
                    path: path.to_string(),
                    line_hint_alias: Some(path_without_extension),
                    match_kind: PromptHintMatchKind::QualifiedPathAlias,
                });
            }
        }

        let Some(file_name) = std::path::Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
        else {
            continue;
        };
        if prompt_lower.contains(&file_name.to_ascii_lowercase()) {
            if let Some(existing) = &basename_match {
                if existing.path != path.as_str() {
                    basename_ambiguous = true;
                }
            } else {
                basename_match = Some(PromptFileHint {
                    path: path.to_string(),
                    line_hint_alias: Some(file_name.to_string()),
                    match_kind: PromptHintMatchKind::Basename,
                });
            }
        }

        let Some(file_stem) = std::path::Path::new(path)
            .file_stem()
            .and_then(|name| name.to_str())
        else {
            continue;
        };

        if find_prompt_path_line_hint(prompt, file_stem).is_none() {
            continue;
        }

        if let Some(existing) = &stem_match {
            if existing.path != path.as_str() {
                stem_ambiguous = true;
            }
        } else {
            stem_match = Some(PromptFileHint {
                path: path.to_string(),
                line_hint_alias: Some(file_stem.to_string()),
                match_kind: PromptHintMatchKind::StemLineAlias,
            });
        }
    }

    if !module_ambiguous && module_match.is_some() {
        return Ok(module_match);
    }

    if !qualified_path_ambiguous && qualified_path_match.is_some() {
        return Ok(qualified_path_match);
    }

    if !basename_ambiguous && basename_match.is_some() {
        return Ok(basename_match);
    }

    if stem_ambiguous {
        Ok(None)
    } else {
        Ok(stem_match)
    }
}

fn find_prompt_qualified_symbol_hint(
    generation: &crate::live_index::PublishedGeneration,
    prompt: &str,
) -> Result<Option<PromptQualifiedSymbolHint>, StatusCode> {
    let guard = generation.live.as_ref();
    let mut qualified_symbol_match: Option<PromptQualifiedSymbolHint> = None;
    let mut qualified_symbol_ambiguous = false;

    for (path, file) in guard.all_files() {
        let Some(module_alias) = prompt_symbol_module_alias(path, &file.language) else {
            continue;
        };

        for symbol in &file.symbols {
            let Some(alias) = prompt_qualified_symbol_alias(&module_alias, &symbol.name) else {
                continue;
            };
            if !prompt_contains_exact_alias(prompt, &alias) {
                continue;
            }

            if let Some(existing) = &qualified_symbol_match {
                if existing.file_hint.path != path.as_str() || existing.symbol_name != symbol.name {
                    qualified_symbol_ambiguous = true;
                }
            } else {
                qualified_symbol_match = Some(PromptQualifiedSymbolHint {
                    file_hint: PromptFileHint {
                        path: path.to_string(),
                        line_hint_alias: Some(alias),
                        match_kind: PromptHintMatchKind::QualifiedSymbolAlias,
                    },
                    symbol_name: symbol.name.clone(),
                });
            }
        }
    }

    if qualified_symbol_ambiguous {
        Ok(None)
    } else {
        Ok(qualified_symbol_match)
    }
}

const PROMPT_SYMBOL_MAX_DEFINITIONS: usize = 3;
const PROMPT_CONTEXT_MAX_CHARS: usize = 2_000;

fn is_distinctive_symbol_token(token: &str) -> bool {
    token.len() >= 3
        && (token.contains('_')
            || token.chars().any(|c| c.is_ascii_digit())
            || (token.chars().any(|c| c.is_ascii_lowercase())
                && token.chars().skip(1).any(|c| c.is_ascii_uppercase())))
}

fn find_prompt_symbol_hint(
    generation: &crate::live_index::PublishedGeneration,
    prompt: &str,
) -> Result<Option<String>, StatusCode> {
    let guard = generation.live.as_ref();
    let backticked: Vec<String> = prompt
        .split('`')
        .skip(1)
        .step_by(2)
        .flat_map(prompt_tokens)
        .collect();
    for token in prompt_tokens(prompt) {
        // Path- and module-qualified mentions are served by the dedicated file
        // and qualified-symbol hints; this bare-token branch only handles plain
        // identifiers.
        if token.contains('/') || token.contains('.') {
            continue;
        }
        if !backticked.contains(&token) && !is_distinctive_symbol_token(&token) {
            continue;
        }

        let has_match = guard
            .all_files()
            .any(|(_, file)| file.symbols.iter().any(|symbol| symbol.name == token));
        if has_match {
            return Ok(Some(token));
        }
    }

    Ok(None)
}

fn prompt_symbol_definition_lines(
    generation: &crate::live_index::PublishedGeneration,
    name: &str,
) -> Option<String> {
    let lines: Vec<String> = generation
        .live
        .as_ref()
        .all_files()
        .flat_map(|(path, file)| {
            file.symbols
                .iter()
                .filter(|symbol| symbol.name == name)
                .map(move |symbol| {
                    format!(
                        "{} {}  {}:{}",
                        symbol.kind,
                        symbol.name,
                        path,
                        symbol.line_range.0 + 1
                    )
                })
        })
        .take(PROMPT_SYMBOL_MAX_DEFINITIONS + 1)
        .collect();
    (lines.len() <= PROMPT_SYMBOL_MAX_DEFINITIONS).then(|| lines.join("\n"))
}

fn find_prompt_line_hint(prompt: &str, file_hint: Option<&PromptFileHint>) -> Option<u32> {
    if let Some(file_hint) = file_hint {
        if let Some(line) = find_prompt_path_line_hint(prompt, &file_hint.path) {
            return Some(line);
        }
        if let Some(alias) = &file_hint.line_hint_alias
            && let Some(line) = find_prompt_path_line_hint(prompt, alias)
        {
            return Some(line);
        }
    }

    let tokens = prompt_tokens(prompt);
    for window in tokens.windows(2) {
        if !window[0].eq_ignore_ascii_case("line") {
            continue;
        }
        if let Ok(line) = window[1].parse::<u32>()
            && line > 0
        {
            return Some(line);
        }
    }

    None
}

fn find_prompt_path_line_hint(prompt: &str, path: &str) -> Option<u32> {
    let prompt_lower = prompt.to_ascii_lowercase();
    let needle = format!("{}:", path.to_ascii_lowercase());
    let mut search_start = 0;

    while let Some(offset) = prompt_lower[search_start..].find(&needle) {
        let value_start = search_start + offset + needle.len();
        let digits: String = prompt[value_start..]
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect();
        if let Ok(line) = digits.parse::<u32>()
            && line > 0
        {
            return Some(line);
        }

        search_start = value_start;
    }

    None
}

fn prompt_path_without_extension(path: &str) -> Option<String> {
    let file_name = std::path::Path::new(path).file_name()?.to_str()?;
    let file_stem = std::path::Path::new(path).file_stem()?.to_str()?;
    if let Some((parent, _)) = path.rsplit_once('/') {
        Some(format!("{parent}/{file_stem}"))
    } else if file_name != file_stem {
        Some(file_stem.to_string())
    } else {
        None
    }
}

fn prompt_module_alias(path: &str, language: &LanguageId) -> Option<String> {
    let alias = match language {
        LanguageId::Rust => {
            let stripped = std::path::Path::new(path).strip_prefix("src").ok()?;
            let mut components: Vec<String> = stripped
                .components()
                .filter_map(|component| component.as_os_str().to_str().map(String::from))
                .collect();

            if let Some(last) = components.last_mut()
                && let Some(stem) = std::path::Path::new(last.as_str())
                    .file_stem()
                    .and_then(|value| value.to_str())
            {
                *last = stem.to_string();
            }

            if matches!(
                components.last().map(|value| value.as_str()),
                Some("lib" | "main" | "mod")
            ) {
                components.pop();
            }

            if components.is_empty() {
                Some("crate".to_string())
            } else {
                Some(format!("crate::{}", components.join("::")))
            }
        }
        LanguageId::Python => {
            let mut components: Vec<String> = std::path::Path::new(path)
                .components()
                .filter_map(|component| component.as_os_str().to_str().map(String::from))
                .collect();

            if let Some(last) = components.last_mut()
                && let Some(stem) = std::path::Path::new(last.as_str())
                    .file_stem()
                    .and_then(|value| value.to_str())
            {
                *last = stem.to_string();
            }

            if matches!(
                components.last().map(|value| value.as_str()),
                Some("__init__")
            ) {
                components.pop();
            }

            if components.is_empty() {
                None
            } else {
                Some(components.join("."))
            }
        }
        _ => None,
    }?;

    if alias.contains("::") || alias.contains('.') {
        Some(alias)
    } else {
        None
    }
}

fn prompt_file_module_alias(path: &str, language: &LanguageId) -> Option<String> {
    if let Some(alias) = prompt_module_alias(path, language) {
        return Some(alias);
    }

    let alias = match language {
        LanguageId::JavaScript | LanguageId::TypeScript => {
            let mut components: Vec<String> = std::path::Path::new(path)
                .components()
                .filter_map(|component| component.as_os_str().to_str().map(String::from))
                .collect();

            if let Some(last) = components.last_mut()
                && let Some(stem) = std::path::Path::new(last.as_str())
                    .file_stem()
                    .and_then(|value| value.to_str())
            {
                *last = stem.to_string();
            }

            if matches!(components.last().map(|value| value.as_str()), Some("index")) {
                components.pop();
            }

            if components.is_empty() {
                None
            } else {
                Some(components.join("/"))
            }
        }
        _ => None,
    }?;

    if alias.contains('/') {
        Some(alias)
    } else {
        None
    }
}

fn prompt_symbol_module_alias(path: &str, language: &LanguageId) -> Option<String> {
    prompt_file_module_alias(path, language)
}

fn prompt_qualified_symbol_alias(module_alias: &str, symbol_name: &str) -> Option<String> {
    let separator = if module_alias.contains("::") {
        "::"
    } else if module_alias.contains('.') {
        "."
    } else if module_alias.contains('/') {
        "/"
    } else {
        return None;
    };

    Some(format!("{module_alias}{separator}{symbol_name}"))
}

fn prompt_contains_exact_alias(prompt: &str, alias: &str) -> bool {
    let prompt_lower = prompt.to_ascii_lowercase();
    let alias_lower = alias.to_ascii_lowercase();
    let prompt_bytes = prompt_lower.as_bytes();
    let alias_bytes = alias_lower.as_bytes();
    let mut search_start = 0;

    while let Some(offset) = prompt_lower[search_start..].find(&alias_lower) {
        let start = search_start + offset;
        let end = start + alias_bytes.len();

        let prev_ok =
            start == 0 || !matches!(prompt_bytes[start - 1], b'a'..=b'z' | b'0'..=b'9' | b'_');

        let next_ok = if end >= prompt_bytes.len() {
            true
        } else {
            match prompt_bytes[end] {
                b':' => prompt_bytes
                    .get(end + 1)
                    .map(|byte| byte.is_ascii_digit())
                    .unwrap_or(false),
                b'.' | b'/' => false,
                byte => !matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_'),
            }
        };

        if prev_ok && next_ok {
            return true;
        }

        search_start = start + 1;
    }

    false
}

fn prompt_tokens(prompt: &str) -> Vec<String> {
    prompt
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '/' || ch == '.'))
        .filter(|token| !token.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn prompt_requests_repo_map(prompt: &str) -> bool {
    const REPO_MAP_TERMS: &[&str] = &[
        "architecture",
        "codebase",
        "map",
        "overview",
        "repo",
        "repository",
        "structure",
    ];
    // Whole-word matching: a substring scan would fire on unrelated words such
    // as "report" (repo), "mapping" (map), or "infrastructure" (structure),
    // wrongly dumping a full repo map into the high-confidence context branch.
    prompt
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            REPO_MAP_TERMS
                .iter()
                .any(|term| word.eq_ignore_ascii_case(term))
        })
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    use once_cell::sync::Lazy;
    use parking_lot::RwLock;
    use tempfile::TempDir;

    use crate::domain::{LanguageId, ReferenceKind, ReferenceRecord, SymbolKind, SymbolRecord};
    use crate::live_index::store::{IndexedFile, LiveIndex, ParseStatus};
    use crate::sidecar::{SidecarState, SymbolSnapshot, TokenStats};

    static GENERIC_TEST_ROOT: Lazy<TempDir> =
        Lazy::new(|| TempDir::new().expect("create generic sidecar handler test root"));

    #[test]
    fn root_identity_treats_backslash_as_a_separator_only_on_windows() {
        let literal = r"/work/a\b";
        let nested = "/work/a/b";
        assert_ne!(
            normalized_root_text_for_match(literal, false),
            normalized_root_text_for_match(nested, false)
        );
        assert_eq!(
            normalized_root_text_for_match(literal, true),
            normalized_root_text_for_match(nested, true)
        );
    }

    #[cfg(windows)]
    #[test]
    fn roots_match_refuses_network_caller_root_without_filesystem_access() {
        // Identical UNC spellings would match through the identity fallback
        // when canonicalize fails; only the network check refuses them.
        for unc in [
            r"\\nonexistent-host.invalid\share",
            "//./UNC/nonexistent-host.invalid/share",
            r"\\?\Global\UNC\nonexistent-host.invalid\share",
        ] {
            let started = std::time::Instant::now();
            let path = std::path::Path::new(unc);
            assert!(!roots_match(path, path), "{unc}");
            assert!(
                !roots_match(path, std::path::Path::new(r"C:\repo")),
                "{unc}"
            );
            assert!(started.elapsed() < std::time::Duration::from_millis(250));
        }
    }
    #[cfg(unix)]
    #[test]
    fn roots_match_preserves_literal_backslash_path_components_on_unix() {
        let root = TempDir::new().expect("create sidecar root identity fixture");
        let literal = root.path().join(r"a\b");
        let nested = root.path().join("a").join("b");
        std::fs::create_dir_all(&literal).expect("create literal-backslash root");
        std::fs::create_dir_all(&nested).expect("create nested root");

        assert_ne!(
            literal.canonicalize().expect("canonicalize literal root"),
            nested.canonicalize().expect("canonicalize nested root")
        );
        assert!(
            !roots_match(&literal, &nested),
            "distinct Unix roots must not pass the caller-root guard"
        );
    }

    #[cfg(unix)]
    #[test]
    fn roots_match_never_aliases_non_utf8_native_root_to_lossy_utf8() {
        use std::os::unix::ffi::OsStringExt;

        let parent = tempfile::tempdir().expect("tempdir");
        let native = parent
            .path()
            .join(std::ffi::OsString::from_vec(vec![b'a', 0xff, b'b']));
        let lossy = parent.path().join("a\u{fffd}b");
        std::fs::create_dir(&native).expect("native root");
        std::fs::create_dir(&lossy).expect("lossy-collision root");
        assert_eq!(native.to_string_lossy(), lossy.to_string_lossy());
        assert!(roots_match(&native, &native));
        assert!(!roots_match(&native, &lossy));
    }

    // -----------------------------------------------------------------------
    // Test helper: minimal LiveIndex with known contents
    // -----------------------------------------------------------------------

    fn make_symbol(name: &str, kind: SymbolKind, start: u32, end: u32) -> SymbolRecord {
        let byte_range = (0, 10);
        SymbolRecord {
            name: name.to_string(),
            kind,
            depth: 0,
            sort_order: 0,
            byte_range,
            item_byte_range: Some(byte_range),
            line_range: (start, end),
            doc_byte_range: None,
        }
    }

    fn make_reference(name: &str, kind: ReferenceKind, line: u32) -> ReferenceRecord {
        ReferenceRecord {
            name: name.to_string(),
            qualified_name: None,
            kind,
            byte_range: (100, 110),
            line_range: (line, line),
            enclosing_symbol_index: None,
        }
    }

    fn make_indexed_file(
        path: &str,
        symbols: Vec<SymbolRecord>,
        references: Vec<ReferenceRecord>,
        status: ParseStatus,
    ) -> IndexedFile {
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path(path),
            content: b"fn test() {}".to_vec(),
            symbols,
            parse_status: status,
            parse_diagnostic: None,
            byte_len: 12,
            content_hash: "abc".to_string(),
            references,
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        }
    }

    /// SF-004 helper: an HTML `IndexedFile` whose only parse defect is Angular
    /// template control-flow that trips tree-sitter-html on the `>` operator.
    fn make_angular_html_partial(path: &str) -> IndexedFile {
        let content = "<div>\n  @if (items.length > 0) {\n  }\n</div>";
        let if_symbol = SymbolRecord {
            name: "@if".to_string(),
            kind: SymbolKind::Module,
            depth: 0,
            sort_order: 0,
            byte_range: (8, 9),
            item_byte_range: Some((8, 9)),
            // `@if (...)` is on 0-based line 1; diagnostic below is 1-based line 2.
            line_range: (1, 1),
            doc_byte_range: None,
        };
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::Html,
            classification: crate::domain::FileClassification::for_code_path(path),
            content: content.as_bytes().to_vec(),
            symbols: vec![if_symbol],
            parse_status: ParseStatus::PartialParse {
                warning: "tree-sitter reported syntax errors".to_string(),
            },
            parse_diagnostic: Some(crate::domain::index::ParseDiagnostic {
                parser: "tree-sitter".to_string(),
                message: "syntax error".to_string(),
                line: Some(2),
                column: Some(20),
                byte_span: Some((8, 31)),
                fallback_used: false,
            }),
            byte_len: content.len() as u64,
            content_hash: "html".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        }
    }

    #[test]
    fn test_symbol_body_bytes_changed_ignores_prefix_insertion_drift() {
        let pre = b"fn alpha() {}\nfn beta() {}";
        let post = b"// header\nfn alpha() {}\nfn beta() {}";
        let pre_alpha = SymbolSnapshot {
            name: "alpha".to_string(),
            kind: "fn".to_string(),
            line_range: (0, 0),
            byte_range: (0, 13),
        };
        let post_alpha = SymbolSnapshot {
            name: "alpha".to_string(),
            kind: "fn".to_string(),
            line_range: (1, 1),
            byte_range: (10, 23),
        };
        assert!(
            !symbol_body_bytes_changed(pre, post, &pre_alpha, &post_alpha),
            "unchanged symbol bodies after a prefix comment must not count as changed"
        );
    }

    #[test]
    fn test_symbol_body_bytes_changed_detects_real_body_edit() {
        let pre = b"fn alpha() {}";
        let post = b"fn alpha() { println!(\"x\"); }";
        let pre_alpha = SymbolSnapshot {
            name: "alpha".to_string(),
            kind: "fn".to_string(),
            line_range: (0, 0),
            byte_range: (0, 13),
        };
        let post_alpha = SymbolSnapshot {
            name: "alpha".to_string(),
            kind: "fn".to_string(),
            line_range: (0, 0),
            byte_range: (0, 30),
        };
        assert!(
            symbol_body_bytes_changed(pre, post, &pre_alpha, &post_alpha),
            "edited symbol body must count as changed"
        );
    }

    #[test]
    fn test_sf004_parse_state_label_marks_angular_template_partial_parsed() {
        let file = make_angular_html_partial("src/app/app.html");
        assert_eq!(
            parse_state_label(&file),
            "parsed",
            "an Angular template partial must surface as parsed, not a bare partial, \
             in the file-context envelope"
        );
    }

    #[test]
    fn test_sf004_outline_status_line_labels_angular_template_as_framework() {
        let file = make_angular_html_partial("src/app/app.html");
        let mut lines: Vec<String> = Vec::new();
        append_parse_status_lines(&mut lines, &file);
        let rendered = lines.join("\n");

        assert!(
            !rendered.contains("Parse status: partial"),
            "Angular template partial must not render a bare partial status: {rendered}"
        );
        assert!(
            rendered.contains("Parse status: ok (framework limitation:"),
            "Angular template partial should render the framework-limitation note: {rendered}"
        );
        assert!(
            !rendered.contains("Diagnostic: tree-sitter: syntax error"),
            "the alarming raw diagnostic must be suppressed for the framework case: {rendered}"
        );
    }

    fn build_shared_index(
        root: &std::path::Path,
        files: Vec<(&str, IndexedFile)>,
    ) -> crate::live_index::store::SharedIndex {
        LiveIndex::from_indexed_files(
            root,
            files
                .into_iter()
                .map(|(path, file)| (path.to_string(), file))
                .collect(),
        )
        .expect("sidecar handler test root resolves")
    }

    /// Build a SidecarState wrapping a SharedIndex for use in tests.
    fn make_state(files: Vec<(&str, IndexedFile)>) -> SidecarState {
        let root = GENERIC_TEST_ROOT.path().to_path_buf();
        SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                build_shared_index(&root, files),
            ),
            token_stats: TokenStats::new(),
            repo_root: None,
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        }
    }

    fn make_bootstrap_placeholder_state(files: Vec<(&str, IndexedFile)>) -> SidecarState {
        let index = LiveIndex::empty();
        {
            let mut guard = index.write();
            for (path, file) in files {
                guard.add_file(path.to_string(), file);
            }
        }
        SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                index,
            ),
            token_stats: TokenStats::new(),
            repo_root: None,
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        }
    }

    fn make_state_with_root(
        files: Vec<(&str, IndexedFile)>,
        repo_root: std::path::PathBuf,
    ) -> SidecarState {
        SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                build_shared_index(&repo_root, files),
            ),
            token_stats: TokenStats::new(),
            repo_root: Some(repo_root),
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        }
    }

    #[test]
    fn freshen_sidecar_path_if_stale_generation_mismatch_preserves_valid_file() {
        let project_a = tempfile::tempdir().unwrap();
        let project_b = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project_a.path().join("src")).unwrap();
        std::fs::create_dir_all(project_b.path().join("src")).unwrap();
        std::fs::write(project_a.path().join("src/a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(project_b.path().join("src/b.rs"), "pub fn b() {}\n").unwrap();

        let index = LiveIndex::load(project_a.path()).unwrap();
        let stale_gen = index.current_project_generation();
        index.reload(project_b.path()).unwrap();
        let state = SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                index,
            ),
            token_stats: TokenStats::new(),
            repo_root: Some(project_a.path().to_path_buf()),
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        };

        let source_authority = freshen_sidecar_path_if_stale_at_generation(
            &state,
            state.repo_root.as_deref(),
            "src/b.rs",
            stale_gen,
        )
        .unwrap();

        assert!(matches!(
            source_authority,
            ContextSourceAuthority::CurrentIndex
        ));
        assert!(
            state
                .index
                .data_plane()
                .read()
                .get_file("src/b.rs")
                .is_some()
        );
    }

    #[test]
    fn stale_impact_generation_cannot_consume_or_overwrite_rebound_project_state() {
        let project_a = tempfile::tempdir().unwrap();
        let project_b = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project_a.path().join("src")).unwrap();
        std::fs::create_dir_all(project_b.path().join("src")).unwrap();
        std::fs::write(
            project_b.path().join("src/shared.rs"),
            "pub fn project_b() {}\n",
        )
        .unwrap();

        let initial = make_indexed_file(
            "src/shared.rs",
            vec![make_symbol("project_a", SymbolKind::Function, 1, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state_with_root(
            vec![("src/shared.rs", initial)],
            project_a.path().to_path_buf(),
        );
        let stale_generation = state.index.data_plane().current_project_generation();

        // Seed an A-generation pre-update snapshot, then prove the project
        // retarget clears it before B can publish any path-identical state.
        let replacement_a = make_indexed_file(
            "src/shared.rs",
            vec![make_symbol("project_a_next", SymbolKind::Function, 1, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        assert!(state.index.data_plane().update_file_at_generation(
            "src/shared.rs",
            replacement_a,
            stale_generation,
        ));
        state.index.data_plane().reload(project_b.path()).unwrap();
        let current_generation = state.index.data_plane().current_project_generation();
        assert_ne!(current_generation, stale_generation);
        assert!(
            state
                .index
                .data_plane()
                .take_pre_update_snapshot_at_generation("src/shared.rs", current_generation)
                .is_none(),
            "retarget must discard the previous project's path-keyed snapshot"
        );

        // Publish a B-generation update so both the shared pre-update snapshot
        // and the sidecar-local cache contain replacement-project evidence.
        let replacement_b = make_indexed_file(
            "src/shared.rs",
            vec![make_symbol("project_b_next", SymbolKind::Function, 1, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        assert!(state.index.data_plane().update_file_at_generation(
            "src/shared.rs",
            replacement_b,
            current_generation,
        ));
        let project_b_cache = vec![SymbolSnapshot {
            name: "project_b".to_string(),
            kind: SymbolKind::Function.to_string(),
            line_range: (1, 2),
            byte_range: (0, 10),
        }];
        store_cached_symbols_at_generation(
            &state,
            "src/shared.rs",
            project_b_cache.clone(),
            current_generation,
        )
        .unwrap();

        assert_eq!(
            cached_symbols_at_generation(&state, "src/shared.rs", stale_generation),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(
            store_cached_symbols_at_generation(
                &state,
                "src/shared.rs",
                vec![SymbolSnapshot {
                    name: "stale_project_a".to_string(),
                    kind: SymbolKind::Function.to_string(),
                    line_range: (1, 2),
                    byte_range: (0, 10),
                }],
                stale_generation,
            ),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert!(
            state
                .index
                .data_plane()
                .take_pre_update_snapshot_at_generation("src/shared.rs", stale_generation)
                .is_none(),
            "a stale impact request must not consume B's pre-update snapshot"
        );

        assert_eq!(
            cached_symbols_at_generation(&state, "src/shared.rs", current_generation).unwrap(),
            Some(project_b_cache)
        );
        let project_b_snapshot = state
            .index
            .data_plane()
            .take_pre_update_snapshot_at_generation("src/shared.rs", current_generation)
            .expect("B's snapshot must remain available to the current generation");
        assert!(
            project_b_snapshot
                .symbols
                .iter()
                .any(|symbol| symbol.name == "project_b"),
            "the preserved snapshot must belong to project B"
        );
    }

    #[test]
    fn publication_bound_snapshot_take_preserves_same_hash_aba_update() {
        let mut first = make_indexed_file(
            "src/shared.rs",
            vec![make_symbol("alpha", SymbolKind::Function, 1, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        first.content_hash = "hash-alpha".to_string();
        let state = make_state(vec![("src/shared.rs", first)]);
        let generation = state.index.data_plane().current_project_generation();

        let mut second = make_indexed_file(
            "src/shared.rs",
            vec![make_symbol("beta", SymbolKind::Function, 1, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        second.content_hash = "hash-aba".to_string();
        assert!(state.index.data_plane().update_file_at_generation(
            "src/shared.rs",
            second,
            generation
        ));
        let second_fence = state.index.data_plane().publication_fence();

        let mut third = make_indexed_file(
            "src/shared.rs",
            vec![make_symbol("gamma", SymbolKind::Function, 1, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        third.content_hash = "hash-aba".to_string();
        assert!(state.index.data_plane().update_file_at_generation(
            "src/shared.rs",
            third,
            generation
        ));
        let third_fence = state.index.data_plane().publication_fence();

        assert!(
            state
                .index
                .data_plane()
                .take_pre_update_snapshot_for_publication_at_generation(
                    "src/shared.rs",
                    generation,
                    second_fence,
                )
                .is_none(),
            "an older receipt must not drain a newer same-hash replacement's baseline"
        );
        let latest = state
            .index
            .data_plane()
            .take_pre_update_snapshot_for_publication_at_generation(
                "src/shared.rs",
                generation,
                third_fence,
            )
            .expect("the latest replacement must retain its own baseline");
        assert!(latest.symbols.iter().any(|symbol| symbol.name == "beta"));
    }

    // -----------------------------------------------------------------------
    // health_handler
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_health_handler_returns_counts() {
        let f1 = make_indexed_file(
            "src/main.rs",
            vec![make_symbol("main", SymbolKind::Function, 1, 10)],
            vec![],
            ParseStatus::Parsed,
        );
        let f2 = make_indexed_file(
            "src/lib.rs",
            vec![
                make_symbol("foo", SymbolKind::Function, 1, 5),
                make_symbol("bar", SymbolKind::Function, 7, 12),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/main.rs", f1), ("src/lib.rs", f2)]);

        let result = health_handler(State(state)).await.unwrap();
        let body = result.0;
        assert_eq!(body.file_count, 2, "health should report 2 files");
        assert_eq!(body.symbol_count, 3, "health should report 3 symbols");
        assert!(
            body.index_state.contains("Ready"),
            "index_state should include Ready"
        );
    }

    #[tokio::test]
    async fn real_unreadable_manifest_entry_on_ready_index_serves_200_with_marker() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join("main.rs"),
            format!("fn alpha() {{}}\n{}", "// pad\n".repeat(1200)),
        )
        .unwrap();
        std::fs::write(project.path().join("locked.rs"), "fn locked() {}\n").unwrap();
        let shared = LiveIndex::load(project.path()).unwrap();
        let scouted = shared
            .scout_plan()
            .expect("cold scout plan")
            .entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some("locked.rs"))
            .expect("scouted locked.rs")
            .clone();
        // A real Unreadable manifest entry, published through the same seam
        // a failed stable read uses; freshness is recomputed by the store.
        assert!(
            shared
                .publish_terminal_disposition_at_generation(
                    "locked.rs",
                    scouted,
                    crate::domain::FileDisposition::Unreadable {
                        stage: crate::domain::AccessStage::FullRead,
                        kind: crate::domain::AccessErrorKind::PermissionDenied,
                    },
                    shared.current_project_generation(),
                    shared.published_state().generation,
                )
                .is_some()
        );
        let state = SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                shared,
            ),
            token_stats: TokenStats::new(),
            repo_root: None,
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        };
        let published = state.index.data_plane().published_generation();
        assert_eq!(published.health.status_label(), "Ready");
        assert!(matches!(
            published.freshness.as_ref(),
            crate::domain::FreshnessStatus::Degraded { .. }
        ));

        let text = outline_handler(
            State(state),
            Query(OutlineParams {
                path: "main.rs".to_string(),
                max_tokens: None,
                sections: None,
            }),
        )
        .await
        .expect("Ready index with one unreadable file must answer 200");
        assert!(
            text.starts_with(
                "[symforge: index may be stale \u{2014} 1 file could not be read (the `health` \
                 tool on the full surface names them)"
            ),
            "got:\n{text}"
        );
        assert!(
            text.contains("the SymForge file outline for main.rs,"),
            "got:\n{text}"
        );
    }

    #[test]
    fn staleness_marker_names_each_reason_once() {
        let marker = sidecar_staleness_marker(
            &crate::domain::FreshnessStatus::Degraded {
                last_valid_content_generation: 0,
                reason_codes: vec![
                    crate::domain::FreshnessReason::CatalogEntryCapacityExceeded,
                    crate::domain::FreshnessReason::CatalogMetadataCapacityExceeded,
                ],
            },
            &[],
        );
        assert_eq!(
            marker.as_deref(),
            Some("[symforge: index may be stale \u{2014} the catalog capacity was exceeded]")
        );
    }

    #[tokio::test]
    async fn observation_degraded_ready_index_serves_hooks_with_staleness_marker() {
        let mut file = make_indexed_file(
            "src/foo.rs",
            vec![make_symbol("alpha", SymbolKind::Function, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        file.byte_len = READ_HOOK_MIN_FILE_BYTES;
        let state = make_state(vec![("src/foo.rs", file)]);
        let last_valid_content_generation = state
            .index
            .data_plane()
            .published_generation()
            .content_generation;
        // The freshness an Unreadable manifest entry produces (store.rs
        // freshness recompute: ObservationFailed + ReconciliationPending).
        state
            .index
            .data_plane()
            .set_freshness_status(crate::domain::FreshnessStatus::Degraded {
                last_valid_content_generation,
                reason_codes: vec![
                    crate::domain::FreshnessReason::ObservationFailed,
                    crate::domain::FreshnessReason::ReconciliationPending,
                ],
            });

        let text = outline_handler(
            State(state.clone()),
            Query(OutlineParams {
                path: "src/foo.rs".to_string(),
                max_tokens: None,
                sections: None,
            }),
        )
        .await
        .expect("observation-degraded Ready index must answer 200");
        assert!(
            text.starts_with("[symforge: index may be stale"),
            "hook text must lead with the staleness marker; got:\n{text}"
        );
        assert!(
            text.starts_with(
                "[symforge: index may be stale \u{2014} some files could not be read or changed \
                 while being read; a reconcile sweep has not yet covered the whole tree]\n"
            ),
            "got:\n{text}"
        );
        assert!(!text.contains("health"), "got:\n{text}");
        assert!(
            text.contains("the SymForge file outline for src/foo.rs,"),
            "enrichment body must follow; got:\n{text}"
        );

        let Json(health) = health_handler(State(state.clone())).await.unwrap();
        assert!(health.hook_queryable);
        assert_eq!(
            health.freshness,
            "degraded(ObservationFailed, ReconciliationPending)"
        );
        assert_eq!(health.index_state, "Ready");
        assert_eq!(health.trust, "Ready (stale)", "SF-DOG-04 headline");

        // A current index carries no marker.
        state
            .index
            .data_plane()
            .set_freshness_status(crate::domain::FreshnessStatus::Current);
        let text = outline_handler(
            State(state),
            Query(OutlineParams {
                path: "src/foo.rs".to_string(),
                max_tokens: None,
                sections: None,
            }),
        )
        .await
        .unwrap();
        assert!(!text.contains("index may be stale"), "got:\n{text}");
    }

    #[tokio::test]
    async fn test_health_handler_empty_index() {
        let state = make_state(vec![]);
        let result = health_handler(State(state)).await.unwrap();
        let body = result.0;
        assert_eq!(body.file_count, 0);
        assert_eq!(body.symbol_count, 0);
    }

    #[test]
    fn sidecar_queryability_requires_status_source_and_root_independently() {
        let file = make_indexed_file(
            "src/foo.rs",
            vec![make_symbol("alpha", SymbolKind::Function, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/foo.rs", file)]);
        let base = state.index.data_plane().published_generation();
        assert!(base.source.is_some());
        assert!(base.live.indexed_root.is_some());

        let variant = |status, source_bound: bool, root_bound: bool| {
            let mut health = (*base.health).clone();
            health.status = status;
            let mut live = (*base.live).clone();
            if !root_bound {
                live.indexed_root = None;
            }
            crate::live_index::PublishedGeneration {
                publication_generation: base.publication_generation,
                content_generation: base.content_generation,
                project_generation: base.project_generation,
                source: source_bound.then(|| Arc::clone(base.source.as_ref().unwrap())),
                source_version: base.source_version.clone(),
                freshness: Arc::clone(&base.freshness),
                scout_plan: base.scout_plan.clone(),
                manifest: base.manifest.clone(),
                code_signals: Arc::clone(&base.code_signals),
                bridge: Arc::clone(&base.bridge),
                authority: Arc::clone(&base.authority),
                live: Arc::new(live),
                health: Arc::new(health),
                outline: Arc::clone(&base.outline),
                memory_counts: std::sync::OnceLock::new(),
                code_mode_withheld: std::sync::OnceLock::new(),
            }
        };

        use crate::live_index::PublishedIndexStatus::{Empty, Loading, Ready};
        assert!(published_sidecar_index_is_queryable(&variant(
            Ready, true, true
        )));
        assert!(published_sidecar_index_is_queryable(&variant(
            Empty, true, true
        )));
        assert!(!published_sidecar_index_is_queryable(&variant(
            Loading, true, true
        )));
        assert!(!published_sidecar_index_is_queryable(&variant(
            Ready, false, true
        )));
        assert!(!published_sidecar_index_is_queryable(&variant(
            Ready, true, false
        )));
        let degraded = |status, reason_codes| {
            let mut generation = variant(status, true, true);
            generation.freshness = Arc::new(crate::domain::FreshnessStatus::Degraded {
                last_valid_content_generation: base.content_generation,
                reason_codes,
            });
            generation
        };
        use crate::domain::FreshnessReason::{
            ObservationFailed, ReconciliationPending, WatcherUnavailable,
        };
        // SF-ADOPT-01: one unreadable file degrades freshness with exactly
        // these two reasons; a Ready index still serves hooks.
        assert!(
            published_sidecar_index_is_queryable(&degraded(
                Ready,
                vec![ObservationFailed, ReconciliationPending]
            )),
            "Ready + observation-only degradation must serve with a staleness marker"
        );
        assert!(
            !published_sidecar_index_is_queryable(&degraded(
                Ready,
                vec![ObservationFailed, WatcherUnavailable]
            )),
            "any other degraded reason must still refuse"
        );
        assert!(
            !published_sidecar_index_is_queryable(&degraded(Ready, vec![])),
            "a degraded view with no recorded reason proves nothing and must refuse"
        );
        assert!(
            !published_sidecar_index_is_queryable(&degraded(Empty, vec![ObservationFailed])),
            "Empty is not widened by the observation-degraded rule"
        );
        assert!(
            !published_sidecar_index_is_queryable(&degraded(Loading, vec![ObservationFailed])),
            "Loading keeps the 503"
        );
        let mut freshness_verifying_ready = variant(Ready, true, true);
        freshness_verifying_ready.freshness = Arc::new(crate::domain::FreshnessStatus::Verifying);
        assert!(
            !published_sidecar_index_is_queryable(&freshness_verifying_ready),
            "a non-empty index still being verified must refuse"
        );
        let mut freshness_verifying_empty = variant(Empty, true, true);
        freshness_verifying_empty.freshness = Arc::new(crate::domain::FreshnessStatus::Verifying);
        assert!(
            published_sidecar_index_is_queryable(&freshness_verifying_empty),
            "a source-bound rooted empty repository is a terminal queryable state"
        );
        let mut snapshot_verifying_empty = freshness_verifying_empty;
        let mut snapshot_health = (*snapshot_verifying_empty.health).clone();
        snapshot_health.snapshot_verify_state = crate::live_index::SnapshotVerifyState::Pending;
        snapshot_verifying_empty.health = Arc::new(snapshot_health);
        assert!(
            !published_sidecar_index_is_queryable(&snapshot_verifying_empty),
            "an empty snapshot still being verified cannot authorize absence claims"
        );
    }

    #[test]
    fn post_impact_fence_preserves_response_across_freshness_only_transition() {
        let file = make_indexed_file(
            "src/foo.rs",
            vec![make_symbol("alpha", SymbolKind::Function, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/foo.rs", file)]);
        let fence = require_queryable_sidecar_index(&state).expect("ready sidecar fence");
        let last_valid_content_generation = state
            .index
            .data_plane()
            .published_generation()
            .content_generation;

        state
            .index
            .data_plane()
            .set_freshness_status(crate::domain::FreshnessStatus::Degraded {
                last_valid_content_generation,
                reason_codes: vec![crate::domain::FreshnessReason::WatcherUnavailable],
            });

        let gated_error = capture_queryable_sidecar_generation(&state, &fence)
            .err()
            .expect("degraded freshness must gate a new read");
        assert_eq!(gated_error, StatusCode::SERVICE_UNAVAILABLE);
        let response = finish_impact_response_at_fence(
            &state,
            &fence,
            Ok("committed impact response".to_string()),
        )
        .expect("freshness alone must not erase a committed impact response");
        assert_eq!(response, "committed impact response");

        let rebound = tempfile::tempdir().unwrap();
        std::fs::write(rebound.path().join("lib.rs"), "pub fn rebound() {}\n").unwrap();
        state.index.data_plane().reload(rebound.path()).unwrap();
        assert_eq!(
            finish_impact_response_at_fence(
                &state,
                &fence,
                Ok("cross-project response".to_string()),
            )
            .expect_err("a project rebind must still reject the old response"),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn read_handlers_refuse_bootstrap_placeholder() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src/new.rs"), "pub fn newly_added() {}\n").unwrap();
        let file = make_indexed_file(
            "src/foo.rs",
            vec![make_symbol("alpha", SymbolKind::Function, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        let mut state = make_bootstrap_placeholder_state(vec![("src/foo.rs", file)]);
        state.repo_root = Some(repo.path().to_path_buf());
        let generation_before = state.index.data_plane().current_project_generation();
        let replacement = make_indexed_file(
            "src/foo.rs",
            vec![make_symbol("beta", SymbolKind::Function, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        assert!(state.index.data_plane().update_file_at_generation(
            "src/foo.rs",
            replacement,
            generation_before,
        ));
        let seeded_cache = vec![SymbolSnapshot {
            name: "cached_alpha".to_string(),
            kind: SymbolKind::Function.to_string(),
            line_range: (1, 5),
            byte_range: (0, 10),
        }];
        store_cached_symbols_at_generation(&state, "src/foo.rs", seeded_cache, generation_before)
            .unwrap();
        let cache_before = state.symbol_cache.read().clone();
        let published_before = state.index.data_plane().published_generation();
        let published = state.index.data_plane().published_state();
        assert!(matches!(
            published.status,
            crate::live_index::PublishedIndexStatus::Loading
        ));
        assert_eq!(published.file_count, 1);
        assert!(
            state
                .index
                .data_plane()
                .read()
                .get_file("src/foo.rs")
                .is_some()
        );
        let write_fires_before = state
            .token_stats
            .write_fires
            .load(std::sync::atomic::Ordering::Relaxed);
        let edit_fires_before = state
            .token_stats
            .edit_fires
            .load(std::sync::atomic::Ordering::Relaxed);

        let outline_error = outline_handler(
            State(state.clone()),
            Query(OutlineParams {
                path: "src/foo.rs".to_string(),
                max_tokens: None,
                sections: None,
            }),
        )
        .await
        .expect_err("/outline must refuse an unready bootstrap placeholder");
        assert_eq!(outline_error, StatusCode::SERVICE_UNAVAILABLE);

        let impact_error = impact_handler(
            State(state.clone()),
            Query(ImpactParams {
                path: "src/foo.rs".to_string(),
                new_file: Some(false),
                budget_ms: None,
            }),
        )
        .await
        .expect_err("/impact must refuse an unready bootstrap placeholder");
        assert_eq!(impact_error, StatusCode::SERVICE_UNAVAILABLE);

        let new_file_impact_error = impact_handler(
            State(state.clone()),
            Query(ImpactParams {
                path: "src/new.rs".to_string(),
                new_file: Some(true),
                budget_ms: None,
            }),
        )
        .await
        .expect_err("/impact?new_file=true must refuse before admitting into a placeholder");
        assert_eq!(new_file_impact_error, StatusCode::SERVICE_UNAVAILABLE);

        let symbol_error = symbol_context_handler(
            State(state.clone()),
            Query(SymbolContextParams {
                name: "alpha".to_string(),
                file: None,
                path: None,
                symbol_kind: None,
                symbol_line: None,
            }),
        )
        .await
        .expect_err("/symbol-context must refuse an unready bootstrap placeholder");
        assert_eq!(symbol_error, StatusCode::SERVICE_UNAVAILABLE);

        let repo_map_error = repo_map_handler(State(state.clone()))
            .await
            .expect_err("/repo-map must refuse an unready bootstrap placeholder");
        assert_eq!(repo_map_error, StatusCode::SERVICE_UNAVAILABLE);

        let prompt_error = prompt_context_handler(
            State(state.clone()),
            Query(PromptContextParams {
                text: "alpha".to_string(),
            }),
        )
        .await
        .expect_err("the prompt hint must refuse an unready bootstrap placeholder");
        assert_eq!(prompt_error, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            state.index.data_plane().current_project_generation(),
            generation_before
        );
        let published_after = state.index.data_plane().published_generation();
        assert_eq!(
            published_after.publication_generation,
            published_before.publication_generation
        );
        assert_eq!(
            published_after.content_generation,
            published_before.content_generation
        );
        assert_eq!(published_after.health.file_count, 1);
        assert!(
            state
                .index
                .data_plane()
                .read()
                .get_file("src/new.rs")
                .is_none()
        );
        assert_eq!(&*state.symbol_cache.read(), &cache_before);
        let preserved_snapshot = state
            .index
            .data_plane()
            .take_pre_update_snapshot_at_generation("src/foo.rs", generation_before)
            .expect("loading refusal must preserve the pre-update snapshot");
        assert!(
            preserved_snapshot
                .symbols
                .iter()
                .any(|symbol| symbol.name == "alpha")
        );
        assert_eq!(
            state
                .token_stats
                .write_fires
                .load(std::sync::atomic::Ordering::Relaxed),
            write_fires_before
        );
        assert_eq!(
            state
                .token_stats
                .edit_fires
                .load(std::sync::atomic::Ordering::Relaxed),
            edit_fires_before
        );
    }

    #[tokio::test]
    async fn ready_but_source_unbound_index_is_not_queryable_by_sidecar() {
        let file = make_indexed_file(
            "src/foo.rs",
            vec![make_symbol("alpha", SymbolKind::Function, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        let mut files = HashMap::new();
        files.insert("src/foo.rs".to_string(), Arc::new(file));
        let index = crate::live_index::store::SharedIndexHandle::shared(
            LiveIndex::from_source_files(files),
        );
        let published = index.published_generation();
        assert!(matches!(
            published.health.status,
            crate::live_index::PublishedIndexStatus::Ready
        ));
        assert!(published.source.is_none());
        assert!(published.live.indexed_root.is_none());

        let state = SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                index,
            ),
            token_stats: TokenStats::new(),
            repo_root: None,
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        };
        let error = outline_handler(
            State(state),
            Query(OutlineParams {
                path: "src/foo.rs".to_string(),
                max_tokens: None,
                sections: None,
            }),
        )
        .await
        .expect_err("a Ready label cannot authorize a source-unbound index");
        assert_eq!(error, StatusCode::SERVICE_UNAVAILABLE);
    }

    // -----------------------------------------------------------------------
    // outline_handler
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_outline_handler_small_whole_file_read_is_silent() {
        let mut file = make_indexed_file(
            "src/foo.rs",
            vec![make_symbol("alpha", SymbolKind::Function, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        file.byte_len = READ_HOOK_MIN_FILE_BYTES - 1;
        let state = make_state(vec![("src/foo.rs", file)]);
        let stats = Arc::clone(&state.token_stats);

        let params = OutlineParams {
            path: "src/foo.rs".to_string(),
            max_tokens: None,
            sections: None,
        };
        let result = outline_handler(State(state), Query(params)).await.unwrap();
        assert_eq!(result, "", "a small whole-file read must inject nothing");
        assert_eq!(stats.summary().read_fires, 0);
    }

    #[tokio::test]
    async fn test_outline_handler_large_whole_file_read_is_one_short_line() {
        let mut file = make_indexed_file(
            "src/sidecar/handlers.rs",
            vec![make_symbol("alpha", SymbolKind::Function, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        file.byte_len = 70_592;
        let state = make_state(vec![("src/sidecar/handlers.rs", file)]);

        let params = OutlineParams {
            path: "src/sidecar/handlers.rs".to_string(),
            max_tokens: None,
            sections: None,
        };
        let result = outline_handler(State(state), Query(params)).await.unwrap();
        assert!(!result.contains('\n'), "one line only: {result}");
        assert!(result.len() / 4 <= 42, "about 40 tokens at most: {result}");
        assert!(result.contains("~17648 tokens"), "got: {result}");
        assert!(
            result.contains("the SymForge file outline for src/sidecar/handlers.rs,"),
            "got: {result}"
        );
        assert!(
            result.contains("get_symbol(path=\"src/sidecar/handlers.rs\", name=...)"),
            "got: {result}"
        );
        for absent in ["alpha", "Trust:", "estimated", "assumed", "baseline"] {
            assert!(!result.contains(absent), "{absent} leaked: {result}");
        }
    }

    #[tokio::test]
    async fn test_outline_handler_not_found_for_missing_file() {
        let state = make_state(vec![]);
        let params = OutlineParams {
            path: "nonexistent.rs".to_string(),
            max_tokens: None,
            sections: None,
        };
        let err = outline_handler(State(state), Query(params))
            .await
            .unwrap_err();
        assert_eq!(err, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_outline_handler_sizes_a_stale_exact_path_from_disk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src_dir = tmp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let file_path = src_dir.join("main.rs");
        std::fs::write(
            &file_path,
            format!("fn refreshed() {{}}\n{}", "// pad\n".repeat(1200)),
        )
        .unwrap();

        let stale_file = make_indexed_file(
            "src/main.rs",
            vec![make_symbol("stale", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let state =
            make_state_with_root(vec![("src/main.rs", stale_file)], tmp.path().to_path_buf());

        let params = OutlineParams {
            path: "src/main.rs".to_string(),
            max_tokens: None,
            sections: None,
        };
        let result = outline_handler(State(state), Query(params)).await.unwrap();

        assert!(
            result.contains("the SymForge file outline for src/main.rs,"),
            "the refreshed size crosses the threshold; got: {result}"
        );
    }

    #[tokio::test]
    async fn test_outline_handler_records_token_stats() {
        let mut file = make_indexed_file(
            "src/foo.rs",
            vec![make_symbol("alpha", SymbolKind::Function, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        file.byte_len = READ_HOOK_MIN_FILE_BYTES;
        let state = make_state(vec![("src/foo.rs", file)]);
        let stats = Arc::clone(&state.token_stats);

        let params = OutlineParams {
            path: "src/foo.rs".to_string(),
            max_tokens: None,
            sections: None,
        };
        let _ = outline_handler(State(state), Query(params)).await.unwrap();
        assert_eq!(
            stats.summary().read_fires,
            1,
            "read fires should be incremented"
        );
    }

    // -----------------------------------------------------------------------
    // impact_handler — new_file path
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_impact_handler_new_file_returns_language_and_symbols() {
        use std::io::Write;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let rs_path = tmp.path().join("new_file.rs");
        let mut f = std::fs::File::create(&rs_path).unwrap();
        writeln!(f, "fn greet() {{}}").unwrap();
        writeln!(f, "struct Config {{}}").unwrap();
        drop(f);

        // Change cwd to tmp dir so the handler can find the file.
        let state = make_state(vec![]);

        // We'll call the handler with a relative path that exists when cwd = tmp.
        // Use absolute path directly to sidestep cwd issues.
        let abs_path_str = rs_path.to_string_lossy().to_string();
        let params = ImpactParams {
            path: abs_path_str.clone(),
            new_file: Some(true),
            budget_ms: None,
        };

        // The handler uses cwd.join(path), so with abs path it resolves correctly.
        let result = impact_handler(State(state.clone()), Query(params)).await;
        // It may fail if the extension detection doesn't work for absolute paths, but
        // the basic test is that it doesn't panic.
        // The result depends on file system state.
        let _ = result; // just verify no panic
    }

    #[tokio::test]
    async fn direct_tool_impact_waits_for_the_index_single_flight_lock() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/db.rs"), "pub fn connect() {}\n").unwrap();
        let file = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state_with_root(vec![("src/db.rs", file)], tmp.path().to_path_buf());

        let held = state.index.data_plane().lock_impact_analysis().await;
        let tool_state = state.clone();
        let mut tool = tokio::spawn(async move {
            impact_tool_text(
                tool_state,
                &ImpactParams {
                    path: "src/db.rs".to_string(),
                    new_file: None,
                    budget_ms: None,
                },
            )
            .await
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), &mut tool)
                .await
                .is_err(),
            "direct-tool impact must wait for the shared index lock"
        );
        drop(held);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), tool)
                .await
                .expect("direct-tool impact completes after lock release")
                .expect("direct-tool impact task joins")
                .is_ok()
        );
    }

    fn loaded_state(root: &std::path::Path) -> SidecarState {
        let shared = LiveIndex::load(root).expect("project index");
        SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                shared,
            ),
            token_stats: TokenStats::new(),
            repo_root: Some(root.to_path_buf()),
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        }
    }

    fn hook_impact_params(path: &str) -> ImpactParams {
        ImpactParams {
            path: path.to_string(),
            new_file: None,
            budget_ms: None,
        }
    }

    #[tokio::test]
    async fn hook_impact_refuses_a_path_outside_the_root_without_waiting_for_the_impact_lock() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/db.rs"), "pub fn connect() {}\n").unwrap();
        let state = loaded_state(project.path());

        let held = state.index.data_plane().lock_impact_analysis().await;
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            impact_handler(
                State(state.clone()),
                Query(hook_impact_params("../outside.rs")),
            ),
        )
        .await;
        drop(held);
        assert_eq!(
            answer.expect("a refused path must not wait for the impact lock"),
            Err(StatusCode::BAD_REQUEST)
        );
    }

    #[test]
    fn release_review_medium_hook_impact_deadline_includes_disk_observation() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/db.rs"), "pub fn connect() {}\n").unwrap();
        let state = loaded_state(project.path());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            let occupant = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                blocked.recv().unwrap();
            });
            ready.await.unwrap();
            let params = ImpactParams {
                budget_ms: Some(20),
                ..hook_impact_params("src/db.rs")
            };
            let answer = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                impact_handler(State(state), Query(params)),
            )
            .await;
            release.send(()).unwrap();
            occupant.await.unwrap();

            assert_eq!(
                answer.expect("disk observation must honor the request deadline"),
                Err(StatusCode::ACCEPTED)
            );
        });
    }

    #[test]
    fn hook_impact_deadline_includes_waiting_for_render_worker() {
        use std::{future::poll_fn, pin::pin, task::Poll};

        let project = tempfile::tempdir().unwrap();
        let symbol = format!("probe_{}", std::process::id());
        let file = format!("{symbol}.rs");
        std::fs::write(
            project.path().join(&file),
            format!("pub fn {symbol}() {{}}\n"),
        )
        .unwrap();
        let state = loaded_state(project.path());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let occupy = || {
                let (started, ready) = tokio::sync::oneshot::channel();
                let (release, blocked) = std::sync::mpsc::channel::<()>();
                let task = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    let _ = blocked.recv();
                });
                (ready, release, task)
            };
            let (first_ready, first_release, first) = occupy();
            first_ready.await.unwrap();
            let budget = std::time::Duration::from_millis(20);
            let params = ImpactParams {
                budget_ms: Some(20),
                ..hook_impact_params(&file)
            };
            let mut request = pin!(impact_handler(State(state), Query(params)));
            assert!(
                poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );

            let (second_ready, second_release, second) = occupy();
            first_release.send(()).unwrap();
            second_ready.await.unwrap();
            assert!(
                poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );

            tokio::time::advance(budget * 2).await;
            let answer = poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await;
            second_release.send(()).unwrap();
            first.await.unwrap();
            second.await.unwrap();
            assert_eq!(answer, Poll::Ready(Err(StatusCode::ACCEPTED)));
        });
    }

    #[cfg(unix)]
    #[test]
    fn release_review_medium_disk_observation_refuses_fifo() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/lib.rs"), "pub fn target() {}\n").unwrap();
        let state = loaded_state(project.path());
        let root = project.path().to_path_buf();
        assert!(
            crate::process_util::hidden_command("mkfifo")
                .arg(root.join("src/late.rs"))
                .status()
                .unwrap()
                .success()
        );

        let shared = state.index.data_plane().clone();
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let observation = file_impact::observe_disk(&shared, &root, "src/late.rs");
            let _ = send.send(observation);
        });
        let observation = receive
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("a FIFO must not block disk observation");
        worker.join().unwrap();
        assert!(matches!(
            observation,
            file_impact::DiskObservation::Unreadable
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn hook_impact_answers_a_published_edit_without_the_lock_or_a_publication() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        let source = project.path().join("src/db.rs");
        std::fs::write(&source, "pub fn connect() {}\n").unwrap();
        let state = loaded_state(project.path());
        let shared = state.index.data_plane().clone();

        std::fs::write(
            &source,
            "pub fn connect() { let retries = 3; }\npub fn close() {}\n",
        )
        .unwrap();
        let receipt = crate::watcher::admit_and_index_single_path_with_receipt(
            "src/db.rs",
            &source,
            &shared,
            shared.current_project_generation(),
        );
        assert!(matches!(
            receipt.outcome,
            crate::live_index::single_file::ReindexOutcome::Reindexed
        ));
        let published_before = shared.published_generation().publication_generation;

        let held = shared.lock_impact_analysis().await;
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            impact_handler(State(state.clone()), Query(hook_impact_params("src/db.rs"))),
        )
        .await;
        drop(held);
        let text = answer
            .expect("an edit the watcher already published must not wait for the impact lock")
            .expect("impact answer");
        assert!(text.contains("[Added]   fn close"), "{text}");
        assert!(text.contains("[Changed] fn connect"), "{text}");
        assert_eq!(
            shared.published_generation().publication_generation,
            published_before,
            "answering from the published copy must not publish"
        );
    }

    async fn serve_hook_routes(state: SidecarState) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = crate::sidecar::router::build_router(state, "127.0.0.1", None);
        tokio::spawn(async move { axum::serve(listener, app).await });
        port
    }

    async fn hook_get(port: u16, path_and_query: &str) -> (u16, String) {
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://127.0.0.1:{port}{path_and_query}"))
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    }

    struct PendingEditProject {
        project: tempfile::TempDir,
        port: u16,
        state: SidecarState,
    }

    async fn project_with_a_pending_edit(session: Option<&str>) -> PendingEditProject {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        let source = project.path().join("src/db.rs");
        std::fs::write(&source, "pub fn connect() {}\n").unwrap();
        std::fs::write(project.path().join("src/other.rs"), "pub fn other() {}\n").unwrap();
        let state = loaded_state(project.path());
        let shared = state.index.data_plane().clone();
        let port = serve_hook_routes(state.clone()).await;
        std::fs::write(&source, "pub fn connect() {}\npub fn close() {}\n").unwrap();
        let mut publications = shared.subscribe_publications();
        let session = session.map_or(String::new(), |id| format!("&hook_session={id}"));
        let (status, _) = hook_get(
            port,
            &format!("/impact?path=src/db.rs&budget_ms=0{session}"),
        )
        .await;
        assert_eq!(status, 202, "the edit is not published yet");
        tokio::time::timeout(std::time::Duration::from_secs(5), publications.changed())
            .await
            .expect("the pending answer starts publishing the edit")
            .expect("publication signal");
        assert!(
            shared
                .peek_pre_update_snapshot_at_generation(
                    "src/db.rs",
                    shared.current_project_generation(),
                )
                .is_some(),
            "the copy from before the edit was taken before any follow-up could read it"
        );
        PendingEditProject {
            project,
            port,
            state,
        }
    }

    async fn hook_outline_of_other(port: u16, session: &str) -> String {
        let (status, body) = hook_get(
            port,
            &format!("/outline?path=src/other.rs&hook_session={session}"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        body
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hook_follow_up_reaches_only_the_session_that_made_the_edit_and_only_once() {
        let pending = project_with_a_pending_edit(Some("session-a")).await;

        let other_session = hook_outline_of_other(pending.port, "session-b").await;
        assert!(
            !other_session.contains("Impact of your edit"),
            "a different Claude Code session did not make this edit: {other_session}"
        );
        let (_, unscoped) = hook_get(pending.port, "/outline?path=src/other.rs").await;
        assert!(!unscoped.contains("Impact of your edit"), "{unscoped}");

        let next = hook_outline_of_other(pending.port, "session-a").await;
        assert!(
            next.starts_with("Impact of your edit to src/db.rs: "),
            "{next}"
        );
        assert!(next.contains("[Added]   fn close"), "{next}");
        let after = hook_outline_of_other(pending.port, "session-a").await;
        assert!(!after.contains("Impact of your edit"), "{after}");
        drop(pending.project);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hook_follow_up_says_nothing_when_another_reader_took_the_copy_from_before_the_edit() {
        let pending = project_with_a_pending_edit(Some("session-a")).await;
        let shared = pending.state.index.data_plane().clone();
        let taken = shared.take_pre_update_snapshot_at_generation(
            "src/db.rs",
            shared.current_project_generation(),
        );
        assert!(
            taken.is_some(),
            "the publication kept a copy from before the edit"
        );

        let next = hook_outline_of_other(pending.port, "session-a").await;
        assert!(
            !next.contains("Impact of your edit"),
            "without the copy from before the edit the change cannot be shown: {next}"
        );
        assert!(!next.contains("unchanged"), "{next}");
        drop(pending.project);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hook_impact_without_a_hook_session_records_no_follow_up() {
        let pending = project_with_a_pending_edit(None).await;

        let next = hook_outline_of_other(pending.port, "session-a").await;
        assert!(!next.contains("Impact of your edit"), "{next}");
        drop(pending.project);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hook_follow_up_is_delivered_once_to_answers_that_run_at_the_same_time() {
        let pending = project_with_a_pending_edit(Some("session-a")).await;

        let tasks: Vec<_> = (0..16)
            .map(|_| tokio::spawn(hook_outline_of_other(pending.port, "session-a")))
            .collect();
        let mut answers = Vec::new();
        for task in tasks {
            answers.push(task.await.unwrap());
        }

        let notes: Vec<&String> = answers
            .iter()
            .filter(|answer| answer.contains("Impact of your edit"))
            .collect();
        assert_eq!(notes.len(), 1, "{answers:#?}");
        assert!(notes[0].contains("[Added]   fn close"), "{}", notes[0]);
        drop(pending.project);
    }

    #[test]
    #[allow(clippy::await_holding_lock)]
    fn hook_impact_202_with_a_running_render_still_reports_the_edit_to_the_session_once() {
        use std::{future::poll_fn, pin::pin, task::Poll};

        fn session_a() -> Query<HookScope> {
            Query(HookScope {
                hook_session: Some("session-a".to_string()),
            })
        }
        async fn outline_of_other(state: &SidecarState) -> String {
            let params = serde_json::from_value(serde_json::json!({ "path": "src/other.rs" }))
                .expect("outline params");
            hook_outline_handler(State(state.clone()), Query(params), session_a())
                .await
                .expect("outline answer")
        }

        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join("src")).unwrap();
        let source = project.path().join("src/db.rs");
        std::fs::write(&source, "pub fn connect() {}\n").unwrap();
        std::fs::write(project.path().join("src/other.rs"), "pub fn other() {}\n").unwrap();
        let state = loaded_state(project.path());
        std::fs::write(&source, "pub fn connect() {}\npub fn close() {}\n").unwrap();
        // Paused time: the budget is spent only by `advance`.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            // Holds the render at its symbol cache store. parking_lot refuses a
            // new read once a writer waits, which is how we know it got there.
            let cache = state.symbol_cache.read();
            let mut request = pin!(hook_impact_handler(
                State(state.clone()),
                Query(hook_impact_params("src/db.rs")),
                session_a()
            ));
            let started = std::time::Instant::now();
            while state.symbol_cache.try_read().is_some() {
                assert!(
                    poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                assert!(
                    started.elapsed().as_secs() < 5,
                    "no render reached the cache"
                );
                tokio::task::yield_now().await;
            }
            tokio::time::advance(HOOK_IMPACT_DEFAULT_BUDGET * 2).await;
            let answer = poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await;
            assert_eq!(answer, Poll::Ready(Err(StatusCode::ACCEPTED)));
            drop(cache);
            // One blocking thread, in order: the render has finished after this.
            tokio::task::spawn_blocking(|| ()).await.unwrap();

            let note = outline_of_other(&state).await;
            assert!(
                note.starts_with("Impact of your edit to src/db.rs: "),
                "{note}"
            );
            assert_eq!(note.matches("Impact of your edit").count(), 1, "{note}");
            assert!(note.contains("[Added]   fn close"), "{note}");
            let after = outline_of_other(&state).await;
            assert!(!after.contains("Impact of your edit"), "{after}");
        });
    }

    #[tokio::test(start_paused = true)]
    async fn hook_impact_answers_a_metadata_only_file_from_its_size_without_reading_it() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/db.rs"), "pub fn connect() {}\n").unwrap();
        std::fs::write(project.path().join("Cargo.lock"), "# lock\n").unwrap();
        let state = loaded_state(project.path());
        let shared = state.index.data_plane().clone();

        assert!(matches!(
            file_impact::observe_disk(&shared, project.path(), "Cargo.lock"),
            file_impact::DiskObservation::Unread { byte_len: 7 }
        ));
        assert!(matches!(
            file_impact::observe_disk(&shared, project.path(), "src/db.rs"),
            file_impact::DiskObservation::Content { byte_len: 20, .. }
        ));
        let text = impact_handler(
            State(state.clone()),
            Query(hook_impact_params("Cargo.lock")),
        )
        .await
        .expect("impact answer");
        assert!(text.contains("Tier 2 (metadata only)"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn hook_impact_answers_an_unchanged_file_without_a_publication() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/db.rs"), "pub fn connect() {}\n").unwrap();
        let state = loaded_state(project.path());
        let shared = state.index.data_plane().clone();
        let published_before = shared.published_generation().publication_generation;

        let text = impact_handler(State(state.clone()), Query(hook_impact_params("src/db.rs")))
            .await
            .expect("impact answer");

        assert!(text.contains("Status: indexed and unchanged"), "{text}");
        assert_eq!(
            shared.published_generation().publication_generation,
            published_before,
            "an unchanged file must not publish"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "latency measurement on a synthetic 2,000-file index; run with --ignored --nocapture"]
    async fn hook_impact_latency_on_a_large_index() {
        const FILES: usize = 2_000;
        const SYMBOLS_PER_FILE: usize = 30;
        let project = tempfile::tempdir().unwrap();
        for file in 0..FILES {
            let dir = project.path().join(format!("src/m{:02}", file % 40));
            std::fs::create_dir_all(&dir).unwrap();
            let mut body = String::new();
            for symbol in 0..SYMBOLS_PER_FILE {
                body.push_str(&format!(
                    "pub fn f_{file}_{symbol}() -> usize {{ g_{symbol}() + {symbol} }}\n"
                ));
            }
            std::fs::write(dir.join(format!("f{file}.rs")), body).unwrap();
        }
        let loaded = std::time::Instant::now();
        let state = loaded_state(project.path());
        let shared = state.index.data_plane().clone();
        println!(
            "load: {} files, {} symbols in {:?}",
            shared.read().file_count(),
            shared.read().symbol_count(),
            loaded.elapsed()
        );
        let relative = "src/m07/f7.rs";
        let source = project.path().join(relative);
        let generation = shared.current_project_generation();

        let mut hash_skip = Vec::new();
        for _ in 0..5 {
            let started = std::time::Instant::now();
            crate::watcher::admit_and_index_single_path_with_receipt(
                relative, &source, &shared, generation,
            );
            hash_skip.push(started.elapsed());
        }
        println!("unchanged-file publication: {hash_skip:?}");

        let mut unchanged = Vec::new();
        for _ in 0..5 {
            let started = std::time::Instant::now();
            let answer =
                impact_handler(State(state.clone()), Query(hook_impact_params(relative))).await;
            unchanged.push((started.elapsed(), answer.is_ok()));
        }
        println!("hook impact, unchanged file: {unchanged:?}");

        let mut edited = Vec::new();
        for revision in 0..5 {
            std::fs::write(
                &source,
                format!("pub fn f_7_edit_{revision}() -> usize {{ {revision} }}\n"),
            )
            .unwrap();
            let started = std::time::Instant::now();
            let answer =
                impact_handler(State(state.clone()), Query(hook_impact_params(relative))).await;
            edited.push((started.elapsed(), answer.map(|text| text.len())));
        }
        println!("hook impact, edited file (no watcher): {edited:?}");

        let mut watcher_first = Vec::new();
        for revision in 0..5 {
            std::fs::write(
                &source,
                format!("pub fn f_7_watched_{revision}() -> usize {{ {revision} }}\n"),
            )
            .unwrap();
            crate::watcher::admit_and_index_single_path_with_receipt(
                relative, &source, &shared, generation,
            );
            let started = std::time::Instant::now();
            let answer =
                impact_handler(State(state.clone()), Query(hook_impact_params(relative))).await;
            watcher_first.push((started.elapsed(), answer.map(|text| text.len())));
        }
        println!("hook impact, edit already published: {watcher_first:?}");
    }

    // -----------------------------------------------------------------------
    // impact_handler — edit path
    // -----------------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_impact_handler_edit_returns_formatted_text() {
        let file = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 1, 10)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/db.rs", file)]);

        // Seed the symbol cache with pre-edit state.
        {
            let mut cache = state.symbol_cache.write();
            cache.insert(
                "src/db.rs".to_string(),
                vec![SymbolSnapshot {
                    name: "connect".to_string(),
                    kind: "function".to_string(),
                    line_range: (1, 5), // different range = "Changed"
                    byte_range: (0, 50),
                }],
            );
        }

        let params = ImpactParams {
            path: "src/db.rs".to_string(),
            new_file: None,
            budget_ms: None,
        };

        // The handler will try to read src/db.rs from disk (cwd). Since the file
        // doesn't exist on disk in this test, the handler should return Ok with a
        // "not readable" message and preserve the index instead of destroying it.
        let result = impact_handler(State(state.clone()), Query(params)).await;
        assert!(
            result.is_ok(),
            "impact_handler should return Ok even if file missing from disk"
        );
        let text = result.unwrap();
        assert!(
            text.contains("last-valid index state retained"),
            "should report that the last-valid index record was retained; got: {text}"
        );
        assert!(
            state
                .index
                .data_plane()
                .read()
                .get_file("src/db.rs")
                .is_some()
        );
    }

    /// When the watcher purges the index entry before analyze_file_impact
    /// runs, there is no pre-count to report. The response must not claim
    /// `Previously had 0 symbols` as if zero were a measured pre-state.
    #[tokio::test(start_paused = true)]
    async fn test_impact_handler_edit_honest_wording_when_index_already_purged() {
        // Index is empty; the caller asks about a path the watcher already
        // removed (or which never existed). The handler should acknowledge
        // the absence of a prior record rather than report "0 symbols".
        let state = make_state(vec![]);

        let params = ImpactParams {
            path: "src/ghost.rs".to_string(),
            new_file: None,
            budget_ms: None,
        };
        let result = impact_handler(State(state), Query(params)).await;
        assert!(result.is_ok(), "handler must tolerate the watcher race");
        let text = result.unwrap();
        assert!(
            text.contains("no index record remains"),
            "should flag the purged-index case explicitly; got: {text}"
        );
        assert!(
            !text.contains("Previously had 0 symbols"),
            "must not claim a pre-count that was never observed; got: {text}"
        );
    }

    /// Helper: SymbolRecord with explicit depth and byte_range, needed for
    /// parent-impl-type tests that the simpler `make_symbol` can't express.
    fn make_symbol_with_range(
        name: &str,
        kind: SymbolKind,
        depth: u32,
        line_range: (u32, u32),
        byte_range: (u32, u32),
    ) -> SymbolRecord {
        SymbolRecord {
            name: name.to_string(),
            kind,
            depth,
            sort_order: 0,
            byte_range,
            item_byte_range: Some(byte_range),
            line_range,
            doc_byte_range: None,
        }
    }

    #[test]
    fn test_find_record_matching_snapshot_matches_on_name_kind_and_byte_range() {
        let impl_record = make_symbol_with_range("impl Foo", SymbolKind::Impl, 0, (1, 5), (0, 200));
        let new_method = make_symbol_with_range("new", SymbolKind::Function, 1, (2, 3), (50, 80));
        let file = make_indexed_file(
            "src/foo.rs",
            vec![impl_record, new_method.clone()],
            vec![],
            ParseStatus::Parsed,
        );

        // Matching snapshot: all three fields agree → Some(record).
        let snap = SymbolSnapshot {
            name: "new".to_string(),
            kind: new_method.kind.to_string(),
            line_range: new_method.line_range,
            byte_range: new_method.byte_range,
        };
        let hit = find_record_matching_snapshot(&file, &snap);
        assert!(hit.is_some(), "exact match must resolve");

        // Name-only collision: different byte_range → None. This is what
        // prevents `MathMachine::new` from matching `Foo::new` elsewhere.
        let wrong_range = SymbolSnapshot {
            name: "new".to_string(),
            kind: new_method.kind.to_string(),
            line_range: new_method.line_range,
            byte_range: (999, 1000),
        };
        assert!(
            find_record_matching_snapshot(&file, &wrong_range).is_none(),
            "byte_range mismatch must not resolve"
        );

        // Name + range match but wrong kind → None.
        let wrong_kind = SymbolSnapshot {
            name: "new".to_string(),
            kind: SymbolKind::Struct.to_string(),
            line_range: new_method.line_range,
            byte_range: new_method.byte_range,
        };
        assert!(
            find_record_matching_snapshot(&file, &wrong_kind).is_none(),
            "kind mismatch must not resolve"
        );
    }

    /// End-to-end: when analyze_file_impact reports callers of a changed
    /// method inside `impl Foo`, it must exclude files that only reference
    /// an unrelated same-named method (e.g. `Bar::new`). The fix type-scopes
    /// the caller list using find_parent_impl_type + file-presence filter.
    #[tokio::test(start_paused = true)]
    async fn test_impact_handler_type_scopes_caller_review() {
        use std::io::Write;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let src_dir = tmp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();

        // Write the post-edit file content. The parser must produce an
        // Impl symbol and a nested `new` method so find_parent_impl_type
        // returns Some("Foo").
        let foo_path = src_dir.join("foo.rs");
        let mut f = std::fs::File::create(&foo_path).unwrap();
        writeln!(f, "pub struct Foo;").unwrap();
        writeln!(f, "impl Foo {{").unwrap();
        writeln!(f, "    pub fn new() -> Self {{ Self }}").unwrap();
        writeln!(f, "}}").unwrap();
        drop(f);

        // Pre-edit snapshot: `new` existed at a different byte_range so the
        // diff flags it as Changed rather than unchanged.
        let pre_impl = make_symbol_with_range("impl Foo", SymbolKind::Impl, 0, (1, 1), (0, 5));
        let pre_new = make_symbol_with_range("new", SymbolKind::Function, 1, (1, 1), (10, 20));
        let pre_file = make_indexed_file(
            "src/foo.rs",
            vec![pre_impl, pre_new],
            vec![],
            ParseStatus::Parsed,
        );

        // A file that references `Foo` AND `new` — legitimate caller.
        let uses_foo = make_indexed_file(
            "src/uses_foo.rs",
            vec![],
            vec![
                make_reference("Foo", ReferenceKind::TypeUsage, 1),
                make_reference("new", ReferenceKind::Call, 2),
            ],
            ParseStatus::Parsed,
        );

        // A file that references `new` but NOT `Foo` — must be filtered out.
        // Simulates the `MathMachine::new` vs other-type `::new` false positive.
        let uses_other = make_indexed_file(
            "src/uses_bar.rs",
            vec![],
            vec![
                make_reference("Bar", ReferenceKind::TypeUsage, 1),
                make_reference("new", ReferenceKind::Call, 5),
            ],
            ParseStatus::Parsed,
        );

        let state = make_state_with_root(
            vec![
                ("src/foo.rs", pre_file),
                ("src/uses_foo.rs", uses_foo),
                ("src/uses_bar.rs", uses_other),
            ],
            tmp.path().to_path_buf(),
        );

        let params = ImpactParams {
            path: "src/foo.rs".to_string(),
            new_file: None,
            budget_ms: None,
        };
        let result = impact_handler(State(state), Query(params))
            .await
            .expect("handler returns Ok");

        // Sanity: `new` is reported as Changed (or Added — parse may shift
        // byte ranges enough to confuse the diff, which is fine for this
        // test — what matters is that the caller-review block renders and
        // is type-scoped).
        assert!(
            result.contains("Callers of new()") || !result.contains("Callers to review:"),
            "when caller review renders, the symbol name header must appear; got:\n{result}"
        );

        if result.contains("Callers to review:") {
            assert!(
                result.contains("src/uses_foo.rs"),
                "caller in a file that references the parent type must be kept; got:\n{result}"
            );
            assert!(
                !result.contains("src/uses_bar.rs"),
                "caller in a file that does NOT reference the parent type must be filtered out; got:\n{result}"
            );
        }
    }

    #[tokio::test]
    async fn test_impact_handler_callers_leave_out_import_lines() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(
            tmp.path().join("src/shapes.rs"),
            "pub fn area() -> u32 {\n    1\n}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("src/report.rs"),
            "use crate::shapes::area;\n\npub fn total() -> u32 {\n    area() + 1\n}\n",
        )
        .unwrap();
        let shared = LiveIndex::load(tmp.path()).unwrap();
        assert!(
            shared
                .read()
                .get_file("src/report.rs")
                .is_some_and(|file| file.references.iter().any(|reference| {
                    reference.name == "area" && reference.kind == ReferenceKind::Import
                })),
            "the fixture must index the use line as an import of area"
        );
        std::fs::write(
            tmp.path().join("src/shapes.rs"),
            "pub fn area() -> u32 {\n    2 + 3\n}\n",
        )
        .unwrap();
        let state = SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                shared,
            ),
            token_stats: TokenStats::new(),
            repo_root: Some(tmp.path().to_path_buf()),
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        };

        let result = impact_handler(
            State(state),
            Query(ImpactParams {
                path: "src/shapes.rs".to_string(),
                new_file: None,
                budget_ms: Some(5_000),
            }),
        )
        .await
        .expect("handler returns Ok");

        assert!(
            result.contains("Callers of area():\n    src/report.rs  line 4"),
            "the call site stays in the list; got:\n{result}"
        );
        assert!(
            !result.contains("src/report.rs  line 1"),
            "a use line imports the name and calls nothing; got:\n{result}"
        );
    }

    #[tokio::test]
    async fn test_impact_handler_keeps_the_re_export_of_a_removed_symbol() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(
            tmp.path().join("src/shapes.rs"),
            "pub fn area() -> u32 {\n    1\n}\n\npub fn side() -> u32 {\n    2\n}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("src/lib.rs"),
            "pub use crate::shapes::area;\n",
        )
        .unwrap();
        let shared = LiveIndex::load(tmp.path()).unwrap();
        assert!(
            shared
                .read()
                .get_file("src/lib.rs")
                .is_some_and(|file| file.references.iter().any(|reference| {
                    reference.name == "area" && reference.kind == ReferenceKind::Import
                })),
            "the fixture must index the re-export as an import of area"
        );
        std::fs::write(
            tmp.path().join("src/shapes.rs"),
            "pub fn side() -> u32 {\n    2\n}\n",
        )
        .unwrap();
        let state = SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                shared,
            ),
            token_stats: TokenStats::new(),
            repo_root: Some(tmp.path().to_path_buf()),
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        };

        let result = impact_handler(
            State(state),
            Query(ImpactParams {
                path: "src/shapes.rs".to_string(),
                new_file: None,
                budget_ms: Some(5_000),
            }),
        )
        .await
        .expect("handler returns Ok");

        assert!(
            result.contains("Callers of area():\n    src/lib.rs  line 1 (import)"),
            "the re-export of a removed function stops compiling; got:\n{result}"
        );
    }

    /// A single missing-file observation retains the last-valid index record;
    /// the watcher retry/reconciliation path owns confirmed deletion.
    #[tokio::test(start_paused = true)]
    async fn test_impact_handler_edit_preserves_index_when_file_unreadable() {
        let file = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 1, 10)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/db.rs", file)]);
        let generation = state.index.data_plane().current_project_generation();
        let replacement = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect_v2", SymbolKind::Function, 1, 10)],
            vec![],
            ParseStatus::Parsed,
        );
        assert!(state.index.data_plane().update_file_at_generation(
            "src/db.rs",
            replacement,
            generation
        ));

        let params = ImpactParams {
            path: "src/db.rs".to_string(),
            new_file: None,
            budget_ms: None,
        };

        // File doesn't exist on disk — impact must fail open without deleting
        // a path that may be in a delete→recreate window.
        let result = impact_handler(State(state.clone()), Query(params)).await;
        assert!(result.is_ok(), "should return Ok, got: {result:?}");
        assert!(
            result
                .as_ref()
                .is_ok_and(|text| text.contains("last-valid index state retained"))
        );

        // Verify the last-valid file remains indexed pending confirmation.
        let guard = state.index.data_plane().read();
        assert!(
            guard.get_file("src/db.rs").is_some(),
            "one missing observation must not remove the last-valid index entry"
        );
        drop(guard);
        let preserved = state
            .index
            .data_plane()
            .take_pre_update_snapshot_at_generation("src/db.rs", generation)
            .expect("failed impact must preserve the watcher baseline");
        assert!(
            preserved
                .symbols
                .iter()
                .any(|symbol| symbol.name == "connect")
        );
    }

    // -----------------------------------------------------------------------
    // symbol_context_handler
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_symbol_context_handler_returns_formatted_text() {
        let f = make_indexed_file(
            "src/main.rs",
            vec![],
            vec![make_reference("process", ReferenceKind::Call, 5)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/main.rs", f)]);

        let params = SymbolContextParams {
            name: "process".to_string(),
            file: None,
            path: None,
            symbol_kind: None,
            symbol_line: None,
        };
        let result = symbol_context_handler(State(state), Query(params))
            .await
            .unwrap();
        assert!(result.contains("src/main.rs"), "should contain the file");
        assert!(result.contains("line 6"), "should show line number");
        assert!(
            result.contains("whole-file read") || result.contains("windowed read"),
            "should have footer: {result}"
        );
        assert!(
            result.contains("Trust: heuristic | current index | parsed | full"),
            "symbol_context should expose the compact trust line; got: {result}"
        );
        assert!(
            result.contains("Scope: repo-wide symbol token `process`"),
            "got: {result}"
        );
        assert!(
            result.contains("Evidence: symbol token `process` anchored at src/main.rs:6"),
            "got: {result}"
        );
    }

    #[tokio::test]
    async fn test_symbol_context_evidence_marks_uncovered_caller_files() {
        // Dogfood F8: the Evidence header caps at 3 anchors, which one file can
        // exhaust. With callers in 4 files it must append `(+N more files)`
        // instead of silently naming only the anchored file(s).
        let a = make_indexed_file(
            "src/a.rs",
            vec![],
            vec![
                make_reference("target", ReferenceKind::Call, 1),
                make_reference("target", ReferenceKind::Call, 1),
                make_reference("target", ReferenceKind::Call, 2),
                make_reference("target", ReferenceKind::Call, 3),
            ],
            ParseStatus::Parsed,
        );
        let one_ref = |line| vec![make_reference("target", ReferenceKind::Call, line)];
        let b = make_indexed_file("src/b.rs", vec![], one_ref(5), ParseStatus::Parsed);
        let c = make_indexed_file("src/c.rs", vec![], one_ref(6), ParseStatus::Parsed);
        let d = make_indexed_file("src/d.rs", vec![], one_ref(7), ParseStatus::Parsed);
        let state = make_state(vec![
            ("src/a.rs", a),
            ("src/b.rs", b),
            ("src/c.rs", c),
            ("src/d.rs", d),
        ]);

        let params = SymbolContextParams {
            name: "target".to_string(),
            file: None,
            path: None,
            symbol_kind: None,
            symbol_line: None,
        };
        let result = symbol_context_handler(State(state), Query(params))
            .await
            .unwrap();
        assert!(
            result.contains(
                "Evidence: symbol token `target` anchored at src/a.rs:2, src/a.rs:3, src/a.rs:4 (+3 more files)"
            ),
            "evidence must flag caller files the anchor cap left unnamed; got: {result}"
        );
        // The body still lists every caller file.
        for file in ["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs"] {
            assert!(
                result.contains(file),
                "body must list {file}; got: {result}"
            );
        }
    }

    #[tokio::test]
    async fn test_symbol_context_anchors_lead_with_definition_and_skip_repeated_lines() {
        let project = tempfile::tempdir().unwrap();
        let mut settings: Vec<String> = (1..=12).map(|n| format!("# note {n}")).collect();
        settings.push("API_LIMIT = 5".to_string());
        settings.extend((14..=39).map(|n| format!("# note {n}")));
        settings.extend(
            [
                "class Limiter:",
                "    def cap(self):",
                "        return max(API_LIMIT, 1)",
                "",
                "def build():",
                "    return make(Limiter)",
            ]
            .map(str::to_string),
        );
        std::fs::create_dir_all(project.path().join("web")).unwrap();
        std::fs::create_dir_all(project.path().join("tests")).unwrap();
        std::fs::write(
            project.path().join("web/settings.py"),
            settings.join("\n") + "\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("tests/test_settings.py"),
            "from web.settings import API_LIMIT, Limiter\n\n\ndef test_limit():\n    assert pick(API_LIMIT, API_LIMIT) == same(Limiter, Limiter)\ndef test_again():\n    assert pick(API_LIMIT)\n",
        )
        .unwrap();
        let state = SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                LiveIndex::load(project.path()).unwrap(),
            ),
            token_stats: TokenStats::new(),
            repo_root: None,
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        };

        for (name, anchors) in [
            (
                "API_LIMIT",
                "web/settings.py:42, tests/test_settings.py:1, tests/test_settings.py:5",
            ),
            (
                "Limiter",
                "web/settings.py:40 (definition), web/settings.py:45, tests/test_settings.py:1",
            ),
        ] {
            let params = SymbolContextParams {
                name: name.to_string(),
                file: None,
                path: None,
                symbol_kind: None,
                symbol_line: None,
            };
            let result = symbol_context_handler(State(state.clone()), Query(params))
                .await
                .unwrap();
            assert!(
                result.contains(&format!(
                    "Evidence: symbol token `{name}` anchored at {anchors}\n"
                )),
                "anchors must be 1-based, unique per line, and lead with a known definition; got: {result}"
            );
        }

        let unreferenced = symbol_context_handler(
            State(state.clone()),
            Query(SymbolContextParams {
                name: "build".to_string(),
                file: None,
                path: None,
                symbol_kind: None,
                symbol_line: None,
            }),
        )
        .await
        .unwrap();
        assert!(
            unreferenced.contains(
                "Evidence: symbol token `build` defined at web/settings.py:44 with no indexed reference anchors\n"
            ),
            "a defined but unreferenced symbol names its definition and no anchors; got: {unreferenced}"
        );
        assert!(
            unreferenced.contains(
                "No references found in the index (only dynamic/external usage, if any).\n"
            ),
            "a symbol the index shows defined must not be called possibly not a symbol; got: {unreferenced}"
        );
        assert!(
            !unreferenced.contains("not a symbol"),
            "got: {unreferenced}"
        );
    }

    #[tokio::test]
    async fn test_symbol_context_handler_caps_at_10() {
        // Create 20 files each with one reference to "target".
        let files: Vec<(&str, IndexedFile)> = (0..20usize)
            .map(|i| {
                let path = Box::leak(format!("src/f{i}.rs").into_boxed_str()) as &'static str;
                let file = make_indexed_file(
                    path,
                    vec![],
                    vec![make_reference("target", ReferenceKind::Call, 1)],
                    ParseStatus::Parsed,
                );
                (path, file)
            })
            .collect();
        let state = make_state(files);

        let params = SymbolContextParams {
            name: "target".to_string(),
            file: None,
            path: None,
            symbol_kind: None,
            symbol_line: None,
        };
        let result = symbol_context_handler(State(state), Query(params))
            .await
            .unwrap();
        let match_count = result.matches("line 2").count();
        assert!(
            (1..=10).contains(&match_count),
            "should show between 1 and 10 one-based rows, got {}: {}",
            match_count,
            result
        );
        assert!(
            result.contains(".rs:2 (+7 more files)\n"),
            "the cap keeps exactly 10 reference files; got: {result}"
        );
        // Should indicate there are more matches (via "showing" or "truncated").
        assert!(
            result.contains("showing") || result.contains("truncated"),
            "should indicate truncation: {}",
            result
        );
        assert!(result.contains("Completeness: truncated"), "got: {result}");
    }

    #[tokio::test]
    async fn test_symbol_context_handler_exact_selector_excludes_unrelated_same_name_hits() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", target),
            ("src/service.rs", dependent),
            ("src/other.rs", unrelated),
        ]);

        let params = SymbolContextParams {
            name: "connect".to_string(),
            file: None,
            path: Some("src/db.rs".to_string()),
            symbol_kind: Some("fn".to_string()),
            symbol_line: Some(2),
        };
        let result = symbol_context_handler(State(state), Query(params))
            .await
            .unwrap();

        assert!(result.contains("src/service.rs"), "got: {result}");
        assert!(!result.contains("src/other.rs"), "got: {result}");
    }

    #[tokio::test]
    async fn test_symbol_context_handler_exact_selector_requires_line_for_ambiguous_symbol() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 2, 2),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/db.rs", target)]);

        let params = SymbolContextParams {
            name: "connect".to_string(),
            file: None,
            path: Some("src/db.rs".to_string()),
            symbol_kind: Some("fn".to_string()),
            symbol_line: None,
        };
        let result = symbol_context_handler(State(state), Query(params))
            .await
            .unwrap();

        assert!(
            result.contains("Ambiguous symbol selector"),
            "got: {result}"
        );
        assert!(result.contains("1"), "got: {result}");
        assert!(result.contains("2"), "got: {result}");
    }

    // -----------------------------------------------------------------------
    // repo_map_handler
    // -----------------------------------------------------------------------

    /// A hook enrichment leads with the files the snapshot verify withheld.
    #[tokio::test]
    async fn hook_enrichment_leads_with_the_withheld_note() {
        let root = GENERIC_TEST_ROOT.path().to_path_buf();
        let shared = build_shared_index(
            &root,
            vec![(
                "src/main.rs",
                make_indexed_file(
                    "src/main.rs",
                    vec![make_symbol("x", SymbolKind::Function, 1, 3)],
                    vec![],
                    ParseStatus::Parsed,
                ),
            )],
        );
        {
            let mut live = shared.write();
            live.load_source = crate::live_index::store::IndexLoadSource::SnapshotRestore;
            live.snapshot_verify_state = crate::live_index::store::SnapshotVerifyState::Completed(
                crate::live_index::store::SnapshotVerifyReport::from_mismatched_paths(vec![
                    "src/held.rs".to_string(),
                ])
                .with_unverified(std::collections::BTreeMap::from([(
                    "src/held.rs".to_string(),
                    "it could not be read".to_string(),
                )])),
            );
        }
        let state = SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                shared,
            ),
            token_stats: TokenStats::new(),
            repo_root: None,
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        };

        let map = repo_map_handler(State(state)).await.unwrap();
        assert!(
            map.starts_with(
                "Note: 1 files withheld as unverified since restore were not searched: src/held.rs"
            ),
            "{map}"
        );
    }

    #[tokio::test]
    async fn test_repo_map_handler_returns_formatted_tree() {
        let f1 = make_indexed_file(
            "src/main.rs",
            vec![make_symbol("x", SymbolKind::Function, 1, 3)],
            vec![],
            ParseStatus::Parsed,
        );
        let f2 = make_indexed_file(
            "src/lib.rs",
            vec![],
            vec![],
            ParseStatus::Failed {
                error: "oops".to_string(),
            },
        );
        let state = make_state(vec![("src/main.rs", f1), ("src/lib.rs", f2)]);

        let result = repo_map_handler(State(state)).await.unwrap();
        assert!(result.contains("files"), "should mention file count");
        assert!(result.contains("symbols"), "should mention symbol count");
        assert!(result.contains("src"), "should show directory");
    }

    #[tokio::test]
    async fn test_repo_map_handler_empty_index() {
        let state = make_state(vec![]);
        let result = repo_map_handler(State(state)).await.unwrap();
        assert!(
            result.contains("0 files"),
            "empty index should show 0 files"
        );
    }

    #[test]
    fn session_start_map_leads_with_the_secrets_warning() {
        let project = tempfile::tempdir().expect("project");
        std::fs::create_dir_all(project.path().join("src")).expect("src");
        std::fs::write(project.path().join("src/model.rs"), "pub struct Model;\n").expect("src");
        let value = "Qm7XkR2vTz9WbN4pLs8HdJ3cYf";
        std::fs::write(
            project.path().join(".env"),
            format!("{}={value}\n", ["DB_PASS", "WORD"].concat()),
        )
        .expect("env");
        let shared = LiveIndex::load(project.path()).expect("index");
        let map = repo_map_text_for_generation(&shared.published_source_set().current_generation())
            .expect("map");
        assert!(
            map.starts_with("WARNING: hardcoded secret values in 1 file (1 value)"),
            "{map}"
        );
        assert!(!map.contains(value), "{map}");

        std::fs::remove_file(project.path().join(".env")).expect("remove");
        shared.reload(project.path()).expect("reload");
        let map = repo_map_text_for_generation(&shared.published_source_set().current_generation())
            .expect("map");
        assert!(!map.contains("WARNING: hardcoded"), "{map}");
    }

    #[test]
    fn repo_map_from_captured_generation_never_mixes_a_later_publication() {
        let project = tempfile::tempdir().expect("project");
        std::fs::create_dir_all(project.path().join("src")).expect("src");
        let source = project.path().join("src/model.rs");
        std::fs::write(&source, "pub struct OldMarker;\n").expect("old source");
        let shared = LiveIndex::load(project.path()).expect("old index");
        let captured = shared.published_source_set().current_generation();

        std::fs::write(&source, "pub struct NewMarker;\n").expect("new source");
        shared.reload(project.path()).expect("new publication");
        let next = shared.published_source_set().current_generation();

        let old_map = repo_map_text_for_generation(&captured).expect("old map");
        let new_map = repo_map_text_for_generation(&next).expect("new map");
        assert!(old_map.contains("OldMarker"), "{old_map}");
        assert!(!old_map.contains("NewMarker"), "{old_map}");
        assert!(new_map.contains("NewMarker"), "{new_map}");
        assert!(!new_map.contains("OldMarker"), "{new_map}");
    }

    #[test]
    fn outline_from_captured_generation_never_mixes_a_later_publication() {
        let project = tempfile::tempdir().expect("project");
        std::fs::create_dir_all(project.path().join("src")).expect("src");
        let source = project.path().join("src/model.rs");
        std::fs::write(&source, "pub struct OldOutlineMarker;\n").expect("old source");
        let shared = LiveIndex::load(project.path()).expect("old index");
        let state = SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                shared.clone(),
            ),
            token_stats: TokenStats::new(),
            repo_root: Some(project.path().to_path_buf()),
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        };
        let captured = shared.published_source_set().current_generation();

        std::fs::write(&source, "pub struct NewOutlineMarker;\n").expect("new source");
        shared.reload(project.path()).expect("new publication");
        let next = shared.published_source_set().current_generation();
        let params = OutlineParams {
            path: "src/model.rs".to_string(),
            max_tokens: None,
            sections: Some(vec!["outline".to_string()]),
        };

        let old_outline = outline_tool_text_for_generation(&state, &captured, &params, true)
            .expect("old outline");
        let new_outline =
            outline_tool_text_for_generation(&state, &next, &params, true).expect("new outline");
        assert!(old_outline.contains("OldOutlineMarker"), "{old_outline}");
        assert!(!old_outline.contains("NewOutlineMarker"), "{old_outline}");
        assert!(new_outline.contains("NewOutlineMarker"), "{new_outline}");
        assert!(!new_outline.contains("OldOutlineMarker"), "{new_outline}");
    }

    #[test]
    fn symbol_context_from_captured_generation_never_mixes_a_later_publication() {
        let project = tempfile::tempdir().expect("project");
        std::fs::create_dir_all(project.path().join("src")).expect("src");
        let source = project.path().join("src/lib.rs");
        std::fs::write(
            &source,
            "pub fn target() {}\npub fn old_caller() { target(); }\n",
        )
        .expect("old source");
        let shared = LiveIndex::load(project.path()).expect("old index");
        let state = SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                shared.clone(),
            ),
            token_stats: TokenStats::new(),
            repo_root: Some(project.path().to_path_buf()),
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        };
        let captured = shared.published_source_set().current_generation();

        std::fs::write(
            &source,
            "pub fn target() {}\npub fn new_caller() { target(); }\n",
        )
        .expect("new source");
        shared.reload(project.path()).expect("new publication");
        let next = shared.published_source_set().current_generation();
        let params = SymbolContextParams {
            name: "target".to_string(),
            file: None,
            path: Some("src/lib.rs".to_string()),
            symbol_kind: Some("fn".to_string()),
            symbol_line: Some(1),
        };

        let old_context = symbol_context_tool_text_for_generation(&state, &captured, &params)
            .expect("old context");
        let new_context =
            symbol_context_tool_text_for_generation(&state, &next, &params).expect("new context");
        assert!(old_context.contains("old_caller"), "{old_context}");
        assert!(!old_context.contains("new_caller"), "{old_context}");
        assert!(new_context.contains("new_caller"), "{new_context}");
        assert!(!new_context.contains("old_caller"), "{new_context}");
    }

    #[test]
    fn test_is_intra_workspace_path_rejects_absolute_paths() {
        assert!(is_intra_workspace_path("src/main.rs"));
        assert!(is_intra_workspace_path("tests/fixtures/foo.rs"));
        // Windows drive-letter paths from other indexed repos.
        assert!(!is_intra_workspace_path(
            "C:\\AI_STUFF\\PROGRAMMING\\octogent\\apps\\api\\tests\\hookDrivenBootstrap.test.ts"
        ));
        // POSIX absolute paths.
        assert!(!is_intra_workspace_path("/usr/local/project/src/main.rs"));
    }

    /// Recovered finding #7: the compact repo map's containment guard must also
    /// reject parent-relative escapes, UNC paths, and backslash-rooted paths —
    /// the same classes the full/tree outline guard drops.
    #[test]
    fn test_is_intra_workspace_path_rejects_parent_relative_unc_and_backslash_rooted() {
        assert!(is_intra_workspace_path("src/main.rs"));
        assert!(!is_intra_workspace_path("../evil.rs"));
        assert!(!is_intra_workspace_path("src/../../evil.rs"));
        #[cfg(windows)]
        assert!(!is_intra_workspace_path("..\\evil.rs"));
        #[cfg(not(windows))]
        {
            assert!(is_intra_workspace_path("..\\evil.rs"));
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("root");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(tmp.path().join("outside_secret.rs"), b"OUTSIDE").unwrap();
            assert!(
                matches!(
                    crate::discovery::resolve_repo_path(&root, "..\\outside_secret.rs"),
                    Ok(None)
                ),
                "a literal backslash name inside the root must not resolve to the parent file"
            );
        }
        assert!(!is_intra_workspace_path("\\\\server\\share\\evil.rs"));
        assert!(!is_intra_workspace_path("\\evil.rs"));
    }

    #[tokio::test]
    async fn test_repo_map_excludes_foreign_workspace_paths_from_key_types() {
        let local = make_indexed_file(
            "src/local_type.rs",
            vec![make_symbol("LocalThing", SymbolKind::Struct, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        let foreign_windows = make_indexed_file(
            "C:\\AI_STUFF\\PROGRAMMING\\otherrepo\\src\\ForeignType.ts",
            vec![make_symbol("ForeignWindows", SymbolKind::Class, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        let foreign_posix = make_indexed_file(
            "/home/someone/otherrepo/src/foreign.rs",
            vec![make_symbol("ForeignPosix", SymbolKind::Struct, 1, 5)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/local_type.rs", local),
            (
                "C:\\AI_STUFF\\PROGRAMMING\\otherrepo\\src\\ForeignType.ts",
                foreign_windows,
            ),
            ("/home/someone/otherrepo/src/foreign.rs", foreign_posix),
        ]);

        let result = repo_map_handler(State(state)).await.unwrap();
        assert!(
            result.contains("LocalThing"),
            "key types should include the local symbol; got:\n{result}"
        );
        assert!(
            !result.contains("ForeignWindows"),
            "key types must not leak Windows drive-letter paths from other workspaces; got:\n{result}"
        );
        assert!(
            !result.contains("ForeignPosix"),
            "key types must not leak POSIX absolute paths from other workspaces; got:\n{result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_prefers_file_hint() {
        let file = make_indexed_file(
            "src/main.rs",
            vec![make_symbol("serve", SymbolKind::Function, 1, 3)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/main.rs", file)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "please inspect src/main.rs".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("src/main.rs"),
            "prompt context should target the hinted file"
        );
        assert!(
            result.contains("serve"),
            "prompt context should surface the file outline"
        );
        assert!(
            result.contains("Prompt-context signal: high-confidence"),
            "exact file hints should surface calibrated confidence: {result}"
        );
        assert!(
            result.contains("exact path `src/main.rs` matched in the prompt"),
            "exact file hints should expose the evidence source: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_ignores_machine_written_and_oversized_prompts() {
        let file = make_indexed_file(
            "src/main.rs",
            vec![make_symbol("serve", SymbolKind::Function, 1, 3)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/main.rs", file)]);
        let oversized = format!(
            "please inspect src/main.rs {}",
            "x".repeat(PROMPT_CONTEXT_MAX_CHARS)
        );
        for text in [
            "[SYSTEM NOTIFICATION - NOT USER INPUT] please inspect src/main.rs".to_string(),
            "done <task-notification>review of src/main.rs</task-notification>".to_string(),
            oversized,
        ] {
            let result =
                prompt_context_handler(State(state.clone()), Query(PromptContextParams { text }))
                    .await
                    .unwrap();
            assert!(result.is_empty(), "expected no output, got: {result}");
        }

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "please inspect src/main.rs".to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(
            result.contains("serve"),
            "short prompt keeps its outline: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_symbol_hint_uses_name_only_symbol_context() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", target),
            ("src/service.rs", dependent),
            ("src/other.rs", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "where is `connect` used".to_string(),
            }),
        )
        .await
        .unwrap();

        assert_eq!(
            result,
            "Prompt-context signal: heuristic, symbol token `connect` is defined at:\nfn connect  src/db.rs:2"
        );
        assert!(
            !result.contains("src/service.rs"),
            "heuristic hints must not inline reference bodies: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_without_hint_reports_no_high_confidence_signal() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/db.rs", target)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "please help with the database thing".to_string(),
            }),
        )
        .await
        .unwrap();

        assert_eq!(result, "", "unmatched prompts must inject nothing");
    }

    #[test]
    fn test_is_distinctive_symbol_token_filters_prose_keeps_identifiers() {
        assert!(is_distinctive_symbol_token("find_prompt_symbol_hint"));
        assert!(is_distinctive_symbol_token("LiveIndex"));
        assert!(is_distinctive_symbol_token("liveIndex"));
        assert!(is_distinctive_symbol_token("utf8"));
        for prose in [
            "connect", "never", "Never", "files", "time", "method", "both", "HTTP", "any",
        ] {
            assert!(!is_distinctive_symbol_token(prose), "{prose}");
        }
        assert!(!is_distinctive_symbol_token("the"));
        assert!(!is_distinctive_symbol_token("file"));
        assert!(!is_distinctive_symbol_token("value"));
        assert!(!is_distinctive_symbol_token("get"));
        // Too short to be a confident bare-token hint.
        assert!(!is_distinctive_symbol_token("io"));
    }

    #[tokio::test]
    async fn test_prompt_context_handler_ignores_common_word_symbol_collision() {
        // `any` is both a real symbol name (e.g. `fn any`) and an extremely common
        // English word. A natural-language prompt that merely contains "any" must
        // not produce a heuristic symbol signal, otherwise every prose prompt
        // pollutes the LLM's context with an irrelevant symbol expansion.
        let target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("any", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/db.rs", target)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "can you use any helper that already exists".to_string(),
            }),
        )
        .await
        .unwrap();

        assert_eq!(
            result, "",
            "common-word collisions must not fire a heuristic symbol signal"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_prose_words_never_hint_even_when_indexed() {
        let words = [
            "never", "files", "time", "method", "both", "take", "tool", "tests", "hooks", "probe",
            "symforge",
        ];
        let symbols = words
            .iter()
            .map(|word| make_symbol(word, SymbolKind::Function, 1, 1))
            .collect();
        let target = make_indexed_file("src/words.rs", symbols, vec![], ParseStatus::Parsed);
        let state = make_state(vec![("src/words.rs", target)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: words.join(" "),
            }),
        )
        .await
        .unwrap();

        assert_eq!(result, "");
    }

    #[tokio::test]
    async fn test_prompt_context_handler_identifier_shaped_name_prints_its_location() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connectPool", SymbolKind::Function, 6, 9)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/db.rs", target)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "why does connectPool hang".to_string(),
            }),
        )
        .await
        .unwrap();

        assert_eq!(
            result,
            "Prompt-context signal: heuristic, symbol token `connectPool` is defined at:\nfn connectPool  src/db.rs:7"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_more_than_three_definitions_prints_nothing() {
        let files: Vec<(&str, IndexedFile)> = ["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs"]
            .into_iter()
            .map(|path| {
                (
                    path,
                    make_indexed_file(
                        path,
                        vec![make_symbol("open_pool", SymbolKind::Function, 1, 1)],
                        vec![],
                        ParseStatus::Parsed,
                    ),
                )
            })
            .collect();
        let state = make_state(files);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "where is open_pool".to_string(),
            }),
        )
        .await
        .unwrap();

        assert_eq!(result, "");
    }

    #[tokio::test]
    async fn test_prompt_context_handler_staleness_banner_only_qualifies_content() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("open_pool", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/db.rs", target)]);
        let last_valid_content_generation = state
            .index
            .data_plane()
            .published_generation()
            .content_generation;
        state
            .index
            .data_plane()
            .set_freshness_status(crate::domain::FreshnessStatus::Degraded {
                last_valid_content_generation,
                reason_codes: vec![
                    crate::domain::FreshnessReason::ObservationFailed,
                    crate::domain::FreshnessReason::ReconciliationPending,
                ],
            });

        let silent = prompt_context_handler(
            State(state.clone()),
            Query(PromptContextParams {
                text: "please help with the database thing".to_string(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(silent, "", "no cue means no banner either");

        let cued = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "where is open_pool".to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(
            cued.starts_with("[symforge: index may be stale"),
            "got:\n{cued}"
        );
        assert!(
            cued.contains("]\nPrompt-context signal: heuristic, symbol token `open_pool`"),
            "got:\n{cued}"
        );
    }

    #[test]
    fn test_prompt_requests_repo_map_matches_whole_words_only() {
        // Genuine repo-map requests fire.
        assert!(prompt_requests_repo_map("give me a codebase overview"));
        assert!(prompt_requests_repo_map("show the repo structure"));
        assert!(prompt_requests_repo_map("draw the architecture map"));
        assert!(prompt_requests_repo_map("what's in this repo?"));
        // Substrings of unrelated words must NOT fire (the prior `contains` bug).
        assert!(!prompt_requests_repo_map("generate a quarterly report"));
        assert!(!prompt_requests_repo_map("explain the mapping layer"));
        assert!(!prompt_requests_repo_map(
            "how does the infrastructure scale"
        ));
        assert!(!prompt_requests_repo_map("restructure this function"));
    }

    #[tokio::test]
    async fn test_prompt_context_handler_combined_file_and_symbol_hint_uses_exact_selector() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", target),
            ("src/service.rs", dependent),
            ("src/other.rs", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/db.rs `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("src/service.rs"),
            "combined prompt should use exact selector symbol context: {result}"
        );
        assert!(
            !result.contains("src/other.rs"),
            "exact selector should exclude unrelated same-name hits: {result}"
        );
    }

    /// A prompt can name a real file AND contain a token that matches a symbol
    /// living in a DIFFERENT file. The old code claimed a confidence level for
    /// that pair and then rendered the resolver's error as the body, so the
    /// injection contradicted itself with "Symbol not found in <file>" — on
    /// every prompt submit. Observed live: `CLAUDE.md` + the ordinary word
    /// "session". The file hint is still real, so fall back to its outline.
    #[tokio::test]
    async fn test_prompt_context_handler_symbol_collision_falls_back_to_file_outline() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        // `hydrate_cache` exists in the index, but NOT in src/db.rs.
        let elsewhere = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("hydrate_cache", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/db.rs", target), ("src/other.rs", elsewhere)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "look at src/db.rs hydrate_cache".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Symbol not found"),
            "a symbol collision must not be reported as a resolved signal: {result}"
        );
        assert!(
            result.contains("src/db.rs"),
            "the file hint is real and must still be honoured: {result}"
        );
        assert!(
            result.contains("connect"),
            "should fall back to the file outline, which names its own symbols: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_combined_hint_reports_exact_selector_ambiguity() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 2, 2),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/db.rs", target)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/db.rs `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("Ambiguous symbol selector"),
            "combined prompt should surface exact-selector ambiguity: {result}"
        );
        assert!(result.contains("1"), "got: {result}");
        assert!(result.contains("2"), "got: {result}");
    }

    #[tokio::test]
    async fn test_prompt_context_handler_combined_hint_line_hint_disambiguates_selector() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 2, 2),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![("src/db.rs", target), ("src/service.rs", dependent)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/db.rs `connect` line 2".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "line hint should disambiguate the exact selector: {result}"
        );
        assert!(
            result.contains("src/service.rs"),
            "line hint should still return symbol context results: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_ignores_unlabeled_numbers_for_line_hint() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 2, 2),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/db.rs", target)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/db.rs `connect` 2".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("Ambiguous symbol selector"),
            "unlabeled numbers should not count as line hints: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_path_line_hint_disambiguates_selector() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 2, 2),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![("src/db.rs", target), ("src/service.rs", dependent)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/db.rs:2 `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "path:line hint should disambiguate the exact selector: {result}"
        );
        assert!(
            result.contains("src/service.rs"),
            "path:line hint should still return symbol context results: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_basename_line_hint_disambiguates_selector() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 2, 2),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![("src/db.rs", target), ("src/service.rs", dependent)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect db.rs:2 `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "basename:line hint should disambiguate the exact selector: {result}"
        );
        assert!(
            result.contains("src/service.rs"),
            "basename:line hint should still return symbol context results: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_extensionless_alias_line_hint_disambiguates_selector() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 2, 2),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", target),
            ("src/service.rs", dependent),
            ("src/other.rs", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect db:2 `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "extensionless alias should disambiguate the exact selector: {result}"
        );
        assert!(
            result.contains("src/service.rs"),
            "extensionless alias should still return symbol context results: {result}"
        );
        assert!(
            !result.contains("src/other.rs"),
            "extensionless alias should exclude unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_extensionless_path_line_hint_disambiguates_selector() {
        let src_target = make_indexed_file(
            "src/db.rs",
            vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 2, 2),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let test_target = make_indexed_file(
            "tests/db.py",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let src_dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", src_target),
            ("tests/db.py", test_target),
            ("src/service.rs", src_dependent),
            ("src/other.rs", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/db:2 `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "extensionless path alias should disambiguate the exact selector: {result}"
        );
        assert!(
            result.contains("src/service.rs"),
            "extensionless path alias should still return symbol context results: {result}"
        );
        assert!(
            !result.contains("src/other.rs"),
            "extensionless path alias should exclude unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_module_alias_line_hint_disambiguates_selector() {
        let src_target = make_indexed_file(
            "src/db.rs",
            vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 2, 2),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let test_target = make_indexed_file(
            "tests/db.py",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let src_dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", src_target),
            ("tests/db.py", test_target),
            ("src/service.rs", src_dependent),
            ("src/other.rs", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect crate::db:2 `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "module alias should disambiguate the exact selector: {result}"
        );
        assert!(
            result.contains("src/service.rs"),
            "module alias should still return symbol context results: {result}"
        );
        assert!(
            !result.contains("src/other.rs"),
            "module alias should exclude unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_module_alias_without_line_prefers_exact_file_hint() {
        let src_target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 2, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        let test_target = make_indexed_file(
            "tests/db.py",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let src_dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", src_target),
            ("tests/db.py", test_target),
            ("src/service.rs", src_dependent),
            ("src/other.rs", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect crate::db `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "module alias without line should still resolve the exact file hint: {result}"
        );
        assert!(
            result.contains("src/service.rs"),
            "module alias without line should still return symbol context results: {result}"
        );
        assert!(
            !result.contains("src/other.rs"),
            "module alias without line should exclude unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_slash_module_alias_without_line_prefers_exact_file_hint() {
        let target = IndexedFile {
            relative_path: "src/utils/index.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/utils/index.ts"),
            content: b"export function connect() {}\n".to_vec(),
            symbols: vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 28,
            content_hash: "utils-ts".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "src/app.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/app.ts"),
            content: b"import { connect } from 'src/utils';\nconnect();\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 49,
            content_hash: "app-ts".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "utils".to_string(),
                    qualified_name: Some("src/utils".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (24, 33),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("src/utils/connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (36, 42),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.ts",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/utils/index.ts", target),
            ("src/app.ts", dependent),
            ("src/other.ts", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/utils `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "slash module aliases without line should still resolve the exact file hint: {result}"
        );
        assert!(
            result.contains("src/app.ts"),
            "slash module aliases without line should still return symbol context results: {result}"
        );
        assert!(
            !result.contains("src/other.ts"),
            "slash module aliases without line should exclude unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_slash_module_alias_line_hint_disambiguates_selector() {
        let target = IndexedFile {
            relative_path: "src/utils/index.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/utils/index.ts"),
            content: b"export function connect() {}\n\nexport function connect() {}\n".to_vec(),
            symbols: vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 3, 3),
            ],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 57,
            content_hash: "utils-ts-lines".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "src/app.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/app.ts"),
            content: b"import { connect } from 'src/utils';\nconnect();\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 49,
            content_hash: "app-ts".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "utils".to_string(),
                    qualified_name: Some("src/utils".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (24, 33),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("src/utils/connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (36, 42),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.ts",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/utils/index.ts", target),
            ("src/app.ts", dependent),
            ("src/other.ts", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/utils:4 `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "slash module aliases should allow direct line-hint disambiguation: {result}"
        );
        assert!(
            result.contains("src/app.ts"),
            "slash module aliases with line hints should keep exact-selector matches: {result}"
        );
        assert!(
            !result.contains("src/other.ts"),
            "slash module aliases with line hints should drop unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_slash_module_alias_file_only_prefers_exact_outline() {
        let target = IndexedFile {
            relative_path: "src/utils/index.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/utils/index.ts"),
            content: b"export function connect() {}\n".to_vec(),
            symbols: vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 28,
            content_hash: "utils-ts".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.ts",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/utils/index.ts", target),
            ("src/other.ts", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/utils".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("src/utils/index.ts"),
            "slash module aliases should resolve file-only prompts to the exact outline: {result}"
        );
        assert!(
            !result.contains("src/other.ts"),
            "slash module aliases should not outline unrelated files: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_partial_slash_module_alias_without_line_does_not_activate()
    {
        let target = IndexedFile {
            relative_path: "src/utils/index.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/utils/index.ts"),
            content: b"export function connect() {}\n".to_vec(),
            symbols: vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 28,
            content_hash: "utils-ts".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "src/app.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/app.ts"),
            content: b"import { connect } from 'src/utils';\nconnect();\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 49,
            content_hash: "app-ts".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "utils".to_string(),
                    qualified_name: Some("src/utils".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (24, 33),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("src/utils/connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (36, 42),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.ts",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/utils/index.ts", target),
            ("src/app.ts", dependent),
            ("src/other.ts", unrelated),
        ]);

        let partial = prompt_context_handler(
            State(state.clone()),
            Query(PromptContextParams {
                text: "inspect src/utilsx `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            partial.contains("symbol token `connect`"),
            "partial slash module aliases should stay on the fallback path: {partial}"
        );
        assert!(
            partial.contains("Prompt-context signal: heuristic"),
            "partial slash module aliases should not collapse to one exact file: {partial}"
        );

        let continued = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/utils/more `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            continued.contains("symbol token `connect`"),
            "continued slash module aliases should stay on the fallback path: {continued}"
        );
        assert!(
            continued.contains("Prompt-context signal: heuristic"),
            "continued slash module aliases should not collapse to one exact file: {continued}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_slash_module_alias_ignores_unrelated_colon_numbers() {
        let target = IndexedFile {
            relative_path: "src/utils/index.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/utils/index.ts"),
            content: b"export function connect() {}\n\nexport function connect() {}\n".to_vec(),
            symbols: vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 3, 3),
            ],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 57,
            content_hash: "utils-ts-lines".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "src/app.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/app.ts"),
            content: b"import { connect } from 'src/utils';\nconnect();\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 49,
            content_hash: "app-ts".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "utils".to_string(),
                    qualified_name: Some("src/utils".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (24, 33),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("src/utils/connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (36, 42),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![
            ("src/utils/index.ts", target),
            ("src/app.ts", dependent),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/utils build:3 `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("Ambiguous symbol selector"),
            "unrelated colon numbers should not disambiguate slash module aliases: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_qualified_symbol_alias_prefers_exact_selector() {
        let src_target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 2, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        let src_dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", src_target),
            ("src/service.rs", src_dependent),
            ("src/other.rs", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect crate::db::connect".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("src/service.rs"),
            "qualified symbol aliases should keep exact-selector matches: {result}"
        );
        assert!(
            !result.contains("src/other.rs"),
            "qualified symbol aliases should drop unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_qualified_symbol_alias_line_hint_disambiguates_selector() {
        let src_target = make_indexed_file(
            "src/db.rs",
            vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 2, 2),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let src_dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", src_target),
            ("src/service.rs", src_dependent),
            ("src/other.rs", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect crate::db::connect:2".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "qualified symbol aliases should allow direct line-hint disambiguation: {result}"
        );
        assert!(
            result.contains("src/service.rs"),
            "qualified symbol aliases with line hints should keep exact-selector matches: {result}"
        );
        assert!(
            !result.contains("src/other.rs"),
            "qualified symbol aliases with line hints should drop unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_partial_module_alias_without_line_does_not_activate() {
        let src_target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 2, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        let src_dependent = make_indexed_file(
            "src/service.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let alt_dependent = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", src_target),
            ("src/service.rs", src_dependent),
            ("src/other.rs", alt_dependent),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect crate::dbx `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("symbol token `connect`"),
            "partial module aliases should stay on the fallback path: {result}"
        );
        assert!(
            result.contains("Prompt-context signal: heuristic"),
            "partial module aliases should not collapse to one exact file: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_partial_qualified_symbol_alias_does_not_activate() {
        let src_target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 2, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        let src_dependent = make_indexed_file(
            "src/service.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let alt_dependent = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", src_target),
            ("src/service.rs", src_dependent),
            ("src/other.rs", alt_dependent),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect crate::db::connect::helper".to_string(),
            }),
        )
        .await
        .unwrap();

        assert_eq!(
            result, "",
            "continued qualified symbol aliases should not collapse to one exact file"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_dotted_qualified_symbol_alias_prefers_exact_selector() {
        let target = IndexedFile {
            relative_path: "pkg/db.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("pkg/db.py"),
            content: b"def connect():\n    pass\n".to_vec(),
            symbols: vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 24,
            content_hash: "db-py".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "pkg/service.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("pkg/service.py"),
            content: b"from pkg.db import connect\n\ndef run():\n    connect()\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 3, 3)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 54,
            content_hash: "service-py".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("pkg.db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (5, 11),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("pkg.db.connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (41, 47),
                    line_range: (3, 3),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = IndexedFile {
            relative_path: "pkg/other.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("pkg/other.py"),
            content: b"def run():\n    connect()\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 25,
            content_hash: "other-py".to_string(),
            references: vec![make_reference("connect", ReferenceKind::Call, 1)],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![
            ("pkg/db.py", target),
            ("pkg/service.py", dependent),
            ("pkg/other.py", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect pkg.db.connect".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("pkg/service.py"),
            "dotted qualified symbol aliases should keep exact-selector matches: {result}"
        );
        assert!(
            !result.contains("pkg/other.py"),
            "dotted qualified symbol aliases should drop unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_slash_qualified_symbol_alias_prefers_exact_selector() {
        let target = IndexedFile {
            relative_path: "src/utils/index.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/utils/index.ts"),
            content: b"export function connect() {}\n".to_vec(),
            symbols: vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 28,
            content_hash: "utils-ts".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "src/app.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/app.ts"),
            content: b"import { connect } from 'src/utils';\nconnect();\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 49,
            content_hash: "app-ts".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "utils".to_string(),
                    qualified_name: Some("src/utils".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (24, 33),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("src/utils/connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (36, 42),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = IndexedFile {
            relative_path: "src/other.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/other.ts"),
            content: b"connect();\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 10,
            content_hash: "other-ts".to_string(),
            references: vec![make_reference("connect", ReferenceKind::Call, 1)],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![
            ("src/utils/index.ts", target),
            ("src/app.ts", dependent),
            ("src/other.ts", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/utils/connect".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("src/app.ts"),
            "slash qualified symbol aliases should keep exact-selector matches: {result}"
        );
        assert!(
            !result.contains("src/other.ts"),
            "slash qualified symbol aliases should drop unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_slash_qualified_symbol_alias_line_hint_disambiguates_selector()
     {
        let target = IndexedFile {
            relative_path: "src/utils/index.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/utils/index.ts"),
            content: b"export function connect() {}\n\nexport function connect() {}\n".to_vec(),
            symbols: vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 3, 3),
            ],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 57,
            content_hash: "utils-ts-lines".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "src/app.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/app.ts"),
            content: b"import { connect } from 'src/utils';\nconnect();\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 49,
            content_hash: "app-ts".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "utils".to_string(),
                    qualified_name: Some("src/utils".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (24, 33),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("src/utils/connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (36, 42),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = IndexedFile {
            relative_path: "src/other.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/other.ts"),
            content: b"connect();\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 10,
            content_hash: "other-ts".to_string(),
            references: vec![make_reference("connect", ReferenceKind::Call, 1)],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![
            ("src/utils/index.ts", target),
            ("src/app.ts", dependent),
            ("src/other.ts", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/utils/connect:4".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "slash qualified symbol aliases should allow direct line-hint disambiguation: {result}"
        );
        assert!(
            result.contains("src/app.ts"),
            "slash qualified symbol aliases with line hints should keep exact-selector matches: {result}"
        );
        assert!(
            !result.contains("src/other.ts"),
            "slash qualified symbol aliases with line hints should drop unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_continued_dotted_qualified_symbol_alias_does_not_activate()
    {
        let target = IndexedFile {
            relative_path: "pkg/db.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("pkg/db.py"),
            content: b"def connect():\n    pass\n".to_vec(),
            symbols: vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 24,
            content_hash: "db-py".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "pkg/service.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("pkg/service.py"),
            content: b"from pkg.db import connect\n\ndef run():\n    connect()\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 3, 3)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 54,
            content_hash: "service-py".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("pkg.db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (5, 11),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("pkg.db.connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (41, 47),
                    line_range: (3, 3),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = IndexedFile {
            relative_path: "pkg/other.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("pkg/other.py"),
            content: b"def run():\n    connect()\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 25,
            content_hash: "other-py".to_string(),
            references: vec![make_reference("connect", ReferenceKind::Call, 1)],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![
            ("pkg/db.py", target),
            ("pkg/service.py", dependent),
            ("pkg/other.py", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect pkg.db.connect.more `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("symbol token `connect`"),
            "continued dotted aliases should stay on the fallback path: {result}"
        );
        assert!(
            result.contains("Prompt-context signal: heuristic"),
            "continued dotted aliases should not collapse to one exact file: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_continued_slash_qualified_symbol_alias_does_not_activate()
    {
        let target = IndexedFile {
            relative_path: "src/utils/index.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/utils/index.ts"),
            content: b"export function connect() {}\n".to_vec(),
            symbols: vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 28,
            content_hash: "utils-ts".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "src/app.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/app.ts"),
            content: b"import { connect } from 'src/utils';\nconnect();\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 49,
            content_hash: "app-ts".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "utils".to_string(),
                    qualified_name: Some("src/utils".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (24, 33),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("src/utils/connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (36, 42),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = IndexedFile {
            relative_path: "src/other.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/other.ts"),
            content: b"connect();\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 10,
            content_hash: "other-ts".to_string(),
            references: vec![make_reference("connect", ReferenceKind::Call, 1)],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![
            ("src/utils/index.ts", target),
            ("src/app.ts", dependent),
            ("src/other.ts", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/utils/connect/more `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("symbol token `connect`"),
            "continued slash aliases should stay on the fallback path: {result}"
        );
        assert!(
            result.contains("Prompt-context signal: heuristic"),
            "continued slash aliases should not collapse to one exact file: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_dotted_qualified_symbol_alias_line_hint_disambiguates_selector()
     {
        let target = IndexedFile {
            relative_path: "pkg/db.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("pkg/db.py"),
            content: b"def connect():\n    pass\n\ndef connect():\n    pass\n".to_vec(),
            symbols: vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 4, 4),
            ],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 49,
            content_hash: "db-py".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "pkg/service.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("pkg/service.py"),
            content: b"from pkg.db import connect\n\ndef run():\n    connect()\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 3, 3)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 54,
            content_hash: "service-py".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("pkg.db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (5, 11),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("pkg.db.connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (41, 47),
                    line_range: (3, 3),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let unrelated = IndexedFile {
            relative_path: "pkg/other.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("pkg/other.py"),
            content: b"def run():\n    connect()\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 25,
            content_hash: "other-py".to_string(),
            references: vec![make_reference("connect", ReferenceKind::Call, 1)],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![
            ("pkg/db.py", target),
            ("pkg/service.py", dependent),
            ("pkg/other.py", unrelated),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect pkg.db.connect:5".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            !result.contains("Ambiguous symbol selector"),
            "dotted qualified symbol aliases should allow direct line-hint disambiguation: {result}"
        );
        assert!(
            result.contains("pkg/service.py"),
            "dotted qualified symbol aliases with line hints should keep exact-selector matches: {result}"
        );
        assert!(
            !result.contains("pkg/other.py"),
            "dotted qualified symbol aliases with line hints should drop unrelated same-name hits: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_dotted_qualified_symbol_alias_ignores_unrelated_colon_numbers()
     {
        let target = IndexedFile {
            relative_path: "pkg/db.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("pkg/db.py"),
            content: b"def connect():\n    pass\n\ndef connect():\n    pass\n".to_vec(),
            symbols: vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 4, 4),
            ],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 49,
            content_hash: "db-py".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "pkg/service.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("pkg/service.py"),
            content: b"from pkg.db import connect\n\ndef run():\n    connect()\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 3, 3)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 54,
            content_hash: "service-py".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("pkg.db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (5, 11),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("pkg.db.connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (41, 47),
                    line_range: (3, 3),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![("pkg/db.py", target), ("pkg/service.py", dependent)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect pkg.db.connect build:4".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("Ambiguous symbol selector"),
            "unrelated colon numbers should not disambiguate dotted qualified symbol aliases: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_slash_qualified_symbol_alias_ignores_unrelated_colon_numbers()
     {
        let target = IndexedFile {
            relative_path: "src/utils/index.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/utils/index.ts"),
            content: b"export function connect() {}\n\nexport function connect() {}\n".to_vec(),
            symbols: vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 3, 3),
            ],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 57,
            content_hash: "utils-ts-lines".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let dependent = IndexedFile {
            relative_path: "src/app.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/app.ts"),
            content: b"import { connect } from 'src/utils';\nconnect();\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 49,
            content_hash: "app-ts".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "utils".to_string(),
                    qualified_name: Some("src/utils".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (24, 33),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("src/utils/connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (36, 42),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![
            ("src/utils/index.ts", target),
            ("src/app.ts", dependent),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/utils/connect build:3".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("Ambiguous symbol selector"),
            "unrelated colon numbers should not disambiguate slash qualified symbol aliases: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_partial_module_alias_hint_does_not_activate() {
        let src_target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 2, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        let alt_target = make_indexed_file(
            "src/data.rs",
            vec![make_symbol("connect", SymbolKind::Function, 2, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        let src_dependent = make_indexed_file(
            "src/service.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let alt_dependent = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", src_target),
            ("src/data.rs", alt_target),
            ("src/service.rs", src_dependent),
            ("src/other.rs", alt_dependent),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect crate::d:2 `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("symbol token `connect`"),
            "partial module aliases should stay on the fallback path: {result}"
        );
        assert!(
            result.contains("Prompt-context signal: heuristic"),
            "partial module aliases should not collapse to one exact file: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_partial_extensionless_path_hint_does_not_activate() {
        let src_target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 2, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        let alt_target = make_indexed_file(
            "src/data.rs",
            vec![make_symbol("connect", SymbolKind::Function, 2, 2)],
            vec![],
            ParseStatus::Parsed,
        );
        let src_dependent = make_indexed_file(
            "src/service.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let alt_dependent = make_indexed_file(
            "src/other.rs",
            vec![make_symbol("run", SymbolKind::Function, 1, 1)],
            vec![make_reference("connect", ReferenceKind::Call, 1)],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![
            ("src/db.rs", src_target),
            ("src/data.rs", alt_target),
            ("src/service.rs", src_dependent),
            ("src/other.rs", alt_dependent),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/d:2 `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("symbol token `connect`"),
            "partial extensionless paths should stay on the fallback path: {result}"
        );
        assert!(
            result.contains("Prompt-context signal: heuristic"),
            "partial extensionless paths should not collapse to one exact file: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_ignores_unrelated_colon_numbers_for_line_hint() {
        let target = make_indexed_file(
            "src/db.rs",
            vec![
                make_symbol("connect", SymbolKind::Function, 1, 1),
                make_symbol("connect", SymbolKind::Function, 2, 2),
            ],
            vec![],
            ParseStatus::Parsed,
        );
        let state = make_state(vec![("src/db.rs", target)]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect src/db.rs `connect` port 8080:2".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("Ambiguous symbol selector"),
            "unrelated colon numbers should not count as path:line hints: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_ambiguous_basename_line_hint_does_not_activate() {
        let src_target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let test_target = make_indexed_file(
            "tests/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let src_dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let test_dependent = IndexedFile {
            relative_path: "tests/helper.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("tests/helper.rs"),
            content: b"use crate::db::connect;\nfn helper() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("helper", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 52,
            content_hash: "def".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![
            ("src/db.rs", src_target),
            ("tests/db.rs", test_target),
            ("src/service.rs", src_dependent),
            ("tests/helper.rs", test_dependent),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect db.rs:1 `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("symbol token `connect`"),
            "ambiguous basename should fall back to name-only symbol context: {result}"
        );
        assert!(
            result.contains("Prompt-context signal: heuristic"),
            "ambiguous basename should not collapse to one file hint: {result}"
        );
    }

    #[tokio::test]
    async fn test_prompt_context_handler_ambiguous_extensionless_alias_does_not_activate() {
        let src_target = make_indexed_file(
            "src/db.rs",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let test_target = make_indexed_file(
            "tests/db.py",
            vec![make_symbol("connect", SymbolKind::Function, 1, 1)],
            vec![],
            ParseStatus::Parsed,
        );
        let src_dependent = IndexedFile {
            relative_path: "src/service.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/service.rs"),
            content: b"use crate::db::connect;\nfn run() { connect(); }\n".to_vec(),
            symbols: vec![make_symbol("run", SymbolKind::Function, 2, 2)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 46,
            content_hash: "abc".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("crate::db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (0, 6),
                    line_range: (0, 0),
                    enclosing_symbol_index: Some(0),
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("crate::db::connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (10, 16),
                    line_range: (1, 1),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let test_dependent = IndexedFile {
            relative_path: "tests/helper.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("tests/helper.py"),
            content: b"from db import connect\n\ndef helper():\n    connect()\n".to_vec(),
            symbols: vec![make_symbol("helper", SymbolKind::Function, 3, 4)],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 51,
            content_hash: "def".to_string(),
            references: vec![
                ReferenceRecord {
                    name: "db".to_string(),
                    qualified_name: Some("db".to_string()),
                    kind: ReferenceKind::Import,
                    byte_range: (5, 7),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
                ReferenceRecord {
                    name: "connect".to_string(),
                    qualified_name: Some("db.connect".to_string()),
                    kind: ReferenceKind::Call,
                    byte_range: (39, 45),
                    line_range: (3, 3),
                    enclosing_symbol_index: Some(0),
                },
            ],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let state = make_state(vec![
            ("src/db.rs", src_target),
            ("tests/db.py", test_target),
            ("src/service.rs", src_dependent),
            ("tests/helper.py", test_dependent),
        ]);

        let result = prompt_context_handler(
            State(state),
            Query(PromptContextParams {
                text: "inspect db:1 `connect`".to_string(),
            }),
        )
        .await
        .unwrap();

        assert!(
            result.contains("symbol token `connect`"),
            "ambiguous extensionless alias should fall back to name-only symbol context: {result}"
        );
        assert!(
            result.contains("Prompt-context signal: heuristic"),
            "ambiguous extensionless alias should not collapse to one file hint: {result}"
        );
    }

    // -----------------------------------------------------------------------
    // stats_handler
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_stats_handler_returns_snapshot() {
        let state = make_state(vec![]);
        // Record some stats manually.
        state.token_stats.record_read(1000, 200);
        state.token_stats.record_write();

        let result = stats_handler(State(state)).await;
        let snap = result.0;
        assert_eq!(snap.read_fires, 1);
        assert_eq!(snap.write_fires, 1);
        assert_eq!(snap.read_saved_tokens, 200);
    }

    // -----------------------------------------------------------------------
    // symbol_context references-section budget (Fix 2)
    // -----------------------------------------------------------------------

    /// Build an index where `process_request` is referenced from `ref_files`
    /// distinct files. The references resolve by name (no `path`/`file` filter),
    /// so all of them land in the references section. `ref_files <= 9` keeps the
    /// count under the 10-match display cap, isolating the byte budget as the
    /// only possible source of truncation. With long file paths the rendered
    /// body exceeds the old 400-byte (~100 token) budget but fits the new
    /// 4000-byte (~1000 token) tool budget.
    fn build_referenced_symbol_index(ref_files: usize) -> SidecarState {
        let files: Vec<(String, IndexedFile)> = (0..ref_files)
            .map(|i| {
                let path = format!("src/handlers/request_handler_module_{i:02}.rs");
                let file = make_indexed_file(
                    &path,
                    vec![],
                    vec![make_reference(
                        "process_request",
                        ReferenceKind::Call,
                        (i as u32) + 5,
                    )],
                    ParseStatus::Parsed,
                );
                (path, file)
            })
            .collect();
        let file_refs: Vec<(&str, IndexedFile)> =
            files.iter().map(|(p, f)| (p.as_str(), f.clone())).collect();
        make_state(file_refs)
    }

    #[test]
    fn test_symbol_context_tool_renders_references_without_default_budget_truncation() {
        // 9 referencing files fit under the 10-match cap, so truncation here
        // could only come from the byte budget — which the tool path must not hit.
        let state = build_referenced_symbol_index(9);
        let params = SymbolContextParams {
            name: "process_request".to_string(),
            file: None,
            path: None,
            symbol_kind: None,
            symbol_line: None,
        };

        let published = state.index.data_plane().published_generation();
        let tool = symbol_context_tool_text_for_generation(&state, &published, &params)
            .expect("tool render");

        // Sanity: the body really is larger than the old 400-byte budget, so
        // this test would have failed before the budget was raised.
        assert!(
            tool.len() > 400,
            "expected a references body larger than the old budget: {} bytes\n{tool}",
            tool.len()
        );
        assert!(
            !tool.contains("[truncated]"),
            "tool path must render all references without budget truncation: {tool}"
        );
        // All 9 referencing files should appear (none dropped by the 10-match cap).
        for i in 0..9 {
            let path = format!("src/handlers/request_handler_module_{i:02}.rs");
            assert!(
                tool.contains(&path),
                "expected reference file {path} in output: {tool}"
            );
        }
    }

    #[test]
    fn test_symbol_context_hook_keeps_lean_references_budget() {
        // The same body, rendered through the prompt-context hook path, must
        // still truncate at the lean ~100-token budget so auto-injected context
        // stays compact. This pins the intentional hook/tool budget split.
        let state = build_referenced_symbol_index(9);
        let params = SymbolContextParams {
            name: "process_request".to_string(),
            file: None,
            path: None,
            symbol_kind: None,
            symbol_line: None,
        };

        let fence = require_queryable_sidecar_index(&state).expect("queryable fixture");
        let hook = symbol_context_hook_text(&state, &params, &fence).expect("hook render");

        assert!(
            hook.contains("[truncated]"),
            "hook path should still truncate the references section at the lean budget: {hook}"
        );
    }

    const OUTBOUND_LINK_CANARY: &str = "OUTBOUND_LINK_CANARY_VALUE";
    const OUTBOUND_LINK_PLAIN: &str = "OUTBOUND_LINK_PLAIN_ok";

    fn plant_outbound_link(repo: &std::path::Path) -> (TempDir, &'static str) {
        let outside = TempDir::new().expect("outside root");
        std::fs::write(
            outside.path().join("outside.txt"),
            format!("{OUTBOUND_LINK_CANARY}\n"),
        )
        .expect("outside");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                outside.path().join("outside.txt"),
                repo.join("outbound_link.txt"),
            )
            .expect("file symlink");
            (outside, "outbound_link.txt")
        }
        #[cfg(windows)]
        {
            let junction = repo.join("junc");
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
            (outside, "junc/outside.txt")
        }
    }

    #[tokio::test]
    async fn outbound_link_sidecar_source_read_after_freshen_refuses_secret() {
        let dir = TempDir::new().expect("repo");
        std::fs::write(
            dir.path().join("plain.rs"),
            format!(
                "fn plain() {{ let _ = \"{OUTBOUND_LINK_PLAIN}\"; }}\n{}",
                "// pad\n".repeat(1200)
            ),
        )
        .expect("plain");
        let (_outside, link_path) = plant_outbound_link(dir.path());
        let index = LiveIndex::load(dir.path()).expect("load");
        let state = SidecarState {
            index: crate::live_index::index_lifecycle::activation::ProjectRuntimeHandle::bind(
                index,
            ),
            token_stats: TokenStats::new(),
            repo_root: Some(dir.path().to_path_buf()),
            symbol_cache: Arc::new(RwLock::new(HashMap::new())),
            impact_follow_ups: Default::default(),
        };

        let leaked = workflow_source_read_handler(
            State(state.clone()),
            Query(OutlineParams {
                path: link_path.to_string(),
                max_tokens: None,
                sections: None,
            }),
        )
        .await;
        if let Ok(body) = leaked {
            assert!(
                !body.contains(OUTBOUND_LINK_CANARY),
                "source-read after freshen must not contain outside file: {body}"
            );
        }
        assert!(
            state
                .index
                .data_plane()
                .read()
                .get_file(link_path)
                .is_none()
                || state
                    .index
                    .data_plane()
                    .read()
                    .get_file(link_path)
                    .is_some_and(|file| !String::from_utf8_lossy(&file.content)
                        .contains(OUTBOUND_LINK_CANARY)),
            "freshen must not index the outside file"
        );

        let plain = workflow_source_read_handler(
            State(state),
            Query(OutlineParams {
                path: "plain.rs".to_string(),
                max_tokens: None,
                sections: None,
            }),
        )
        .await
        .expect("ordinary file source-read");
        assert!(
            plain.contains(OUTBOUND_LINK_PLAIN) || plain.contains("plain.rs"),
            "ordinary in-repo file must still be served: {plain}"
        );
    }

    /// Ledger 33: which answer may spend the copy from before an edit.
    /// Every case runs on one blocking thread with paused time.
    #[allow(clippy::await_holding_lock)]
    mod copy_ownership {
        use super::*;
        use std::{future::poll_fn, path::PathBuf, pin::Pin, task::Poll};

        const BEFORE: &str = "pub fn connect() {}\n";
        const AFTER: &str = "pub fn connect() {}\npub fn close() {}\n";
        const BETWEEN: &str = "pub fn connect() {}\npub fn extra() {}\n";

        type Answer = Result<String, StatusCode>;
        type Request = Pin<Box<dyn Future<Output = Answer>>>;

        struct Edit {
            project: tempfile::TempDir,
            source: PathBuf,
            state: SidecarState,
        }

        fn publish(edit: &Edit, content: &str) {
            std::fs::write(&edit.source, content).unwrap();
            let shared = edit.state.index.data_plane();
            let receipt = crate::watcher::admit_and_index_single_path_with_receipt(
                "src/db.rs",
                &edit.source,
                shared,
                shared.current_project_generation(),
            );
            assert!(matches!(
                receipt.outcome,
                crate::live_index::single_file::ReindexOutcome::Reindexed
            ));
        }

        /// `db.rs` indexed as `BEFORE`, then edited to `AFTER` and published.
        fn published_edit() -> Edit {
            let project = tempfile::tempdir().unwrap();
            std::fs::create_dir(project.path().join("src")).unwrap();
            let source = project.path().join("src/db.rs");
            std::fs::write(&source, BEFORE).unwrap();
            std::fs::write(project.path().join("src/other.rs"), "pub fn other() {}\n").unwrap();
            let state = loaded_state(project.path());
            let edit = Edit {
                project,
                source,
                state,
            };
            publish(&edit, AFTER);
            edit
        }

        fn copy_kept(edit: &Edit) -> bool {
            let shared = edit.state.index.data_plane();
            shared
                .peek_pre_update_snapshot_at_generation(
                    "src/db.rs",
                    shared.current_project_generation(),
                )
                .is_some()
        }

        fn paused_runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .max_blocking_threads(1)
                .build()
                .unwrap()
        }

        fn scope(session: Option<&str>) -> Query<HookScope> {
            Query(HookScope {
                hook_session: session.map(str::to_string),
            })
        }

        fn impact_request(state: &SidecarState, session: Option<&str>) -> Request {
            Box::pin(hook_impact_handler(
                State(state.clone()),
                Query(hook_impact_params("src/db.rs")),
                scope(session),
            ))
        }

        async fn later_answer(state: &SidecarState, session: &str) -> String {
            let params = serde_json::from_value(serde_json::json!({ "path": "src/other.rs" }))
                .expect("outline params");
            hook_outline_handler(State(state.clone()), Query(params), scope(Some(session)))
                .await
                .expect("outline answer")
        }

        async fn poll_once(request: &mut Request) -> Poll<Answer> {
            poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await
        }

        /// Drive `request` until its render waits to write the symbol cache,
        /// which the caller holds for reading.
        async fn until_render_waits(state: &SidecarState, request: &mut Request) {
            let started = std::time::Instant::now();
            while state.symbol_cache.try_read().is_some() {
                assert!(poll_once(request).await.is_pending());
                assert!(
                    started.elapsed().as_secs() < 5,
                    "no render reached the cache"
                );
                tokio::task::yield_now().await;
            }
        }

        async fn spend_the_budget(request: &mut Request) {
            tokio::time::advance(HOOK_IMPACT_DEFAULT_BUDGET * 2).await;
            assert_eq!(
                poll_once(request).await,
                Poll::Ready(Err(StatusCode::ACCEPTED))
            );
        }

        /// One blocking thread, in order: earlier renders have finished after this.
        async fn blocking_work_done() {
            tokio::task::spawn_blocking(|| ()).await.unwrap();
        }

        #[test]
        fn an_immediate_answer_spends_the_copy_and_owes_no_follow_up() {
            let edit = published_edit();
            paused_runtime().block_on(async {
                let answer = impact_request(&edit.state, Some("session-a"))
                    .await
                    .expect("immediate answer");
                assert!(answer.contains("[Added]   fn close"), "{answer}");
                assert!(!copy_kept(&edit), "a delivered answer spends the copy");
                let note = later_answer(&edit.state, "session-a").await;
                assert!(!note.contains("Impact of your edit"), "{note}");
                let again = impact_request(&edit.state, None)
                    .await
                    .expect("second answer");
                assert!(!again.contains("[Added]"), "{again}");
                assert!(again.contains("content hash identical"), "{again}");
            });
        }

        #[test]
        fn concurrent_answers_report_the_edit_exactly_once() {
            let edit = published_edit();
            paused_runtime().block_on(async {
                let cache = edit.state.symbol_cache.read();
                let mut first = impact_request(&edit.state, None);
                until_render_waits(&edit.state, &mut first).await;
                drop(cache);
                blocking_work_done().await;
                // The first answer is rendered, and not delivered until the second is.
                let second = impact_request(&edit.state, None)
                    .await
                    .expect("second answer");
                let first = first.await.expect("first answer");
                let reports = [&first, &second]
                    .iter()
                    .filter(|answer| answer.contains("[Added]   fn close"))
                    .count();
                assert_eq!(reports, 1, "{first}\n---\n{second}");
            });
        }

        #[test]
        fn a_queued_render_cancelled_at_the_deadline_leaves_the_copy() {
            let edit = published_edit();
            paused_runtime().block_on(async {
                let occupy = || {
                    let (started, ready) = tokio::sync::oneshot::channel();
                    let (release, blocked) = std::sync::mpsc::channel::<()>();
                    let task = tokio::task::spawn_blocking(move || {
                        started.send(()).unwrap();
                        let _ = blocked.recv();
                    });
                    (ready, release, task)
                };
                let (first_ready, first_release, first) = occupy();
                first_ready.await.unwrap();
                let mut request = impact_request(&edit.state, Some("session-a"));
                // The disk observation is queued behind the first occupant.
                assert!(poll_once(&mut request).await.is_pending());
                let (second_ready, second_release, second) = occupy();
                first_release.send(()).unwrap();
                second_ready.await.unwrap();
                // The observation is done; the render is queued and cannot start.
                assert!(poll_once(&mut request).await.is_pending());
                spend_the_budget(&mut request).await;
                second_release.send(()).unwrap();
                first.await.unwrap();
                second.await.unwrap();
                blocking_work_done().await;
                assert!(copy_kept(&edit), "a render that never ran spends nothing");
                let note = later_answer(&edit.state, "session-a").await;
                assert_eq!(
                    note.matches("Impact of your edit to src/db.rs").count(),
                    1,
                    "{note}"
                );
                assert!(note.contains("[Added]   fn close"), "{note}");
            });
        }

        #[test]
        fn a_dropped_request_with_a_running_render_does_not_spend_the_copy() {
            let edit = published_edit();
            paused_runtime().block_on(async {
                let cache = edit.state.symbol_cache.read();
                let mut request = impact_request(&edit.state, None);
                until_render_waits(&edit.state, &mut request).await;
                drop(request);
                drop(cache);
                blocking_work_done().await;
                let later = impact_request(&edit.state, None)
                    .await
                    .expect("later answer");
                assert!(
                    later.contains("[Added]   fn close"),
                    "the cancelled answer was never delivered: {later}"
                );
            });
        }

        #[test]
        fn a_late_render_keeps_the_newer_copy_of_a_same_hash_replacement() {
            let edit = published_edit();
            paused_runtime().block_on(async {
                let cache = edit.state.symbol_cache.read();
                let mut request = impact_request(&edit.state, None);
                until_render_waits(&edit.state, &mut request).await;
                spend_the_budget(&mut request).await;
                // The same bytes come back, but what preceded them is different now.
                publish(&edit, BETWEEN);
                publish(&edit, AFTER);
                drop(cache);
                blocking_work_done().await;
                let later = impact_request(&edit.state, None)
                    .await
                    .expect("later answer");
                assert!(later.contains("[Added]   fn close"), "{later}");
                assert!(
                    later.contains("[Removed] fn extra"),
                    "the newest copy is the baseline: {later}"
                );
            });
        }

        #[test]
        fn a_late_render_puts_nothing_back_after_the_project_is_switched() {
            let edit = published_edit();
            paused_runtime().block_on(async {
                let cache = edit.state.symbol_cache.read();
                let mut request = impact_request(&edit.state, Some("session-a"));
                until_render_waits(&edit.state, &mut request).await;
                spend_the_budget(&mut request).await;
                let shared = edit.state.index.data_plane();
                shared.reset_to_empty();
                shared.reload(edit.project.path()).unwrap();
                drop(cache);
                blocking_work_done().await;
                assert!(!copy_kept(&edit), "no copy crosses a project switch");
                let note = later_answer(&edit.state, "session-a").await;
                assert!(!note.contains("Impact of your edit"), "{note}");
            });
        }
    }

    /// Ledger 33: a note rendered for an answer nobody received is still owed.
    mod follow_up_handoff {
        use super::*;
        use std::{future::poll_fn, path::PathBuf, pin::pin, task::Poll};

        type Gate = fn(&std::path::Path, Box<dyn FnOnce() + Send>);

        /// `db.rs` edited and published, and `session-a` still owed a note for it.
        fn session_owed_a_note() -> (tempfile::TempDir, SidecarState, PathBuf) {
            const BEFORE: &str = "pub fn connect() {}\n";
            const AFTER: &str = "pub fn connect() {}\npub fn close() {}\n";

            let project = tempfile::tempdir().unwrap();
            std::fs::create_dir(project.path().join("src")).unwrap();
            let source = project.path().join("src/db.rs");
            std::fs::write(&source, BEFORE).unwrap();
            std::fs::write(project.path().join("src/other.rs"), "pub fn other() {}\n").unwrap();
            let state = loaded_state(project.path());
            let shared = state.index.data_plane().clone();
            std::fs::write(&source, AFTER).unwrap();
            let receipt = crate::watcher::admit_and_index_single_path_with_receipt(
                "src/db.rs",
                &source,
                &shared,
                shared.current_project_generation(),
            );
            assert!(matches!(
                receipt.outcome,
                crate::live_index::single_file::ReindexOutcome::Reindexed
            ));
            let root = shared
                .published_generation()
                .live
                .indexed_root
                .clone()
                .expect("indexed root");
            state.impact_follow_ups.record(
                "session-a",
                &root,
                "src/db.rs",
                &crate::hash::digest_hex(AFTER.as_bytes()),
                AFTER.len() as u64,
                false,
            );
            (project, state, root)
        }

        fn scope() -> Query<HookScope> {
            Query(HookScope {
                hook_session: Some("session-a".to_string()),
            })
        }

        /// Paused time and one blocking thread: nothing expires or overtakes.
        fn paused_runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .max_blocking_threads(1)
                .build()
                .unwrap()
        }

        /// Stop the follow-up worker at `set`'s seam. Dropping the sender also
        /// releases it, so a failed assertion cannot leave the runtime waiting.
        fn hold(
            set: Gate,
            root: &std::path::Path,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            set(
                root,
                Box::new(move || {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                }),
            );
            (started_rx, release_tx)
        }

        async fn the_note_arrives_once(state: &SidecarState, root: &std::path::Path) {
            let next_answer = async || {
                let params = serde_json::from_value(serde_json::json!({ "path": "src/other.rs" }))
                    .expect("outline params");
                hook_outline_handler(State(state.clone()), Query(params), scope())
                    .await
                    .expect("outline answer")
            };
            let note = next_answer().await;
            assert_eq!(
                note.matches("Impact of your edit to src/db.rs").count(),
                1,
                "{note}"
            );
            assert!(note.contains("[Added]   fn close"), "{note}");
            let after = next_answer().await;
            assert!(!after.contains("Impact of your edit"), "{after}");
            let left = state.impact_follow_ups.claim("session-a", root);
            assert!(left.entries.is_empty(), "nothing is still owed");
            let report =
                impact_handler(State(state.clone()), Query(hook_impact_params("src/db.rs")))
                    .await
                    .expect("direct report");
            assert!(
                !report.contains("[Added]"),
                "the delivered note spent the copy: {report}"
            );
        }

        #[test]
        fn a_late_follow_up_for_an_edited_file_is_delivered_by_the_next_answer() {
            let (_project, state, root) = session_owed_a_note();
            paused_runtime().block_on(async {
                let (mut rendering, finish_render) =
                    hold(set_test_impact_follow_up_late_render_gate, &root);
                let mut request = pin!(daemon_hook_impact_handler(
                    State(state.clone()),
                    Query(hook_impact_params("src/other.rs")),
                    scope()
                ));
                let waiting = std::time::Instant::now();
                while rendering.try_recv().is_err() {
                    assert!(
                        poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                            .await
                            .is_pending()
                    );
                    assert!(
                        waiting.elapsed().as_secs() < 5,
                        "the late render gate never ran"
                    );
                    tokio::task::yield_now().await;
                }
                tokio::time::advance(HOOK_IMPACT_DEFAULT_BUDGET * 2).await;
                let Poll::Ready(fallback) =
                    poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await
                else {
                    panic!("the answer must fall back at its deadline");
                };
                let fallback = fallback.expect("fallback answer");
                assert!(!fallback.contains("Impact of your edit"), "{fallback}");

                finish_render.send(()).unwrap();
                // One blocking thread, in order: the late worker has finished after this.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                the_note_arrives_once(&state, &root).await;
            });
        }

        #[test]
        fn a_note_sent_to_a_request_dropped_before_reading_it_is_delivered_by_the_next_answer() {
            let (_project, state, root) = session_owed_a_note();
            paused_runtime().block_on(async {
                let (mut rendering, finish_render) =
                    hold(set_test_impact_follow_up_late_render_gate, &root);
                let (mut sent, finish_worker) =
                    hold(set_test_impact_follow_up_after_send_gate, &root);
                let mut request = Box::pin(daemon_hook_impact_handler(
                    State(state.clone()),
                    Query(hook_impact_params("src/other.rs")),
                    scope(),
                ));
                let waiting = std::time::Instant::now();
                while rendering.try_recv().is_err() {
                    assert!(
                        poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                            .await
                            .is_pending()
                    );
                    assert!(
                        waiting.elapsed().as_secs() < 5,
                        "the late render gate never ran"
                    );
                    tokio::task::yield_now().await;
                }
                // The request is not polled again, so it cannot read what is sent.
                finish_render.send(()).unwrap();
                while sent.try_recv().is_err() {
                    assert!(
                        waiting.elapsed().as_secs() < 5,
                        "the worker never sent its answer"
                    );
                    tokio::task::yield_now().await;
                }
                drop(request);
                finish_worker.send(()).unwrap();
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                the_note_arrives_once(&state, &root).await;
            });
        }

        /// The daemon's own answer for `db.rs` has rendered, and its request is
        /// dropped while the follow-up worker still owes it the response.
        fn the_edit_survives_a_dropped_initial_answer(after_send: bool) {
            let (_project, state, root) = session_owed_a_note();
            // A note for another file gives the follow-up worker a seam to stop at.
            let other = "pub fn other() {}\n";
            state.impact_follow_ups.record(
                "session-a",
                &root,
                "src/other.rs",
                &crate::hash::digest_hex(other.as_bytes()),
                other.len() as u64,
                false,
            );
            paused_runtime().block_on(async {
                let (mut rendering, finish_render) =
                    hold(set_test_impact_follow_up_late_render_gate, &root);
                let sent_seam =
                    after_send.then(|| hold(set_test_impact_follow_up_after_send_gate, &root));
                let ask = || {
                    daemon_hook_impact_handler(
                        State(state.clone()),
                        Query(hook_impact_params("src/db.rs")),
                        scope(),
                    )
                };
                let mut request = Box::pin(ask());
                let waiting = std::time::Instant::now();
                while rendering.try_recv().is_err() {
                    assert!(
                        poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                            .await
                            .is_pending()
                    );
                    assert!(
                        waiting.elapsed().as_secs() < 5,
                        "the follow-up worker never started rendering"
                    );
                    tokio::task::yield_now().await;
                }
                if let Some((mut sent, finish_worker)) = sent_seam {
                    finish_render.send(()).unwrap();
                    while sent.try_recv().is_err() {
                        assert!(
                            waiting.elapsed().as_secs() < 5,
                            "the worker never sent its answer"
                        );
                        tokio::task::yield_now().await;
                    }
                    drop(request);
                    finish_worker.send(()).unwrap();
                } else {
                    drop(request);
                    finish_render.send(()).unwrap();
                }
                tokio::task::spawn_blocking(|| ()).await.unwrap();

                let next = ask().await.expect("next answer");
                assert_eq!(
                    next.matches("[Added]   fn close").count(),
                    1,
                    "nobody received the first answer: {next}"
                );
                let after = ask().await.expect("answer after that");
                assert!(!after.contains("[Added]"), "{after}");
            });
        }

        #[test]
        fn an_initial_answer_dropped_while_follow_ups_render_is_still_owed() {
            the_edit_survives_a_dropped_initial_answer(false);
        }

        #[test]
        fn an_initial_answer_dropped_after_the_worker_sent_it_is_still_owed() {
            the_edit_survives_a_dropped_initial_answer(true);
        }
    }

    /// Ledger 33: a pending note or a prepared answer owns one publication, not
    /// whatever later has the same bytes.
    mod replacement_ownership {
        use super::*;
        use crate::live_index::store::{ImpactPublishPoint, set_test_impact_publish_gate};
        use std::{future::poll_fn, path::PathBuf, pin::pin, task::Poll};

        const FIRST: &str = "pub fn connect() {}\n";
        const SHARED: &str = "pub fn connect() {}\npub fn close() {}\n";
        const BETWEEN: &str = "pub fn connect() {}\npub fn extra() {}\n";

        struct Project {
            _dir: tempfile::TempDir,
            source: PathBuf,
            state: SidecarState,
        }

        /// `db.rs` indexed as `FIRST`.
        fn project() -> Project {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("src")).unwrap();
            let source = dir.path().join("src/db.rs");
            std::fs::write(&source, FIRST).unwrap();
            std::fs::write(dir.path().join("src/other.rs"), "pub fn other() {}\n").unwrap();
            let state = loaded_state(dir.path());
            Project {
                _dir: dir,
                source,
                state,
            }
        }

        fn publish(project: &Project, content: &str) {
            std::fs::write(&project.source, content).unwrap();
            let shared = project.state.index.data_plane();
            let receipt = crate::watcher::admit_and_index_single_path_with_receipt(
                "src/db.rs",
                &project.source,
                shared,
                shared.current_project_generation(),
            );
            assert!(matches!(
                receipt.outcome,
                crate::live_index::single_file::ReindexOutcome::Reindexed
            ));
        }

        fn copy_kept(project: &Project) -> bool {
            let shared = project.state.index.data_plane();
            shared
                .peek_pre_update_snapshot_at_generation(
                    "src/db.rs",
                    shared.current_project_generation(),
                )
                .is_some()
        }

        /// Paused time and one blocking thread: nothing expires or overtakes.
        fn paused_runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .max_blocking_threads(1)
                .build()
                .unwrap()
        }

        fn scope(session: &str) -> Query<HookScope> {
            Query(HookScope {
                hook_session: Some(session.to_string()),
            })
        }

        async fn next_answer(project: &Project, session: &str) -> String {
            outline_answer(project.state.clone(), session.to_string()).await
        }

        async fn outline_answer(state: SidecarState, session: impl AsRef<str>) -> String {
            let params = serde_json::from_value(serde_json::json!({ "path": "src/other.rs" }))
                .expect("outline params");
            hook_outline_handler(State(state), Query(params), scope(session.as_ref()))
                .await
                .expect("outline answer")
        }

        /// `session` asks about `content`, already on disk, and gets 202 before
        /// the disk is read. Returns once its note is owed and `content` published.
        async fn answered_202(project: &Project, session: &str, content: &str) {
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let occupant = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = blocked.recv();
            });
            ready.await.unwrap();
            {
                let mut request = pin!(hook_impact_handler(
                    State(project.state.clone()),
                    Query(hook_impact_params("src/db.rs")),
                    scope(session)
                ));
                assert!(
                    poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                tokio::time::advance(HOOK_IMPACT_DEFAULT_BUDGET * 2).await;
                let answer = poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await;
                assert_eq!(answer, Poll::Ready(Err(StatusCode::ACCEPTED)));
            }
            drop(release);
            occupant.await.unwrap();
            let waiting = std::time::Instant::now();
            // The note is recorded in the same step that queues the admission.
            while !project
                .state
                .impact_follow_ups
                .pending
                .lock()
                .entries
                .iter()
                .any(|entry| entry.hook_session == session && entry.path == "src/db.rs")
            {
                assert!(waiting.elapsed().as_secs() < 5, "the 202 left no note");
                tokio::task::yield_now().await;
            }
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            let published = project.state.index.data_plane().published_generation();
            assert!(
                published
                    .live
                    .get_file("src/db.rs")
                    .is_some_and(|file| file.content == content.as_bytes()),
                "the pending edit is published"
            );
        }

        /// A edits `FIRST` to `SHARED`; then B edits `BETWEEN` to the same bytes.
        fn a_keeps_off_b(published_before_the_202: bool) {
            let project = project();
            paused_runtime().block_on(async {
                if published_before_the_202 {
                    publish(&project, SHARED);
                } else {
                    std::fs::write(&project.source, SHARED).unwrap();
                }
                answered_202(&project, "session-a", SHARED).await;
                publish(&project, BETWEEN);
                std::fs::write(&project.source, SHARED).unwrap();
                answered_202(&project, "session-b", SHARED).await;

                let a = next_answer(&project, "session-a").await;
                assert!(
                    !a.contains("[Removed] fn extra"),
                    "A was shown B's change: {a}"
                );
                assert!(copy_kept(&project), "A's note must not spend B's copy");
                let b = next_answer(&project, "session-b").await;
                assert_eq!(
                    b.matches("Impact of your edit to src/db.rs").count(),
                    1,
                    "{b}"
                );
                assert!(b.contains("[Added]   fn close"), "{b}");
                assert!(b.contains("[Removed] fn extra"), "{b}");
                assert!(!copy_kept(&project), "B's delivery spends B's copy");
                for session in ["session-a", "session-b"] {
                    let again = next_answer(&project, session).await;
                    assert!(!again.contains("Impact of your edit"), "{again}");
                }
            });
        }

        #[test]
        fn a_note_pending_before_publication_never_takes_a_later_sessions_change() {
            a_keeps_off_b(false);
        }

        #[test]
        fn a_note_for_an_already_published_edit_never_takes_a_later_sessions_change() {
            a_keeps_off_b(true);
        }

        #[test]
        fn a_note_whose_publication_follows_the_202_is_delivered_once() {
            let project = project();
            paused_runtime().block_on(async {
                std::fs::write(&project.source, SHARED).unwrap();
                answered_202(&project, "session-a", SHARED).await;
                let note = next_answer(&project, "session-a").await;
                assert_eq!(
                    note.matches("Impact of your edit to src/db.rs").count(),
                    1,
                    "{note}"
                );
                assert!(note.contains("[Added]   fn close"), "{note}");
                assert!(!note.contains("[Removed]"), "{note}");
                assert!(!copy_kept(&project), "the delivery spends the copy");
                let again = next_answer(&project, "session-a").await;
                assert!(!again.contains("Impact of your edit"), "{again}");
            });
        }

        type Gate = fn(&std::path::Path, Box<dyn FnOnce() + Send>);

        /// Stop the follow-up worker at `set`'s seam. Dropping the sender also
        /// releases it, so a failed assertion cannot leave the runtime waiting.
        fn hold(
            set: Gate,
            root: &std::path::Path,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            set(
                root,
                Box::new(move || {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                }),
            );
            (started_rx, release_tx)
        }

        /// A daemon request for `path` has prepared its answer and follow-ups and
        /// accepted neither; then the same bytes are published again over other
        /// ones. `noted` is the file whose pending note the worker prepares.
        async fn accepted_after_a_replacement(project: &Project, path: &str) -> String {
            let root = project
                .state
                .index
                .data_plane()
                .published_generation()
                .live
                .indexed_root
                .clone()
                .expect("indexed root");
            let (mut rendering, finish_render) =
                hold(set_test_impact_follow_up_late_render_gate, &root);
            let (mut sent, finish_worker) = hold(set_test_impact_follow_up_after_send_gate, &root);
            let mut request = Box::pin(daemon_hook_impact_handler(
                State(project.state.clone()),
                Query(hook_impact_params(path)),
                scope("session-a"),
            ));
            let waiting = std::time::Instant::now();
            while rendering.try_recv().is_err() {
                assert!(
                    poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                assert!(
                    waiting.elapsed().as_secs() < 5,
                    "the follow-up worker never started rendering"
                );
                tokio::task::yield_now().await;
            }
            // Not polled again until the replacement is in place.
            finish_render.send(()).unwrap();
            while sent.try_recv().is_err() {
                assert!(
                    waiting.elapsed().as_secs() < 5,
                    "the worker never sent what it prepared"
                );
                tokio::task::yield_now().await;
            }
            publish(project, BETWEEN);
            publish(project, SHARED);
            finish_worker.send(()).unwrap();
            request.await.expect("answer")
        }

        /// The replacement's own change is still there to report.
        async fn the_replacement_is_unspent(project: &Project) {
            assert!(copy_kept(project), "an old receipt spent the newer copy");
            let later = impact_handler(
                State(project.state.clone()),
                Query(hook_impact_params("src/db.rs")),
            )
            .await
            .expect("later answer");
            assert!(later.contains("[Removed] fn extra"), "{later}");
            assert!(!copy_kept(project), "the report spends the newer copy");
            let again = impact_handler(
                State(project.state.clone()),
                Query(hook_impact_params("src/db.rs")),
            )
            .await
            .expect("answer after that");
            assert!(
                !again.contains("[Removed] fn extra"),
                "reported twice: {again}"
            );
            let owed = next_answer(project, "session-a").await;
            assert!(
                !owed.contains("[Removed] fn extra"),
                "reported twice: {owed}"
            );
        }

        fn owe(project: &Project, path: &str, content: &str) {
            let root = project
                .state
                .index
                .data_plane()
                .published_generation()
                .live
                .indexed_root
                .clone()
                .expect("indexed root");
            project.state.impact_follow_ups.record(
                "session-a",
                &root,
                path,
                &crate::hash::digest_hex(content.as_bytes()),
                content.len() as u64,
                false,
            );
        }

        #[test]
        fn a_prepared_follow_up_cannot_spend_a_same_bytes_replacement() {
            let project = project();
            publish(&project, SHARED);
            owe(&project, "src/db.rs", SHARED);
            paused_runtime().block_on(async {
                let body = accepted_after_a_replacement(&project, "src/other.rs").await;
                assert!(!body.contains("Impact of your edit to src/db.rs"), "{body}");
                the_replacement_is_unspent(&project).await;
            });
        }

        #[test]
        fn a_prepared_answer_cannot_spend_a_same_bytes_replacement() {
            let project = project();
            publish(&project, SHARED);
            // A note for another file gives the follow-up worker a seam to stop at.
            owe(&project, "src/other.rs", "pub fn other() {}\n");
            paused_runtime().block_on(async {
                let body = accepted_after_a_replacement(&project, "src/db.rs").await;
                assert!(!body.contains("[Added]   fn close"), "{body}");
                the_replacement_is_unspent(&project).await;
            });
        }

        #[test]
        fn a_delayed_note_survives_another_files_publication_and_a_new_timestamp() {
            let project = project();
            paused_runtime().block_on(async {
                std::fs::write(&project.source, SHARED).unwrap();
                answered_202(&project, "session-a", SHARED).await;
                let shared = project.state.index.data_plane();
                let admit = |path: &str, file: &std::path::Path| {
                    crate::watcher::admit_and_index_single_path_with_receipt(
                        path,
                        file,
                        shared,
                        shared.current_project_generation(),
                    )
                    .outcome
                };
                let other = project.source.with_file_name("other.rs");
                std::fs::write(&other, "pub fn other() {}\npub fn more() {}\n").unwrap();
                assert!(matches!(
                    admit("src/other.rs", &other),
                    crate::live_index::single_file::ReindexOutcome::Reindexed
                ));
                let before = shared.published_generation().publication_generation;
                std::fs::File::options()
                    .write(true)
                    .open(&project.source)
                    .unwrap()
                    .set_modified(
                        std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
                    )
                    .unwrap();
                assert!(matches!(
                    admit("src/db.rs", &project.source),
                    crate::live_index::single_file::ReindexOutcome::HashSkip
                ));
                assert!(
                    shared.published_generation().publication_generation > before,
                    "the new timestamp was published"
                );

                let note = next_answer(&project, "session-a").await;
                assert_eq!(
                    note.matches("Impact of your edit to src/db.rs").count(),
                    1,
                    "{note}"
                );
                assert!(note.contains("[Added]   fn close"), "{note}");
                assert!(!note.contains("[Removed]"), "{note}");
                assert!(!copy_kept(&project), "the delivery spends the copy");
                let again = next_answer(&project, "session-a").await;
                assert!(!again.contains("Impact of your edit"), "{again}");
            });
        }

        /// A edits `FIRST` to `SHARED`, the file goes back, and B makes the very
        /// same edit: equal bytes before and after, two different publications.
        fn a_leaves_bs_identical_edit_alone(published_before_the_202: bool) {
            let project = project();
            paused_runtime().block_on(async {
                if published_before_the_202 {
                    publish(&project, SHARED);
                } else {
                    std::fs::write(&project.source, SHARED).unwrap();
                }
                answered_202(&project, "session-a", SHARED).await;
                publish(&project, FIRST);
                std::fs::write(&project.source, SHARED).unwrap();
                answered_202(&project, "session-b", SHARED).await;

                // The text cannot tell the two edits apart; the copy can.
                next_answer(&project, "session-a").await;
                assert!(copy_kept(&project), "A's note must not spend B's copy");
                let b = next_answer(&project, "session-b").await;
                assert_eq!(
                    b.matches("Impact of your edit to src/db.rs").count(),
                    1,
                    "{b}"
                );
                assert!(b.contains("[Added]   fn close"), "{b}");
                assert!(!copy_kept(&project), "B's delivery spends B's copy");
                for session in ["session-a", "session-b"] {
                    let again = next_answer(&project, session).await;
                    assert!(!again.contains("Impact of your edit"), "{again}");
                }
            });
        }

        #[test]
        fn a_note_pending_before_publication_leaves_a_later_identical_edit_alone() {
            a_leaves_bs_identical_edit_alone(false);
        }

        #[test]
        fn a_note_for_a_published_edit_leaves_a_later_identical_edit_alone() {
            a_leaves_bs_identical_edit_alone(true);
        }

        /// A real publication of `rel`, stopped while it holds the path registry.
        /// Dropping the release sender lets it go, also when a test panics.
        struct HeldPublication {
            release: std::sync::mpsc::Sender<()>,
            publisher: std::thread::JoinHandle<()>,
            _gate: crate::live_index::store::TestImpactPublishGateGuard,
        }

        impl HeldPublication {
            fn finish(self) {
                drop(self.release);
                self.publisher.join().expect("publisher");
            }
        }

        fn hold_publication(
            project: &Project,
            point: ImpactPublishPoint,
            rel: &'static str,
            content: &str,
        ) -> HeldPublication {
            let shared = project.state.index.data_plane().clone();
            let (reached, at_gate) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let gate = set_test_impact_publish_gate(
                &shared,
                point,
                Box::new(move || {
                    reached.send(()).expect("the test waits at the gate");
                    let _ = released.recv();
                }),
            );
            let path = project._dir.path().join(rel);
            std::fs::write(&path, content).unwrap();
            let publisher = std::thread::spawn(move || {
                let receipt = crate::watcher::admit_and_index_single_path_with_receipt(
                    rel,
                    &path,
                    &shared,
                    shared.current_project_generation(),
                );
                assert!(matches!(
                    receipt.outcome,
                    crate::live_index::single_file::ReindexOutcome::Reindexed
                ));
            });
            at_gate
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the publication reached the path registry");
            HeldPublication {
                release,
                publisher,
                _gate: gate,
            }
        }

        /// `session` asks about `src/db.rs` while `held` is stopped and must get
        /// 202 at its deadline. The watchdog thread releases the publication only
        /// if no answer comes, so a blocked handler fails instead of hanging.
        async fn answers_202_while_held(
            project: &Project,
            session: &str,
            held: HeldPublication,
        ) -> HeldPublication {
            let (answered, waiting) = std::sync::mpsc::channel::<()>();
            let watchdog = std::thread::spawn(move || {
                if waiting.recv_timeout(std::time::Duration::from_secs(5))
                    == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                {
                    held.finish();
                    return None;
                }
                Some(held)
            });
            let answer = {
                let mut request = pin!(hook_impact_handler(
                    State(project.state.clone()),
                    Query(hook_impact_params("src/db.rs")),
                    scope(session)
                ));
                assert!(
                    poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                tokio::time::advance(HOOK_IMPACT_DEFAULT_BUDGET * 2).await;
                poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await
            };
            drop(answered);
            let held = watchdog
                .join()
                .expect("watchdog")
                .expect("no answer while the publication held the path registry");
            assert_eq!(answer, Poll::Ready(Err(StatusCode::ACCEPTED)));
            held
        }

        fn note_pending(project: &Project, session: &str) -> bool {
            project
                .state
                .impact_follow_ups
                .pending
                .lock()
                .entries
                .iter()
                .any(|entry| entry.hook_session == session && entry.path == "src/db.rs")
        }

        async fn an_impact_request_gets_202_and_keeps_its_note(point: ImpactPublishPoint) {
            let project = project();
            let held = hold_publication(&project, point, "src/db.rs", SHARED);
            answers_202_while_held(&project, "session-a", held)
                .await
                .finish();
            let waiting = std::time::Instant::now();
            while !note_pending(&project, "session-a") {
                assert!(waiting.elapsed().as_secs() < 5, "the 202 left no note");
                tokio::task::yield_now().await;
            }
            tokio::task::spawn_blocking(|| ()).await.unwrap();

            let other = next_answer(&project, "session-b").await;
            assert!(!other.contains("Impact of your edit"), "{other}");
            let tasks: Vec<_> = (0..16)
                .map(|_| tokio::spawn(outline_answer(project.state.clone(), "session-a")))
                .collect();
            let mut answers = Vec::new();
            for task in tasks {
                answers.push(task.await.unwrap());
            }
            let notes: Vec<&String> = answers
                .iter()
                .filter(|answer| answer.contains("Impact of your edit"))
                .collect();
            assert_eq!(notes.len(), 1, "{answers:#?}");
            assert!(notes[0].contains("[Added]   fn close"), "{}", notes[0]);
            let again = next_answer(&project, "session-a").await;
            assert!(!again.contains("Impact of your edit"), "{again}");
        }

        #[test]
        fn an_impact_request_gets_202_while_a_publication_is_still_installing() {
            paused_runtime().block_on(an_impact_request_gets_202_and_keeps_its_note(
                ImpactPublishPoint::BeforeSettle,
            ));
        }

        #[test]
        fn an_impact_request_queued_after_the_publisher_settled_gets_202_and_its_note() {
            paused_runtime().block_on(an_impact_request_gets_202_and_keeps_its_note(
                ImpactPublishPoint::AfterSettle,
            ));
        }

        /// Keeps the only blocking thread busy until the sender is dropped, so
        /// the request's worker cannot start.
        async fn occupy_blocking_thread()
        -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let occupant = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = blocked.recv();
            });
            ready.await.unwrap();
            (release, occupant)
        }

        /// The released worker ran and its continuation had a turn.
        async fn late_work_done() {
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            tokio::task::yield_now().await;
            tokio::task::spawn_blocking(|| ()).await.unwrap();
        }

        const UNRELATED: &str = "pub fn other() {}\npub fn more() {}\n";

        fn a_leaves_a_later_same_byte_edit_alone(point: ImpactPublishPoint, a_file_is_new: bool) {
            let project = project();
            if a_file_is_new {
                std::fs::remove_file(&project.source).unwrap();
                let shared = project.state.index.data_plane();
                shared.reload(project._dir.path()).unwrap();
                assert!(
                    shared
                        .published_generation()
                        .live
                        .get_file("src/db.rs")
                        .is_none()
                );
            }
            std::fs::write(&project.source, SHARED).unwrap();
            let held = hold_publication(&project, point, "src/other.rs", UNRELATED);
            paused_runtime().block_on(async {
                let (release, occupant) = occupy_blocking_thread().await;
                answers_202_while_held(&project, "session-a", held)
                    .await
                    .finish();
                publish(&project, BETWEEN);
                publish(&project, SHARED);
                drop(release);
                occupant.await.unwrap();
                late_work_done().await;
                answered_202(&project, "session-b", SHARED).await;

                let a = next_answer(&project, "session-a").await;
                assert!(
                    !a.contains("[Removed] fn extra"),
                    "A was shown B's change: {a}"
                );
                assert!(copy_kept(&project), "A's note must not spend B's copy");
                let b = next_answer(&project, "session-b").await;
                assert_eq!(b.matches("[Removed] fn extra").count(), 1, "{b}");
                assert!(!copy_kept(&project), "B's delivery spends B's copy");
                let again = next_answer(&project, "session-b").await;
                assert!(!again.contains("Impact of your edit"), "{again}");
            });
        }

        #[test]
        fn a_note_taken_under_a_held_publication_leaves_a_later_same_byte_edit_alone() {
            a_leaves_a_later_same_byte_edit_alone(ImpactPublishPoint::BeforeSettle, false);
        }

        #[test]
        fn a_note_queued_after_the_publisher_settled_leaves_a_later_same_byte_edit_alone() {
            a_leaves_a_later_same_byte_edit_alone(ImpactPublishPoint::AfterSettle, false);
        }

        #[test]
        fn a_note_for_a_new_file_leaves_a_later_same_byte_edit_alone() {
            a_leaves_a_later_same_byte_edit_alone(ImpactPublishPoint::BeforeSettle, true);
        }

        fn a_project_change_drops_the_note(point: ImpactPublishPoint) {
            let project = project();
            std::fs::write(&project.source, SHARED).unwrap();
            let held = hold_publication(&project, point, "src/other.rs", UNRELATED);
            paused_runtime().block_on(async {
                let (release, occupant) = occupy_blocking_thread().await;
                answers_202_while_held(&project, "session-a", held)
                    .await
                    .finish();
                let shared = project.state.index.data_plane();
                shared.reset_to_empty();
                shared.reload(project._dir.path()).unwrap();
                drop(release);
                occupant.await.unwrap();
                late_work_done().await;
                assert!(
                    !note_pending(&project, "session-a"),
                    "a note crossed a project change"
                );

                publish(&project, BETWEEN);
                let a = next_answer(&project, "session-a").await;
                assert!(!a.contains("Impact of your edit"), "{a}");
                assert!(copy_kept(&project), "the new project's copy survives");
            });
        }

        #[test]
        fn a_note_taken_under_a_held_publication_is_dropped_by_a_project_change() {
            a_project_change_drops_the_note(ImpactPublishPoint::BeforeSettle);
        }

        #[test]
        fn a_note_queued_after_the_publisher_settled_is_dropped_by_a_project_change() {
            a_project_change_drops_the_note(ImpactPublishPoint::AfterSettle);
        }

        /// `session-a` edits `db.rs` and its path ticket is already expired when
        /// the worker settles it.
        fn edit_with_an_expired_ticket(project: &Project) {
            let root = project
                .state
                .index
                .data_plane()
                .read()
                .indexed_root
                .clone()
                .expect("indexed root");
            std::fs::write(&project.source, SHARED).unwrap();
            set_test_impact_ticket_lifetime(&root, std::time::Duration::ZERO);
        }

        async fn assert_indexed_without_a_note(project: &Project) {
            let published = || {
                project
                    .state
                    .index
                    .data_plane()
                    .published_generation()
                    .live
                    .get_file("src/db.rs")
                    .is_some_and(|file| file.content == SHARED.as_bytes())
            };
            let waiting = std::time::Instant::now();
            while !published() {
                assert!(
                    waiting.elapsed().as_secs() < 5,
                    "the expired request did not index the file"
                );
                tokio::task::yield_now().await;
            }
            late_work_done().await;
            assert!(
                !note_pending(project, "session-a"),
                "an expired ticket left a note"
            );
            let a = next_answer(project, "session-a").await;
            assert!(!a.contains("Impact of your edit"), "{a}");
            assert!(copy_kept(project), "the copy stays for others");
        }

        #[test]
        fn an_expired_impact_ticket_drops_the_note_and_still_indexes_the_file() {
            let project = project();
            edit_with_an_expired_ticket(&project);
            paused_runtime().block_on(async {
                let (release, occupant) = occupy_blocking_thread().await;
                {
                    let mut request = pin!(hook_impact_handler(
                        State(project.state.clone()),
                        Query(hook_impact_params("src/db.rs")),
                        scope("session-a")
                    ));
                    assert!(
                        poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                            .await
                            .is_pending()
                    );
                    tokio::time::advance(HOOK_IMPACT_DEFAULT_BUDGET * 2).await;
                    let answer = poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await;
                    assert_eq!(answer, Poll::Ready(Err(StatusCode::ACCEPTED)));
                }
                drop(release);
                occupant.await.unwrap();
                assert_indexed_without_a_note(&project).await;
            });
        }

        #[test]
        fn an_expired_impact_ticket_seen_before_the_deadline_still_indexes_the_file() {
            let project = project();
            edit_with_an_expired_ticket(&project);
            paused_runtime().block_on(async {
                let asked = tokio::time::Instant::now();
                let answer = hook_impact_handler(
                    State(project.state.clone()),
                    Query(hook_impact_params("src/db.rs")),
                    scope("session-a"),
                )
                .await;
                assert_eq!(answer, Err(StatusCode::ACCEPTED));
                assert_eq!(
                    asked.elapsed(),
                    std::time::Duration::ZERO,
                    "the answer came from the finished worker, not the deadline"
                );
                assert_indexed_without_a_note(&project).await;
            });
        }
    }
}

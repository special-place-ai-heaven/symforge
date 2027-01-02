//! Single-file admission + publication seam (relocated from `watcher`,
//! task #24) — the ONE canonical path a single repository file takes into the
//! live index: hard-scope/source/gitignore exclusion checks, the same
//! metadata-first scout and admission classification bulk load runs (including
//! secret-content demotion), content-hash-gated parsing, and
//! generation-fenced publication.
//!
//! Compiled under BOTH the server and embed features: the watcher, freshen,
//! and reconciliation paths consume it via `crate::watcher`'s re-export, and
//! the embed facade exposes [`update_file_from_disk`] / [`remove_file`] so an
//! embedder's per-file reindex goes through the identical seam instead of a
//! hand-rolled parse-and-poke (which would bypass admission entirely).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tracing::{debug, trace, warn};

use crate::domain::{
    FileClassification, FileDisposition, LanguageId, MetadataOnlyReason, ScoutDecision,
};
use crate::hash;
use crate::live_index::store::{
    FencedRemoval, IndexedFile, PublicationFence, PublishedGeneration, SharedIndex,
    SnapshotVerifiedAdmission, SnapshotVerifiedFile,
};
use crate::parsing;

/// Result of a single re-index attempt for one file.
#[derive(Debug, PartialEq, Eq)]
pub enum ReindexResult {
    /// Content hash matched existing entry — tree-sitter parse was skipped.
    HashSkip,
    /// File was re-parsed and the index was updated.
    Reindexed,
    /// File classified as Tier 2/3 by the admission gate — NOT parsed/inserted.
    /// Any prior Tier-1 entry was removed and a skip record recorded. The index
    /// remains free of this path's symbols.
    ///
    /// [`update_file_from_disk`] also returns this when it refuses the path
    /// itself: it lies outside the root, or it is not the file's own on-disk
    /// spelling. Nothing is read, removed or recorded in that case.
    Skipped,
    /// ENOENT observed by `read_and_index`; caller decides whether to retry or treat as confirmed-absent.
    NotFound,
    /// File was not found (ENOENT) — it has been removed from the index.
    Removed,
    /// File could not be read for a reason other than ENOENT.
    ReadError(String),
}

/// Crate-internal result of a single-file publication attempt.
///
/// `ReindexResult` is part of the semver-public embed facade and downstream
/// callers can exhaustively match its six variants. Publication contention is
/// therefore carried on this private result instead of widening that public
/// enum in a patch release.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReindexOutcome {
    HashSkip,
    Reindexed,
    Skipped,
    NotFound,
    Removed,
    ReadError(String),
    /// The observed change did not reach a publication boundary. Callers must
    /// retry or refuse rather than claim the stale state was reconciled.
    PublicationRejected,
}

impl ReindexOutcome {
    fn into_public_compat(self) -> ReindexResult {
        match self {
            Self::HashSkip => ReindexResult::HashSkip,
            Self::Reindexed => ReindexResult::Reindexed,
            Self::Skipped => ReindexResult::Skipped,
            Self::NotFound => ReindexResult::NotFound,
            Self::Removed => ReindexResult::Removed,
            Self::ReadError(error) => ReindexResult::ReadError(error),
            // Before this patch the public update seam reported a lost
            // publication race as Skipped. Preserve that compatibility only at
            // the frozen embed boundary; in-crate callers retain the typed
            // rejection and must retry or refuse.
            Self::PublicationRejected => ReindexResult::Skipped,
        }
    }
}

pub(crate) struct ReindexReceipt {
    pub outcome: ReindexOutcome,
    /// Publication fence captured immediately before this attempt's
    /// filesystem observation.
    pub observed_at: PublicationFence,
    /// Exact immutable generation returned by the winning publication seam.
    pub published: Option<Arc<PublishedGeneration>>,
    pub snapshot_created: bool,
}

impl ReindexReceipt {
    fn observed(outcome: ReindexOutcome, observed_at: PublicationFence) -> Self {
        Self {
            outcome,
            observed_at,
            published: None,
            snapshot_created: false,
        }
    }

    fn published(
        outcome: ReindexOutcome,
        observed_at: PublicationFence,
        published: Arc<PublishedGeneration>,
    ) -> Self {
        Self {
            outcome,
            observed_at,
            published: Some(published),
            snapshot_created: false,
        }
    }
}

/// Content-hash-gated single-file re-index.
///
/// Reads the file, compares its hash against the existing index entry, and
/// skips the expensive tree-sitter parse when the hash matches.
///
/// # Lock discipline
/// The write lock is **never** held during the tree-sitter parse. The sequence is:
/// 1. Read file bytes (no lock)
/// 2. Acquire read lock → compare hash → drop read lock
/// 3. Parse (no lock)
/// 4. Acquire write lock → update_file → drop write lock
pub(crate) fn maybe_reindex<L>(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    language: L,
    expected_gen: u64,
) -> ReindexOutcome
where
    L: Into<Option<LanguageId>>,
{
    let language = language.into();
    let first =
        read_and_index_with_receipt(relative_path, abs_path, shared, language, expected_gen);
    if first.observed_at.project_generation != expected_gen {
        return ReindexOutcome::PublicationRejected;
    }
    let mut last_absence_fence = match first.outcome {
        ReindexOutcome::NotFound => first.observed_at,
        other => return other,
    };

    // Spec 036 FR-020: the vanish waits draw on the enclosing call's retry
    // budget, so one answer over many deleted files is not blocked for each.
    // Round 3 item 4: they keep a small minimum of their own, so a locked
    // file that spent the call's budget cannot turn an editor's
    // delete-then-rename save into an eviction.
    let budget = crate::discovery::os_response::current_budget();
    let own = crate::discovery::os_response::RetryBudget::new(VANISH_WAIT_MINIMUM);
    let delays_ms = [50u64, 200, 500];
    for delay_ms in delays_ms {
        let remaining = budget.remaining().max(own.remaining());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(delay_ms).min(remaining));
        let retry =
            read_and_index_with_receipt(relative_path, abs_path, shared, language, expected_gen);
        if retry.observed_at.project_generation != expected_gen {
            return ReindexOutcome::PublicationRejected;
        }
        match retry.outcome {
            ReindexOutcome::NotFound => last_absence_fence = retry.observed_at,
            other => return other,
        }
    }

    finalize_missing_file(
        shared,
        relative_path,
        abs_path,
        expected_gen,
        last_absence_fence,
    )
}

/// The vanish waits every missing file gets whatever the call's retry budget
/// has left: enough for an atomic save's delete-then-rename (round 3 item 4).
const VANISH_WAIT_MINIMUM: std::time::Duration = std::time::Duration::from_millis(250);

fn finalize_missing_file(
    shared: &SharedIndex,
    relative_path: &str,
    abs_path: &Path,
    expected_gen: u64,
    absence_fence: PublicationFence,
) -> ReindexOutcome {
    if absence_fence.project_generation != expected_gen {
        return ReindexOutcome::PublicationRejected;
    }
    match shared.remove_file_if_absent_at_publication_fence_with_receipt(
        relative_path,
        abs_path,
        absence_fence,
    ) {
        FencedRemoval::Removed(_) => {
            warn!("watcher: file not found after retries, removed from index: {relative_path}");
            ReindexOutcome::Removed
        }
        // Nothing held this path anywhere: the absence is confirmed and there
        // is no removal to publish. Reporting `Removed` (or publishing) here
        // would claim an operation nothing observed (the D14 defect).
        FencedRemoval::NothingHeld => {
            trace!(
                "watcher: file not found and nothing held, no removal to publish: {relative_path}"
            );
            ReindexOutcome::NotFound
        }
        FencedRemoval::Rejected => {
            trace!(
                "watcher: file not found after retries, stale publication rejected remove: {relative_path}"
            );
            ReindexOutcome::PublicationRejected
        }
    }
}

/// Recover the project root by walking up from the absolute event path once per
/// component of the relative path. Both come from the same watcher event (or
/// freshen-on-read call), so the suffix relationship holds by construction;
/// `None` only if the relative path is deeper than the absolute one.
pub(crate) fn project_root_from_paths(abs_path: &Path, relative_path: &str) -> Option<PathBuf> {
    let depth = relative_depth(Path::new(relative_path));
    abs_path.ancestors().nth(depth).map(|p| p.to_path_buf())
}

/// Stable-content admission with the project's secret dismissals applied. The
/// root is recovered from the event paths; if that ever fails the plain
/// classifier runs, which can only withhold more, never admit more.
fn classify_for_project(
    abs_path: &Path,
    relative_path: &str,
    targets: crate::domain::IndexTargets,
    bytes: &[u8],
) -> crate::knowledge::StableContentAdmission {
    match project_root_from_paths(abs_path, relative_path) {
        Some(root) => {
            crate::knowledge::classify_stable_content_for_root(&root, relative_path, targets, bytes)
        }
        None => crate::knowledge::classify_stable_content(relative_path, targets, bytes),
    }
}

/// How many ancestors of the absolute path the relative path spans. `.`
/// components have no ancestor of their own; counting them would walk above
/// the root.
fn relative_depth(relative: &Path) -> usize {
    relative
        .components()
        .filter(|component| !matches!(component, std::path::Component::CurDir))
        .count()
}

/// The cold walk never follows a symlink: it skips a linked file and does not
/// descend a linked directory. A single path is held to the same rule, checked
/// on each in-repository component of `abs_path`, so a link committed to the
/// repository or created by a checkout never publishes its target's bytes
/// under the in-repository name.
fn path_crosses_symlink(abs_path: &Path, relative: &Path) -> bool {
    abs_path
        .ancestors()
        .take(relative_depth(relative))
        .any(|path| {
            std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
        })
}

/// A watcher event or freshen request can carry a spelling other than the
/// file's own on-disk name, such as an 8.3 short name or a letter-case
/// variant. Indexing it would publish the file under a second key that the
/// gitignore, scope and credential rules judged by the alias, so the lane
/// refuses any spelling the shared resolver refuses.
fn path_spelling_is_refused(abs_path: &Path, relative_path: &str) -> bool {
    project_root_from_paths(abs_path, relative_path)
        .is_some_and(|root| crate::discovery::resolve_repo_path(&root, relative_path).is_err())
}

/// The metadata scout both halves of the seam run, with a test-only failure
/// injection standing in for a scout error on a file that exists.
fn scout_single_path(
    relative_path: &str,
    abs_path: &Path,
) -> anyhow::Result<crate::domain::ScoutedEntry> {
    #[cfg(test)]
    if test_scout_failure_path().lock().as_deref() == Some(relative_path) {
        anyhow::bail!("injected scout failure");
    }
    crate::discovery::scout_single_path(relative_path, abs_path)
}

/// Test-only fault injection for [`scout_single_path`].
#[cfg(test)]
pub(crate) fn test_scout_failure_path() -> &'static parking_lot::Mutex<Option<String>> {
    static PATH: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);
    &PATH
}

pub(crate) fn catalog_terminal_disposition(decision: &ScoutDecision) -> Option<FileDisposition> {
    match decision {
        ScoutDecision::HardSkip { reason } => Some(FileDisposition::HardSkip { reason: *reason }),
        ScoutDecision::MetadataOnly { reason } => Some(FileDisposition::MetadataOnly {
            reason: reason.clone(),
        }),
        ScoutDecision::Ingest { .. } | ScoutDecision::Unavailable { .. } => None,
    }
}

pub(crate) fn read_and_index<L>(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    language: L,
    expected_gen: u64,
) -> ReindexOutcome
where
    L: Into<Option<LanguageId>>,
{
    read_and_index_with_receipt(relative_path, abs_path, shared, language, expected_gen).outcome
}

fn read_and_index_with_receipt<L>(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    language: L,
    expected_gen: u64,
) -> ReindexReceipt
where
    L: Into<Option<LanguageId>>,
{
    read_and_index_with_stable_read_receipt(
        relative_path,
        abs_path,
        shared,
        language,
        expected_gen,
        crate::live_index::store::stable_read_file,
    )
}

/// Run one canonical repository-relative path through the same metadata-first
/// admission and publication seam used by watcher events and reconciliation.
pub(crate) fn admit_and_index_single_path(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    expected_gen: u64,
) -> ReindexOutcome {
    admit_and_index_single_path_with_receipt(relative_path, abs_path, shared, expected_gen).outcome
}

pub(crate) fn admit_and_index_single_path_with_receipt(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    expected_gen: u64,
) -> ReindexReceipt {
    read_and_index_with_stable_read_receipt(
        relative_path,
        abs_path,
        shared,
        None,
        expected_gen,
        crate::live_index::store::stable_read_file,
    )
}

/// Off-lock half of the canonical seam, for snapshot-verify batches.
///
/// Runs the gates of [`read_and_index_with_stable_read_receipt`] in the same
/// order (exclusions, metadata scout, generated-output placement, stable read,
/// content policy) but publishes nothing: the caller commits many paths in one
/// publication. Returns `None` for every outcome this cannot settle without a
/// publication of its own (exclusion eviction, unreadable, unstable, missing),
/// and the caller sends that path through the canonical seam instead. `base`
/// is the row the stat pass saw; matching bytes reuse it without a parse.
pub(crate) fn prepare_snapshot_verify_admission(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    base: Option<&Arc<IndexedFile>>,
) -> Option<SnapshotVerifiedFile> {
    let relative = Path::new(relative_path);
    // The same refusals as the canonical seam, before any read: a link or a
    // spelling the resolver refuses goes to that seam, which evicts it.
    if crate::discovery::path_is_hard_scope_excluded(relative)
        || shared.is_source_excluded(relative)
        || shared.read().is_path_gitignored(relative_path)
        || path_crosses_symlink(abs_path, relative)
        || path_spelling_is_refused(abs_path, relative_path)
    {
        return None;
    }
    let mut scouted = scout_single_path(relative_path, abs_path).ok()?;
    let prepare = |scouted, bytes| {
        prepare_snapshot_verify_from_observation(
            relative_path,
            scouted,
            bytes,
            base,
            project_root_from_paths(abs_path, relative_path).as_deref(),
            |targets, bytes| classify_for_project(abs_path, relative_path, targets, bytes),
        )
    };
    if catalog_terminal_disposition(&scouted.decision).is_some() {
        return prepare(scouted, None);
    }
    let ScoutDecision::Ingest { .. } = scouted.decision else {
        return None;
    };
    if let Some(root) = project_root_from_paths(abs_path, relative_path)
        && crate::discovery::is_untracked_generated_output_path(&root, relative_path)
    {
        scouted.decision = ScoutDecision::MetadataOnly {
            reason: MetadataOnlyReason::GeneratedOrVendor,
        };
        return prepare(scouted, None);
    }
    let bytes = match crate::live_index::store::stable_read_file(abs_path, &scouted.stamp) {
        crate::live_index::store::StableReadOutcome::Accepted { bytes, .. } => bytes,
        crate::live_index::store::StableReadOutcome::HardSkip { reason } => {
            scouted.decision = ScoutDecision::HardSkip { reason };
            return prepare(scouted, None);
        }
        _ => return None,
    };
    prepare(scouted, Some(bytes))
}

/// Parse one already admitted, stable observation without reopening its path.
/// The caller supplies the shared scout decision, enforces source exclusions
/// and path spelling, and binds the content classifier to its admitted source.
/// Missing bytes for an ingest decision are unsettled, never an empty file.
pub(crate) fn prepare_snapshot_verify_from_observation(
    relative_path: &str,
    scouted: crate::domain::ScoutedEntry,
    bytes: Option<Vec<u8>>,
    base: Option<&Arc<IndexedFile>>,
    root: Option<&Path>,
    classify: impl FnOnce(
        crate::domain::IndexTargets,
        &[u8],
    ) -> crate::knowledge::StableContentAdmission,
) -> Option<SnapshotVerifiedFile> {
    #[cfg(test)]
    if test_scout_failure_path().lock().as_deref() == Some(relative_path) {
        return None;
    }
    let base_hash = base.map(|row| row.content_hash.clone());
    let terminal = |scouted, disposition| SnapshotVerifiedFile {
        path: relative_path.to_string(),
        scouted,
        admission: SnapshotVerifiedAdmission::Terminal(disposition),
        base_hash: base_hash.clone(),
    };
    if let Some(disposition) = catalog_terminal_disposition(&scouted.decision) {
        return Some(terminal(scouted, disposition));
    }
    let ScoutDecision::Ingest { targets } = scouted.decision else {
        return None;
    };
    let bytes = bytes?;
    if let crate::knowledge::StableContentAdmission::MetadataOnly(reason) =
        classify(targets, &bytes)
    {
        return Some(terminal(scouted, FileDisposition::MetadataOnly { reason }));
    }
    let mtime_secs = scouted
        .stamp
        .modified_hint
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let file = match base {
        Some(row) if row.content_hash == hash::digest_hex(&bytes) => {
            let mut row = row.as_ref().clone();
            row.mtime_secs = mtime_secs;
            row
        }
        _ => {
            let language = scouted.language.unwrap_or(LanguageId::Text);
            IndexedFile::from_admitted_bytes(root, relative_path, bytes, |bytes| {
                parsing::process_file_with_classification(
                    relative_path,
                    bytes,
                    language,
                    FileClassification::for_indexed_path(relative_path, targets),
                )
            })
            .with_mtime(mtime_secs)
        }
    };
    Some(SnapshotVerifiedFile {
        path: relative_path.to_string(),
        scouted,
        admission: SnapshotVerifiedAdmission::Indexed {
            file: Box::new(file),
            targets,
        },
        base_hash,
    })
}

#[cfg(test)]
pub(crate) fn read_and_index_with_stable_read<L, R>(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    language: L,
    expected_gen: u64,
    stable_read: R,
) -> ReindexOutcome
where
    L: Into<Option<LanguageId>>,
    R: FnMut(&Path, &crate::domain::FileStamp) -> crate::live_index::store::StableReadOutcome,
{
    read_and_index_with_stable_read_receipt(
        relative_path,
        abs_path,
        shared,
        language,
        expected_gen,
        stable_read,
    )
    .outcome
}

fn read_and_index_with_stable_read_receipt<L, R>(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    language: L,
    expected_gen: u64,
    stable_read: R,
) -> ReindexReceipt
where
    L: Into<Option<LanguageId>>,
    R: FnMut(&Path, &crate::domain::FileStamp) -> crate::live_index::store::StableReadOutcome,
{
    let receipt = attempt_read_and_index(
        relative_path,
        abs_path,
        shared,
        language,
        expected_gen,
        stable_read,
    );
    if receipt.published.is_some()
        || matches!(
            receipt.outcome,
            ReindexOutcome::HashSkip | ReindexOutcome::Skipped | ReindexOutcome::Removed
        )
    {
        shared.settle_pending(relative_path);
    }
    receipt
}

fn attempt_read_and_index<L, R>(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    language: L,
    expected_gen: u64,
    mut stable_read: R,
) -> ReindexReceipt
where
    L: Into<Option<LanguageId>>,
    R: FnMut(&Path, &crate::domain::FileStamp) -> crate::live_index::store::StableReadOutcome,
{
    let language = language.into();
    let mut base = shared.published_generation();
    let mut observed_at = PublicationFence::from_published(&base);
    // Keep single-file watcher/freshen paths symmetric with the bulk walk.
    // Both universal name exclusions and placement-derived subtree exclusions
    // run before any metadata/content read from VCS or runtime-state internals.
    let relative = Path::new(relative_path);
    if crate::discovery::path_is_hard_scope_excluded(relative)
        || shared.is_source_excluded(relative)
        || shared.read().is_path_gitignored(relative_path)
        || path_crosses_symlink(abs_path, relative)
        || path_spelling_is_refused(abs_path, relative_path)
    {
        if observed_at.project_generation != expected_gen {
            return ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at);
        }
        return match shared
            .remove_file_at_publication_fence_with_receipt(relative_path, observed_at)
        {
            FencedRemoval::Removed(published) => {
                debug!("watcher: source-scope eviction {relative_path}");
                ReindexReceipt::published(ReindexOutcome::Skipped, observed_at, published)
            }
            // The excluded path was never held: the exclusion is already the
            // published state, so there is no eviction to publish.
            FencedRemoval::NothingHeld => {
                trace!("watcher: source-scope exclusion already reconciled {relative_path}");
                ReindexReceipt::observed(ReindexOutcome::Skipped, observed_at)
            }
            FencedRemoval::Rejected => {
                trace!("watcher: source-scope eviction publication rejected {relative_path}");
                ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at)
            }
        };
    }

    const MAX_PUBLICATION_ATTEMPTS: usize = 4;
    for attempt in 1..=MAX_PUBLICATION_ATTEMPTS {
        base = shared.published_generation();
        observed_at = PublicationFence::from_published(&base);
        // The store mutation CAS protects the health/live index base, whose
        // generation is intentionally distinct from the full publication
        // bundle generation. Bridge- or authority-only publishes can advance
        // the latter while retaining this same live-index base.
        let expected_index_state_generation = base.health.generation;

        // Nested junction/symlink: leaf metadata looks regular; canonicalize
        // must still refuse ingest under the in-repo name.
        if !crate::paths::canonical_abs_stays_under_relative_root(abs_path, relative_path) {
            return ReindexReceipt::observed(ReindexOutcome::Skipped, observed_at);
        }

        // Run the same metadata-first scout as cold load before any whole-file read.
        let mut scouted = match scout_single_path(relative_path, abs_path) {
            Ok(scouted) => scouted,
            Err(error) => {
                if matches!(
                    std::fs::metadata(abs_path),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound
                ) {
                    return ReindexReceipt::observed(ReindexOutcome::NotFound, observed_at);
                }
                warn!("watcher: failed to scout {relative_path}: {error}");
                return ReindexReceipt::observed(
                    ReindexOutcome::ReadError(error.to_string()),
                    observed_at,
                );
            }
        };
        let mtime_secs = scouted
            .stamp
            .modified_hint
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(0);

        if let Some(disposition) = catalog_terminal_disposition(&scouted.decision) {
            if let Some(published) = shared.publish_terminal_disposition_at_generation(
                relative_path,
                scouted,
                disposition,
                expected_gen,
                expected_index_state_generation,
            ) {
                debug!("watcher: metadata-terminal admission {relative_path}");
                return ReindexReceipt::published(ReindexOutcome::Skipped, observed_at, published);
            }
            if shared.current_project_generation() == expected_gen
                && shared.published_state().generation != expected_index_state_generation
            {
                trace!(attempt, "watcher: retrying metadata-terminal publication");
                continue;
            }
            trace!("watcher: stale metadata-terminal admission rejected: {relative_path}");
            return ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at);
        }
        if let ScoutDecision::Unavailable { stage, kind } = &scouted.decision {
            if *stage == crate::domain::AccessStage::Metadata
                && *kind == crate::domain::AccessErrorKind::NotFound
            {
                return ReindexReceipt::observed(ReindexOutcome::NotFound, observed_at);
            }
            let disposition = FileDisposition::Unreadable {
                stage: *stage,
                kind: *kind,
            };
            if let Some(published) = shared.publish_terminal_disposition_at_generation(
                relative_path,
                scouted,
                disposition,
                expected_gen,
                expected_index_state_generation,
            ) {
                return ReindexReceipt::published(
                    ReindexOutcome::ReadError("single-path scout unavailable".to_string()),
                    observed_at,
                    published,
                );
            }
            if shared.current_project_generation() == expected_gen
                && shared.published_state().generation != expected_index_state_generation
            {
                trace!(attempt, "watcher: retrying unavailable publication");
                continue;
            }
            return ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at);
        }

        // Generated-output placement is metadata policy too; evaluate it before
        // loading content, matching the cold-walk ordering.
        if let Some(root) = project_root_from_paths(abs_path, relative_path)
            && crate::discovery::is_untracked_generated_output_path(&root, relative_path)
        {
            let decision = ScoutDecision::MetadataOnly {
                reason: MetadataOnlyReason::GeneratedOrVendor,
            };
            let disposition = catalog_terminal_disposition(&decision)
                .expect("metadata-only decision must project to a terminal disposition");
            scouted.decision = decision;
            if let Some(published) = shared.publish_terminal_disposition_at_generation(
                relative_path,
                scouted,
                disposition,
                expected_gen,
                expected_index_state_generation,
            ) {
                return ReindexReceipt::published(ReindexOutcome::Skipped, observed_at, published);
            }
            if shared.current_project_generation() == expected_gen
                && shared.published_state().generation != expected_index_state_generation
            {
                trace!(attempt, "watcher: retrying generated-output publication");
                continue;
            }
            return ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at);
        }

        let targets = match &scouted.decision {
            ScoutDecision::Ingest { targets } => *targets,
            _ => unreachable!("terminal scout decisions return before content ingestion"),
        };

        let language = language.or(scouted.language).unwrap_or(LanguageId::Text);

        let bytes = match stable_read(abs_path, &scouted.stamp) {
            crate::live_index::store::StableReadOutcome::Accepted { bytes, .. } => bytes,
            crate::live_index::store::StableReadOutcome::HardSkip { reason } => {
                let decision = ScoutDecision::HardSkip { reason };
                let disposition = catalog_terminal_disposition(&decision)
                    .expect("hard-skip decision must project to a terminal disposition");
                scouted.decision = decision;
                if let Some(published) = shared.publish_terminal_disposition_at_generation(
                    relative_path,
                    scouted,
                    disposition,
                    expected_gen,
                    expected_index_state_generation,
                ) {
                    return ReindexReceipt::published(
                        ReindexOutcome::Skipped,
                        observed_at,
                        published,
                    );
                }
                if shared.current_project_generation() == expected_gen
                    && shared.published_state().generation != expected_index_state_generation
                {
                    trace!(
                        attempt,
                        "watcher: retrying stable-read hard-skip publication"
                    );
                    continue;
                }
                return ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at);
            }
            crate::live_index::store::StableReadOutcome::Unreadable { stage, kind, .. } => {
                let publication = shared.publish_terminal_disposition_at_generation(
                    relative_path,
                    scouted,
                    FileDisposition::Unreadable { stage, kind },
                    expected_gen,
                    expected_index_state_generation,
                );
                if let Some(published) = publication {
                    return ReindexReceipt::published(
                        ReindexOutcome::ReadError("stable read unavailable".to_string()),
                        observed_at,
                        published,
                    );
                }
                if shared.current_project_generation() == expected_gen
                    && shared.published_state().generation != expected_index_state_generation
                {
                    trace!(
                        attempt,
                        "watcher: retrying stable-read unavailable publication"
                    );
                    continue;
                }
                return ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at);
            }
            crate::live_index::store::StableReadOutcome::UnstableDuringRead => {
                let publication = shared.publish_terminal_disposition_at_generation(
                    relative_path,
                    scouted,
                    FileDisposition::UnstableDuringRead,
                    expected_gen,
                    expected_index_state_generation,
                );
                if let Some(published) = publication {
                    return ReindexReceipt::published(
                        ReindexOutcome::ReadError("file changed during stable read".to_string()),
                        observed_at,
                        published,
                    );
                }
                if shared.current_project_generation() == expected_gen
                    && shared.published_state().generation != expected_index_state_generation
                {
                    trace!(attempt, "watcher: retrying unstable-read publication");
                    continue;
                }
                return ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at);
            }
        };

        // The watcher shares the exact stable-content admission boundary used
        // by cold load. Terminal outcomes are published before hashing or parsing,
        // and the owned byte buffer is discarded on every non-admitted path.
        if let crate::knowledge::StableContentAdmission::MetadataOnly(reason) =
            classify_for_project(abs_path, relative_path, targets, &bytes)
        {
            if let Some(published) = shared.publish_terminal_disposition_at_generation(
                relative_path,
                scouted,
                FileDisposition::MetadataOnly { reason },
                expected_gen,
                expected_index_state_generation,
            ) {
                return ReindexReceipt::published(ReindexOutcome::Skipped, observed_at, published);
            }
            if shared.current_project_generation() == expected_gen
                && shared.published_state().generation != expected_index_state_generation
            {
                trace!(attempt, "watcher: retrying content-policy publication");
                continue;
            }
            return ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at);
        }

        // Compute the hash and compare without holding the publication writer lock.
        let new_hash = hash::digest_hex(&bytes);
        let new_masks = crate::knowledge::masking::compute_masks(
            project_root_from_paths(abs_path, relative_path).as_deref(),
            relative_path,
            &bytes,
        );
        {
            // The resident row, not the query-gated `get_file`: a restored row
            // hidden while its snapshot is verified still proves these bytes
            // are already held, and missing it re-parses and republishes.
            let index = shared.read();
            if let Some(existing) = index.files.get(relative_path)
                && existing.content_hash == new_hash
                && existing.masks() == new_masks.as_slice()
            {
                drop(index);
                if let Some(published) = shared.publish_hash_skip_at_generation(
                    relative_path,
                    mtime_secs,
                    scouted,
                    targets,
                    expected_gen,
                    expected_index_state_generation,
                ) {
                    debug!("watcher: hash-skip {relative_path}");
                    return ReindexReceipt {
                        outcome: ReindexOutcome::HashSkip,
                        observed_at,
                        published: Some(published),
                        snapshot_created: false,
                    };
                }
                if shared.current_project_generation() == expected_gen
                    && shared.published_state().generation != expected_index_state_generation
                {
                    trace!(attempt, "watcher: retrying hash-skip publication");
                    continue;
                }
                return ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at);
            }
        }

        // Parse outside the lock (Tier-1 only).
        let indexed = IndexedFile::from_admitted_bytes(
            project_root_from_paths(abs_path, relative_path).as_deref(),
            relative_path,
            bytes,
            |bytes| {
                parsing::process_file_with_classification(
                    relative_path,
                    bytes,
                    language,
                    FileClassification::for_indexed_path(relative_path, targets),
                )
            },
        )
        .with_mtime(mtime_secs);

        // Commit every observable lane under one source-base fence and one
        // publication boundary. If another update won while this build was
        // off-lock, retry from disk instead of overwriting that newer bundle.
        if let Some(publication) = shared.publish_indexed_file_at_generation(
            relative_path,
            indexed,
            scouted,
            targets,
            expected_gen,
            expected_index_state_generation,
        ) {
            debug!("watcher: re-indexed {relative_path}");
            return ReindexReceipt {
                outcome: ReindexOutcome::Reindexed,
                observed_at,
                published: Some(publication.published),
                snapshot_created: publication.snapshot_created,
            };
        }
        if shared.current_project_generation() == expected_gen
            && shared.published_state().generation != expected_index_state_generation
        {
            trace!(attempt, "watcher: retrying indexed-file publication");
            continue;
        }
        trace!("watcher: stale indexed-file publication rejected: {relative_path}");
        return ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at);
    }

    warn!(
        "watcher: aborting {relative_path} after {MAX_PUBLICATION_ATTEMPTS} concurrent publications"
    );
    shared.mark_pending(expected_gen, [relative_path]);
    ReindexReceipt::observed(ReindexOutcome::PublicationRejected, observed_at)
}

/// Re-index one repository file FROM DISK through the canonical single-file
/// admission seam (embed facade; task #24 / AAP ask 3).
///
/// `relative_path` is the repo-relative, forward-slash path (backslashes are
/// normalized). The file's current bytes are read from
/// `repo_root/relative_path` with the same stable-read, admission, hash-skip,
/// and fenced-publication behavior the watcher applies — an embedder needs no
/// parsing or store internals, and a file the admission gate demotes is
/// recorded as skipped, never silently parsed.
///
/// No retries, no sleeps: a missing file returns [`ReindexResult::NotFound`]
/// immediately (deadline-friendly for in-VM embedders); callers tracking a
/// deletion should follow up with [`remove_file`].
pub fn update_file_from_disk(
    shared: &SharedIndex,
    repo_root: &Path,
    relative_path: &str,
) -> ReindexResult {
    let relative = if cfg!(windows) {
        relative_path.replace('\\', "/")
    } else {
        relative_path.to_string()
    };
    // The embedder's path is caller-supplied: an escape, an absolute path or
    // another spelling of a file is refused before anything is read.
    match crate::discovery::resolve_repo_path(repo_root, &relative) {
        Ok(Some(_)) => {}
        Ok(None) => return ReindexResult::NotFound,
        Err(_) => return ReindexResult::Skipped,
    }
    let abs_path = repo_root.join(&relative);
    let expected_gen = shared.current_project_generation();
    let outcome = admit_and_index_single_path(&relative, &abs_path, shared, expected_gen)
        .into_public_compat();
    // V11 observation lane (Feature 020 Slice 4, T029): an admission that
    // MUTATED the index is observed through the isolated candidate pipeline,
    // permit-free, attributed to the current incarnation (this synchronous
    // facade holds no id across time). D1 applies: the LiveIndex mutation
    // above IS the data plane mid-cut; the lane runs the frozen lifecycle
    // semantics beside it. A hash-skip observed no change.
    if matches!(outcome, ReindexResult::Reindexed) {
        crate::live_index::index_lifecycle::activation::project_source_authority(repo_root)
            .observe_admission_active(&relative);
    }
    outcome
}

/// Bring the index in line with the secret-dismissal store at `repo_root`.
///
/// When the store differs from the one the live verdicts were classified
/// under, every path named by the old or the new records is re-admitted
/// through the canonical single-file seam, which classifies with the current
/// store, so the index lane and the read lane agree again. With no held state
/// recorded, every indexed path is re-admitted. The held state advances only
/// when every re-admission reached a publication boundary; otherwise it keeps
/// a digest no snapshot can match, so the next trigger retries.
pub(crate) fn reconcile_secret_dismissals(
    shared: &SharedIndex,
    repo_root: &Path,
) -> std::collections::BTreeMap<String, ReindexOutcome> {
    let expected_gen = shared.current_project_generation();
    reconcile_secret_dismissals_at_generation(shared, repo_root, expected_gen)
}

/// Reconcile a dismissal-store change captured for one project generation.
/// A periodic checkpoint runs this outside the activation lane; keeping the
/// captured generation lets every publication fence reject a concurrent
/// project switch instead of applying an old root's paths to the new index.
pub(crate) fn reconcile_secret_dismissals_at_generation(
    shared: &SharedIndex,
    repo_root: &Path,
    expected_gen: u64,
) -> std::collections::BTreeMap<String, ReindexOutcome> {
    use crate::knowledge::secret_dismissals as dismissals;
    let current = dismissals::observe_dismissals(repo_root);
    let held = dismissals::held_dismissals(repo_root);
    let mut outcomes = std::collections::BTreeMap::new();
    if held
        .as_ref()
        .is_some_and(|held| held.digest == current.digest)
    {
        return outcomes;
    }
    let mut paths = current.paths.clone();
    match held {
        Some(held) => paths.extend(held.paths),
        None => paths.extend(shared.read().files.keys().cloned()),
    }
    for relative in paths.iter().cloned() {
        // Record paths are store text: only a path that is its own canonical
        // spelling beneath the root is re-admitted.
        if !matches!(
            crate::discovery::resolve_repo_path(repo_root, &relative),
            Ok(Some(_))
        ) {
            continue;
        }
        let abs_path = repo_root.join(&relative);
        let outcome = admit_and_index_single_path(&relative, &abs_path, shared, expected_gen);
        if matches!(outcome, ReindexOutcome::Reindexed) {
            crate::live_index::index_lifecycle::activation::project_source_authority(repo_root)
                .observe_admission_active(&relative);
        }
        outcomes.insert(relative, outcome);
    }
    let settled = !outcomes
        .values()
        .any(|outcome| matches!(outcome, ReindexOutcome::PublicationRejected));
    let held = if settled {
        current
    } else {
        dismissals::HeldDismissals {
            digest: dismissals::UNKNOWN_DISMISSAL_DIGEST.to_string(),
            paths,
        }
    };
    dismissals::set_held_dismissals(repo_root, held);
    outcomes
}

/// Remove one file from the live index (embed facade; task #24 / AAP ask 3).
///
/// Generation-fenced like the watcher's removals: returns `true` when the
/// removal was APPLIED under the current project generation (including the
/// no-op case where the path was not tracked), `false` only when a concurrent
/// retarget invalidated the generation fence.
pub fn remove_file(shared: &SharedIndex, relative_path: &str) -> bool {
    let relative = if cfg!(windows) {
        relative_path.replace('\\', "/")
    } else {
        relative_path.to_string()
    };
    let outcome =
        shared.remove_file_outcome_at_generation(&relative, shared.current_project_generation());
    // V11 observation lane (T029): an applied removal lands as an
    // accumulator invalidation (the dark candidate pipeline carries no
    // removal payload — recorded bridging simplification). Fixture indexes
    // with no bound root have no source authority to observe through.
    // `NothingHeld` observes nothing: no removal happened, and nothing
    // published (the D14 fence) — but the facade contract still reports the
    // fence-held no-op as applied.
    if matches!(outcome, FencedRemoval::Removed(_))
        && let Some(root) = shared.read().indexed_root.clone()
    {
        crate::live_index::index_lifecycle::activation::project_source_authority(&root)
            .observe_removal_active(&relative);
    }
    !matches!(outcome, FencedRemoval::Rejected)
}

pub(crate) fn refuses_observed_admission_into_cold_bootstrap(shared: &SharedIndex) -> bool {
    shared.read().refuses_watcher_observed_admission()
}

pub(crate) fn maybe_reindex_observed<L>(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    language: L,
    expected_gen: u64,
) -> ReindexOutcome
where
    L: Into<Option<LanguageId>>,
{
    if refuses_observed_admission_into_cold_bootstrap(shared) {
        trace!(
            "watcher: refusing observed reindex into cold bootstrap placeholder: {relative_path}"
        );
        return ReindexOutcome::Skipped;
    }
    maybe_reindex(relative_path, abs_path, shared, language, expected_gen)
}

#[must_use]
pub(crate) enum FreshenResult {
    Fresh,
    StaleReindexed,
    StaleRemoved,
    GenerationMismatch,
    PublicationRejected,
    /// The file could not be compared with the disk; the cause is classified
    /// from the operating system's own error (spec 036 FR-019).
    Unconfirmed(crate::discovery::os_response::OsCause),
    /// The row records no modification time and no file is on disk: left in
    /// place as the mtime-only guard did, and never counted as confirmed.
    UnstampedAbsent,
}

/// Return the authoritative `LanguageId` for a complete repository path.
/// Extensionless narrative files and configuration dotfiles are path-classified.
pub(crate) fn supported_language(path: &Path) -> Option<LanguageId> {
    path.to_str().and_then(LanguageId::from_path)
}

pub(crate) enum DiskComparison {
    Same,
    Differs,
    /// The project was retargeted during the comparison (round 3 item 3):
    /// nothing is confirmed and no stamp is saved.
    GenerationChanged,
    Unconfirmed(crate::discovery::os_response::OsCause),
    /// A row with no recorded modification time and no file on disk.
    UnstampedAbsent,
}

/// Compare one indexed file with the disk (spec 036 FR-015, FR-016): size and
/// modification time first; inside the racy window, or when this process never
/// confirmed the content (a restored or freshly loaded row), by content hash.
/// A confirmation by hash is remembered, so the next call trusts the stat
/// again once the window has passed: one hash per file per change.
pub(crate) fn compare_with_disk(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    expected_gen: u64,
) -> DiskComparison {
    use crate::discovery::os_response::{AccessFailure, OsClass, current_budget, retry_transient};

    let budget = current_budget();
    let stat = retry_transient(&budget, Some(abs_path), || {
        #[cfg(test)]
        if let Some(code) = compare_faults::STAT_ERROR.with(std::cell::Cell::get) {
            return Err(AccessFailure::capture(std::io::Error::from_raw_os_error(
                code,
            )));
        }
        crate::paths::path_must_be_regular_non_link(abs_path).map_err(AccessFailure::capture)
    });
    #[cfg(test)]
    if let Some(hook) = compare_faults::AFTER_STAT.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
    let metadata = match stat {
        Ok(metadata) => Some(metadata),
        Err(cause) if cause.class == OsClass::NotFound => None,
        Err(cause) => return DiskComparison::Unconfirmed(cause),
    };
    // Read lock, released before any further I/O.
    let indexed = shared
        .read()
        .get_file(relative_path)
        .map(|file| (file.byte_len, file.mtime_secs, file.content_hash.clone()));
    // Round 3 item 3: a row read after a retarget belongs to another root.
    if shared.current_project_generation() != expected_gen {
        return DiskComparison::GenerationChanged;
    }
    let (metadata, (byte_len, mtime_secs, content_hash)) = match (metadata, indexed) {
        // Nothing on disk and no row: the reindex below confirms the
        // absence (and records it), exactly as the mtime-only guard did.
        (None, None) => return DiskComparison::Differs,
        // A row that never recorded a modification time and has no file
        // behind it (rows built in memory, not from a disk walk): left in
        // place as before, but named for what it is, never "confirmed".
        (None, Some((_, 0, _))) => return DiskComparison::UnstampedAbsent,
        (Some(metadata), Some(indexed)) => (metadata, indexed),
        _ => return DiskComparison::Differs,
    };
    let modified = metadata.modified().ok();
    let disk_mtime_secs = modified
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs());
    // M11: the racy rule reads the filesystem's own clock, the newest
    // modification time it has shown this index, never the host clock.
    let filesystem_now = shared.observe_filesystem_time(modified);
    if metadata.len() != byte_len || disk_mtime_secs != mtime_secs {
        return DiskComparison::Differs;
    }
    if shared
        .verified_stamp(relative_path)
        .is_some_and(|stamp| stamp.trusts(byte_len, modified, &content_hash))
    {
        return DiskComparison::Same;
    }
    // Round 3 item 8: the same size limit as the admission gate's stable
    // read for indexing; a file over it is not confirmed, and is not read.
    #[cfg(test)]
    let limit = compare_faults::HASH_LIMIT
        .with(std::cell::Cell::get)
        .unwrap_or(crate::domain::index::HARD_SKIP_BYTES);
    #[cfg(not(test))]
    let limit = crate::domain::index::HARD_SKIP_BYTES;
    if byte_len > limit {
        return DiskComparison::Unconfirmed(crate::discovery::os_response::OsCause::refused(
            "larger than the indexing size limit",
        ));
    }
    // The read goes through the read gate's own reader: regular files only,
    // no link at the leaf, and a FIFO or device never blocks it (H2).
    let bytes = match retry_transient(&budget, Some(abs_path), || {
        crate::index_lifecycle::guidance::read_gate::read_regular_file(abs_path)
            .map_err(AccessFailure::capture)
    }) {
        Ok(bytes) => bytes,
        Err(cause) if cause.class == OsClass::NotFound => return DiskComparison::Differs,
        Err(cause) => return DiskComparison::Unconfirmed(cause),
    };
    if hash::digest_hex(&bytes) != content_hash {
        return DiskComparison::Differs;
    }
    if shared.current_project_generation() != expected_gen {
        return DiskComparison::GenerationChanged;
    }
    shared.record_verified_stamp(
        relative_path,
        crate::live_index::store::VerifiedStamp {
            size: byte_len,
            modified,
            content_hash,
            filesystem_now,
        },
    );
    DiskComparison::Same
}

/// Test-only fault injection for [`compare_with_disk`] (spec 036 FR-037): a
/// raw OS code the stat fails with, and a hook that runs between the stat and
/// the content read.
#[cfg(test)]
pub(crate) mod compare_faults {
    thread_local! {
        pub(crate) static STAT_ERROR: std::cell::Cell<Option<i32>> =
            const { std::cell::Cell::new(None) };
        pub(crate) static AFTER_STAT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        /// A smaller content-read size limit than the admission gate's.
        pub(crate) static HASH_LIMIT: std::cell::Cell<Option<u64>> =
            const { std::cell::Cell::new(None) };
    }
}

/// Size, modification-time and racy-content freshness check for one file.
///
/// Compares the file on disk with the indexed row ([`compare_with_disk`]).
/// If they differ (or the file is not yet indexed), re-indexes it
/// immediately before the caller proceeds. A failed comparison is
/// [`FreshenResult::Unconfirmed`] with its classified cause, never `Fresh`.
///
/// Returns a structured freshness outcome so callers can distinguish a
/// confirmed deletion from a stale project-generation mismatch.
pub(crate) fn freshen_file_if_stale(
    relative_path: &str,
    abs_path: &Path,
    shared: &SharedIndex,
    expected_gen: u64,
    authority: &crate::live_index::index_lifecycle::activation::ProjectSourceAuthority,
    observer: crate::live_index::index_lifecycle::observer::ObserverId,
) -> FreshenResult {
    if shared.current_project_generation() != expected_gen {
        if shared.remove_file_at_generation(relative_path, expected_gen)
            && authority.observe_removal(observer, relative_path).is_err()
        {
            debug!("freshen: stale incarnation's removal observation refused");
        }
        return FreshenResult::GenerationMismatch;
    }

    // H2: confinement BEFORE any I/O. A spelling that resolves outside the
    // repository (a directory swapped for a junction or symlink) is never
    // read, and is reported as not confirmed, never as fresh.
    if let Some(root) = abs_path
        .ancestors()
        .nth(std::path::Path::new(relative_path).components().count())
        && crate::index_lifecycle::guidance::read_gate::resolve_repo_path(root, relative_path)
            .is_err_and(|message| message.contains("outside the repository"))
    {
        return FreshenResult::Unconfirmed(crate::discovery::os_response::OsCause::refused(
            "resolves outside the repository",
        ));
    }
    match compare_with_disk(relative_path, abs_path, shared, expected_gen) {
        DiskComparison::Same => return FreshenResult::Fresh,
        DiskComparison::GenerationChanged => return FreshenResult::GenerationMismatch,
        DiskComparison::Unconfirmed(cause) => return FreshenResult::Unconfirmed(cause),
        DiskComparison::UnstampedAbsent => return FreshenResult::UnstampedAbsent,
        DiskComparison::Differs => {}
    }

    // 3. Stale — re-index
    let language = supported_language(abs_path);

    debug!("freshness guard: stale file detected, re-indexing {relative_path}");
    let result = maybe_reindex_observed(relative_path, abs_path, shared, language, expected_gen);
    // V11 observation lane (C4c): observe on the mutation EVIDENCE (the
    // reindex outcome), before the generation re-check — a commit that landed
    // just ahead of a reload must still be observed; a spurious observation
    // only dirties the next cut, a missed one loses the change.
    if matches!(result, ReindexOutcome::Reindexed)
        && authority
            .observe_admission(observer, relative_path)
            .is_err()
    {
        debug!("freshen: stale incarnation's admission observation refused");
    }
    if matches!(result, ReindexOutcome::Removed)
        && authority.observe_removal(observer, relative_path).is_err()
    {
        debug!("freshen: stale incarnation's removal observation refused");
    }
    if shared.current_project_generation() != expected_gen {
        if shared.remove_file_at_generation(relative_path, expected_gen)
            && authority.observe_removal(observer, relative_path).is_err()
        {
            debug!("freshen: stale incarnation's removal observation refused");
        }
        return FreshenResult::GenerationMismatch;
    }

    match result {
        ReindexOutcome::HashSkip | ReindexOutcome::Reindexed => FreshenResult::StaleReindexed,
        // The re-read failed: the stale row was reconciled to a terminal
        // disposition, but the file itself was not confirmed.
        ReindexOutcome::ReadError(message) => FreshenResult::Unconfirmed(
            crate::discovery::os_response::recorded_failure(abs_path).unwrap_or_else(|| {
                crate::discovery::os_response::classify(&std::io::Error::other(message), None, None)
            }),
        ),
        // Admission demoted the file to Tier 2/3: the index WAS reconciled
        // (any prior Tier-1 entry removed, skip record recorded), so the file is
        // no longer parsed/indexed. Report it as a refresh — the caller's stale
        // state has been resolved — without claiming the file is still indexed.
        ReindexOutcome::Skipped => FreshenResult::StaleReindexed,
        ReindexOutcome::NotFound | ReindexOutcome::Removed => {
            shared.forget_verified_stamp(relative_path);
            FreshenResult::StaleRemoved
        }
        ReindexOutcome::PublicationRejected => FreshenResult::PublicationRejected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_index::LiveIndex;

    /// `freshen_file_if_stale` of `path` under `root` at the current generation.
    fn freshen_at(shared: &SharedIndex, root: &Path, path: &str, generation: u64) -> FreshenResult {
        let authority =
            crate::live_index::index_lifecycle::activation::project_source_authority(root);
        let observer = authority.active_observer();
        freshen_file_if_stale(
            path,
            &root.join(path),
            shared,
            generation,
            &authority,
            observer,
        )
    }

    #[test]
    fn readmitting_an_untouched_file_publishes_nothing() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        let source = project.path().join("src/db.rs");
        std::fs::write(&source, "pub fn connect() {}\n").unwrap();
        let shared = LiveIndex::load(project.path()).unwrap();
        let before = shared.published_generation();

        let receipt = admit_and_index_single_path_with_receipt(
            "src/db.rs",
            &source,
            &shared,
            shared.current_project_generation(),
        );

        assert!(matches!(receipt.outcome, ReindexOutcome::HashSkip));
        assert_eq!(
            shared.published_generation().publication_generation,
            before.publication_generation,
            "the same bytes, stamp and plan must not publish a new generation"
        );
    }

    fn set_mtime(path: &Path, time: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    /// Review round 3 item 2: a file stamped years ahead must not end the
    /// racy window for every other file: a same-size edit inside one mtime
    /// tick is still found by content.
    #[test]
    fn a_future_dated_file_does_not_end_the_racy_window() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("future.rs"), "fn f() {}\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "fn b() {}\n").unwrap();
        let future =
            std::time::SystemTime::now() + std::time::Duration::from_secs(5 * 365 * 86_400);
        set_mtime(&dir.path().join("future.rs"), future);
        let shared = LiveIndex::load(dir.path()).unwrap();
        let generation = shared.current_project_generation();
        // The future file is observed, then b.rs is confirmed by content.
        let _ = freshen_at(&shared, dir.path(), "future.rs", generation);
        assert!(matches!(
            freshen_at(&shared, dir.path(), "b.rs", generation),
            FreshenResult::Fresh
        ));
        let stamp = std::fs::metadata(dir.path().join("b.rs"))
            .unwrap()
            .modified()
            .unwrap();
        std::fs::write(dir.path().join("b.rs"), "fn c() {}\n").unwrap();
        set_mtime(&dir.path().join("b.rs"), stamp);
        assert!(
            matches!(
                freshen_at(&shared, dir.path(), "b.rs", generation),
                FreshenResult::StaleReindexed
            ),
            "a same-size edit in the same tick must be found by content"
        );
    }

    /// Review round 3 item 3: a retarget between the stat and the hash must
    /// not confirm one root's row against another root's file, nor stamp it.
    #[test]
    fn a_retarget_during_the_comparison_confirms_nothing() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for dir in [&a, &b] {
            std::fs::write(dir.path().join("lib.rs"), "pub fn same() {}\n").unwrap();
        }
        let shared = LiveIndex::load(a.path()).unwrap();
        let generation = shared.current_project_generation();
        let (retarget, root_b) = (shared.clone(), b.path().to_path_buf());
        compare_faults::AFTER_STAT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || retarget.reload(&root_b).unwrap()));
        });
        let result = freshen_at(&shared, a.path(), "lib.rs", generation);
        assert!(
            matches!(result, FreshenResult::GenerationMismatch),
            "the comparison must report the retarget"
        );
        assert!(
            shared.verified_stamp("lib.rs").is_none(),
            "no stamp is saved under the new generation"
        );
    }

    /// Review round 3 item 4: an editor's delete-then-rename save still gets
    /// its vanish waits after a locked file used up the call's retry budget.
    #[test]
    fn a_save_by_rename_survives_a_spent_call_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, "pub fn a() {}\n").unwrap();
        let shared = LiveIndex::load(dir.path()).unwrap();
        let generation = shared.current_project_generation();
        std::fs::remove_file(&path).unwrap();
        let writer = {
            let path = path.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(30));
                std::fs::write(path, "pub fn renamed() {}\n").unwrap();
            })
        };
        let result = crate::discovery::os_response::with_spent_call_budget(|| {
            freshen_at(&shared, dir.path(), "a.rs", generation)
        });
        writer.join().unwrap();
        assert!(
            matches!(result, FreshenResult::StaleReindexed),
            "the re-saved file is re-indexed, not evicted"
        );
        assert!(shared.read().get_file("a.rs").is_some());
    }

    /// Review round 3 item 8: the content read obeys the admission gate's
    /// size limit; a file over it is not confirmed, and is never read.
    #[test]
    fn a_file_over_the_size_limit_is_not_read_for_its_hash() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "pub fn a() {}\n").unwrap();
        let shared = LiveIndex::load(dir.path()).unwrap();
        let generation = shared.current_project_generation();
        compare_faults::HASH_LIMIT.with(|limit| limit.set(Some(4)));
        let result = freshen_at(&shared, dir.path(), "a.rs", generation);
        compare_faults::HASH_LIMIT.with(|limit| limit.set(None));
        match result {
            FreshenResult::Unconfirmed(cause) => assert!(
                cause.describe().contains("size limit"),
                "{}",
                cause.describe()
            ),
            _ => panic!("a file over the limit must not be confirmed"),
        }
    }

    /// Task #24: the facade per-file entry points drive the SAME admission
    /// seam — index a new file, see its symbols, update it, remove it — with
    /// no parsing/store imports below the facade.
    #[test]
    fn facade_update_and_remove_round_trip() {
        let dir = tempfile::TempDir::new().expect("root");
        std::fs::write(
            dir.path().join("lib.rs"),
            "pub fn first() {}
",
        )
        .expect("seed");
        let shared = LiveIndex::load(dir.path()).expect("cold load");
        assert_eq!(shared.read().file_count(), 1);

        // New file appears through the seam.
        std::fs::write(
            dir.path().join("extra.rs"),
            "pub fn second() {}
",
        )
        .expect("new file");
        let outcome = update_file_from_disk(&shared, dir.path(), "extra.rs");
        assert!(
            matches!(outcome, ReindexResult::Reindexed),
            "new file must be admitted and parsed, got {outcome:?}"
        );
        assert_eq!(shared.read().file_count(), 2);

        // Unchanged content is hash-skipped, not re-parsed.
        let outcome = update_file_from_disk(&shared, dir.path(), "extra.rs");
        assert!(
            matches!(outcome, ReindexResult::HashSkip),
            "unchanged file must hash-skip, got {outcome:?}"
        );

        // Edited content re-parses.
        std::fs::write(
            dir.path().join("extra.rs"),
            "pub fn renamed() {}
",
        )
        .expect("edit");
        let outcome = update_file_from_disk(&shared, dir.path(), "extra.rs");
        assert!(
            matches!(outcome, ReindexResult::Reindexed),
            "edited file must re-parse, got {outcome:?}"
        );

        // Removal is fenced: applied under the current generation (a second
        // removal is an applied no-op, still fence-true).
        assert!(remove_file(&shared, "extra.rs"), "tracked file removes");
        assert_eq!(shared.read().file_count(), 1);
        assert!(
            remove_file(&shared, "extra.rs"),
            "no-op removal still passes the generation fence"
        );
        assert_eq!(shared.read().file_count(), 1);

        // Missing file reports NotFound without retries.
        let outcome = update_file_from_disk(&shared, dir.path(), "ghost.rs");
        assert!(
            matches!(outcome, ReindexResult::NotFound),
            "missing file must be NotFound, got {outcome:?}"
        );
    }

    #[test]
    fn javascript_module_aliases_extract_symbols_on_cold_load_and_update() {
        let dir = tempfile::TempDir::new().unwrap();
        let modules = [
            (
                "module.cjs",
                "function common_before() { return 1; }\nmodule.exports = common_before;\n",
                "common_before",
            ),
            (
                "module.mjs",
                "export function module_before() { return 1; }\n",
                "module_before",
            ),
        ];
        for (path, source, _) in modules {
            std::fs::write(dir.path().join(path), source).unwrap();
        }
        let shared = LiveIndex::load(dir.path()).unwrap();
        for (path, source, before) in modules {
            {
                let index = shared.read();
                let file = index.get_file(path).expect("cold module must be indexed");
                assert_eq!(file.language, LanguageId::JavaScript);
                assert!(file.classification.is_code());
                assert!(file.symbols.iter().any(|symbol| symbol.name == before));
            }
            let after = before.replace("_before", "_after");
            std::fs::write(dir.path().join(path), source.replace("_before", "_after")).unwrap();
            assert!(matches!(
                update_file_from_disk(&shared, dir.path(), path),
                ReindexResult::Reindexed
            ));
            let index = shared.read();
            let file = index
                .get_file(path)
                .expect("updated module must be indexed");
            assert_eq!(file.language, LanguageId::JavaScript);
            assert!(file.symbols.iter().any(|symbol| symbol.name == after));
            assert!(!file.symbols.iter().any(|symbol| symbol.name == before));
        }
    }

    #[test]
    fn javascript_module_aliases_mask_credentials_on_cold_load_and_update() {
        for extension in ["cjs", "mjs"] {
            let dir = tempfile::TempDir::new().unwrap();
            let safe = format!("safe.{extension}");
            let guarded = format!("guarded.{extension}");
            let canary = ["runtime", "-", "canary", "-", "segment"].concat();
            let sensitive = format!("const password = \"{canary}\";\nfunction withheld() {{}}\n");
            std::fs::write(dir.path().join(&safe), "function safe_function() {}\n").unwrap();
            std::fs::write(dir.path().join(&guarded), &sensitive).unwrap();
            let shared = LiveIndex::load(dir.path()).unwrap();
            let masked = |path: &str| {
                let index = shared.read();
                let file = index.get_file(path).expect("credential files are indexed");
                assert_eq!(file.language, LanguageId::JavaScript);
                assert!(file.symbols.iter().any(|symbol| symbol.name == "withheld"));
                !String::from_utf8_lossy(&file.content).contains(&canary)
            };
            assert!(masked(&guarded), "cold admission must mask credentials");
            std::fs::write(dir.path().join(&safe), &sensitive).unwrap();
            update_file_from_disk(&shared, dir.path(), &safe);
            assert!(
                masked(&safe),
                "changed-file admission must mask credentials"
            );
        }
    }

    const OUTBOUND_LINK_SECRET: &str = "OUTBOUND_LINK_SECRET_7f3a9c2e";

    fn plant_outbound_secret(repo: &Path) -> (tempfile::TempDir, &'static str) {
        let outside = tempfile::TempDir::new().expect("outside");
        std::fs::write(
            outside.path().join("secret.txt"),
            format!("{OUTBOUND_LINK_SECRET}\n"),
        )
        .expect("secret");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), repo.join("junc")).expect("dir symlink");
            (outside, "junc/secret.txt")
        }
        #[cfg(windows)]
        {
            let junction = repo.join("junc");
            let status = crate::process_util::hidden_command("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(outside.path())
                .output()
                .expect("mklink");
            assert!(
                status.status.success(),
                "mklink /J failed: {}",
                String::from_utf8_lossy(&status.stderr)
            );
            (outside, "junc/secret.txt")
        }
    }

    #[test]
    fn outbound_link_single_path_ingest_skips_nested_secret() {
        let dir = tempfile::TempDir::new().expect("repo");
        std::fs::write(dir.path().join("plain.rs"), "pub fn plain() {}\n").expect("plain");
        let (_outside, link_path) = plant_outbound_secret(dir.path());
        let shared = LiveIndex::load(dir.path()).expect("load");
        let outcome = update_file_from_disk(&shared, dir.path(), link_path);
        assert!(
            matches!(outcome, ReindexResult::Skipped),
            "nested outbound ingest must skip, got {outcome:?}"
        );
        assert!(
            shared.read().get_file(link_path).is_none()
                || shared.read().get_file(link_path).is_some_and(|file| {
                    !String::from_utf8_lossy(&file.content).contains(OUTBOUND_LINK_SECRET)
                }),
            "ingest must not publish the outside secret"
        );
        let plain = update_file_from_disk(&shared, dir.path(), "plain.rs");
        assert!(
            matches!(plain, ReindexResult::HashSkip | ReindexResult::Reindexed),
            "ordinary file must still ingest, got {plain:?}"
        );
    }

    /// Feature 020 Slice 4, T029 (observation lane): every facade admission
    /// that MUTATED the index also drives the isolated candidate pipeline to
    /// its commit point, permit-free; a hash-skip observes no change and
    /// commits nothing.
    #[test]
    fn facade_admission_feeds_the_observation_lane() {
        let dir = tempfile::TempDir::new().expect("root");
        std::fs::write(dir.path().join("lib.rs"), "pub fn first() {}\n").expect("seed");
        let shared = LiveIndex::load(dir.path()).expect("cold load");
        let authority =
            crate::live_index::index_lifecycle::activation::project_source_authority(dir.path());
        assert_eq!(authority.committed_observations("extra.rs"), 0);

        std::fs::write(dir.path().join("extra.rs"), "pub fn second() {}\n").expect("new file");
        assert!(matches!(
            update_file_from_disk(&shared, dir.path(), "extra.rs"),
            ReindexResult::Reindexed
        ));
        assert_eq!(
            authority.committed_observations("extra.rs"),
            1,
            "an admitted mutation must reach the candidate commit point"
        );

        assert!(matches!(
            update_file_from_disk(&shared, dir.path(), "extra.rs"),
            ReindexResult::HashSkip
        ));
        assert_eq!(
            authority.committed_observations("extra.rs"),
            1,
            "a hash-skip observed no change and commits nothing"
        );

        std::fs::write(dir.path().join("extra.rs"), "pub fn renamed() {}\n").expect("edit");
        assert!(matches!(
            update_file_from_disk(&shared, dir.path(), "extra.rs"),
            ReindexResult::Reindexed
        ));
        assert_eq!(authority.committed_observations("extra.rs"), 2);

        assert!(remove_file(&shared, "extra.rs"));
        assert_eq!(
            authority.committed_observations("extra.rs"),
            2,
            "a removal rides the accumulator, not the candidate pipeline \
             (dark bridging: no removal payload exists yet)"
        );
    }

    /// The cold walk never follows a symlink, so the single-path lane shared by
    /// the watcher, freshen-on-read and the embed facade must not either. A link
    /// that arrives through a checkout would otherwise publish its target's bytes
    /// under the in-repo name.
    #[test]
    fn single_path_admission_does_not_follow_symlinks() {
        let root = tempfile::TempDir::new().expect("root");
        let outside = tempfile::TempDir::new().expect("outside");
        std::fs::write(
            outside.path().join("secret.txt"),
            "placeholder-fixture-value\n",
        )
        .expect("outside file");
        std::fs::create_dir_all(root.path().join("docs")).expect("docs");
        std::fs::write(root.path().join("lib.rs"), "pub fn first() {}\n").expect("seed");
        let shared = LiveIndex::load(root.path()).expect("cold load");

        #[cfg(unix)]
        let links = (
            std::os::unix::fs::symlink(
                outside.path().join("secret.txt"),
                root.path().join("docs/setup.txt"),
            ),
            std::os::unix::fs::symlink(outside.path(), root.path().join("linked")),
        );
        #[cfg(windows)]
        let links = (
            std::os::windows::fs::symlink_file(
                outside.path().join("secret.txt"),
                root.path().join("docs/setup.txt"),
            ),
            std::os::windows::fs::symlink_dir(outside.path(), root.path().join("linked")),
        );
        let mut exercised = Vec::new();
        match links.0 {
            Ok(()) => exercised.push("docs/setup.txt"),
            Err(error) => eprintln!("cannot create a file symlink here ({error}); skipped"),
        }
        match links.1 {
            Ok(()) => exercised.push("linked/secret.txt"),
            Err(error) => eprintln!("cannot create a directory symlink here ({error}); skipped"),
        }

        for relative in exercised {
            let outcome = admit_and_index_single_path(
                relative,
                &root.path().join(relative),
                &shared,
                shared.current_project_generation(),
            );
            assert!(
                matches!(outcome, ReindexOutcome::Skipped),
                "{relative} must be skipped like the cold walk skips it, got {outcome:?}"
            );
            assert!(
                shared.read().get_file(relative).is_none(),
                "{relative} was published through a symlink"
            );
        }
    }

    /// Detected at runtime rather than by `cfg`, so the case-alias checks run on
    /// every case-insensitive filesystem, including default macOS volumes.
    fn filesystem_is_case_insensitive(dir: &Path) -> bool {
        let probe = dir.join("case_probe.tmp");
        std::fs::write(&probe, b"").expect("case probe");
        let insensitive = dir.join("CASE_PROBE.TMP").exists();
        std::fs::remove_file(&probe).expect("remove case probe");
        insensitive
    }

    /// The embed facade takes a caller-supplied path, so it must refuse every
    /// spelling the server's entry points refuse: an escape, an absolute path,
    /// and another spelling of a file, which would index it under a second key.
    #[test]
    fn facade_refuses_paths_that_are_not_the_files_own_name_beneath_the_root() {
        let root = tempfile::TempDir::new().expect("root");
        let outside = tempfile::TempDir::new().expect("outside");
        std::fs::write(
            outside.path().join("secret.txt"),
            "placeholder-fixture-value\n",
        )
        .expect("outside file");
        std::fs::create_dir_all(root.path().join(".aws")).expect("aws dir");
        std::fs::write(
            root.path().join(".aws/credentials"),
            "placeholder-fixture-value\n",
        )
        .expect("credential fixture");
        std::fs::write(root.path().join("lib.rs"), "pub fn first() {}\n").expect("seed");
        std::fs::create_dir_all(root.path().join("src")).expect("src dir");
        std::fs::write(root.path().join("src/x.rs"), "pub fn x() {}\n").expect("src file");
        let shared = LiveIndex::load(root.path()).expect("cold load");

        let outside_name = outside
            .path()
            .file_name()
            .expect("tempdir name")
            .to_string_lossy()
            .into_owned();
        let mut refused = vec![
            format!("../{outside_name}/secret.txt"),
            outside
                .path()
                .join("secret.txt")
                .to_string_lossy()
                .into_owned(),
            ".aws/credentials.".to_string(),
            ".aws//credentials".to_string(),
            ".aws/./credentials".to_string(),
            "src/./x.rs".to_string(),
        ];
        if filesystem_is_case_insensitive(root.path()) {
            refused.push("LIB.RS".to_string());
        } else {
            eprintln!("case-sensitive filesystem; case alias skipped");
        }

        for spelling in refused {
            let result = update_file_from_disk(&shared, root.path(), &spelling);
            assert!(
                !matches!(result, ReindexResult::Reindexed | ReindexResult::HashSkip),
                "{spelling:?} was admitted: {result:?}"
            );
            let key = spelling.replace('\\', "/");
            assert!(
                shared.read().get_file(&key).is_none(),
                "{spelling:?} was published into the index"
            );
        }
    }

    /// A watcher event can carry a non-canonical spelling, such as an 8.3 short
    /// name. The single-path lane must not index the file under that key.
    #[test]
    fn single_path_admission_refuses_non_canonical_spellings() {
        let root = tempfile::TempDir::new().expect("root");
        std::fs::create_dir_all(root.path().join("src")).expect("src");
        std::fs::write(root.path().join("src/lib.rs"), "pub fn first() {}\n").expect("seed");
        std::fs::write(
            root.path().join("src/longer_module_name.rs"),
            "pub fn second() {}\n",
        )
        .expect("long name");
        let shared = LiveIndex::load(root.path()).expect("cold load");

        let mut aliases = Vec::new();
        if filesystem_is_case_insensitive(root.path()) {
            aliases.push("SRC/LIB.RS");
        } else {
            eprintln!("case-sensitive filesystem; case alias skipped");
        }
        if root.path().join("src/LONGER~1.RS").is_file() {
            aliases.push("src/LONGER~1.RS");
        } else {
            eprintln!("8.3 short names are not generated here; short-name alias skipped");
        }

        for alias in aliases {
            let outcome = admit_and_index_single_path(
                alias,
                &root.path().join(alias),
                &shared,
                shared.current_project_generation(),
            );
            assert!(
                matches!(outcome, ReindexOutcome::Skipped),
                "{alias} must be skipped, got {outcome:?}"
            );
            assert!(
                shared.read().get_file(alias).is_none(),
                "{alias} was published under a second key"
            );
        }
    }

    #[test]
    fn reindex_receipt_remains_exact_after_later_publication() {
        let dir = tempfile::TempDir::new().expect("root");
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, "pub fn first() {}\n").expect("seed");
        let shared = LiveIndex::load(dir.path()).expect("cold load");
        let expected_gen = shared.current_project_generation();

        std::fs::write(&path, "pub fn second() {}\n").expect("first edit");
        let second =
            admit_and_index_single_path_with_receipt("lib.rs", &path, &shared, expected_gen);
        assert_eq!(second.outcome, ReindexOutcome::Reindexed);
        assert!(second.snapshot_created);
        let second_published = second.published.expect("second publication receipt");
        let second_fence = PublicationFence::from_published(&second_published);

        let unchanged =
            admit_and_index_single_path_with_receipt("lib.rs", &path, &shared, expected_gen);
        assert_eq!(unchanged.outcome, ReindexOutcome::HashSkip);
        assert!(!unchanged.snapshot_created);
        let unchanged_published = unchanged.published.expect("hash-skip publication receipt");
        assert!(
            unchanged_published
                .live
                .get_file("lib.rs")
                .expect("hash-skip file")
                .symbols
                .iter()
                .any(|symbol| symbol.name == "second")
        );

        std::fs::write(&path, "pub fn third() {}\n").expect("second edit");
        let third =
            admit_and_index_single_path_with_receipt("lib.rs", &path, &shared, expected_gen);
        assert_eq!(third.outcome, ReindexOutcome::Reindexed);
        let third_published = third.published.expect("third publication receipt");
        let third_fence = PublicationFence::from_published(&third_published);
        assert_ne!(second_fence, third_fence);

        let second_file = second_published
            .live
            .get_file("lib.rs")
            .expect("second file");
        assert!(
            second_file
                .symbols
                .iter()
                .any(|symbol| symbol.name == "second")
        );
        assert!(
            !second_file
                .symbols
                .iter()
                .any(|symbol| symbol.name == "third")
        );
        assert!(
            !unchanged_published
                .live
                .get_file("lib.rs")
                .expect("immutable hash-skip file")
                .symbols
                .iter()
                .any(|symbol| symbol.name == "third")
        );
        assert!(
            third_published
                .live
                .get_file("lib.rs")
                .expect("third file")
                .symbols
                .iter()
                .any(|symbol| symbol.name == "third")
        );

        assert!(
            shared
                .take_pre_update_snapshot_for_publication_at_generation(
                    "lib.rs",
                    expected_gen,
                    second_fence,
                )
                .is_none(),
            "the old receipt must not drain the later publication's snapshot"
        );
        let third_baseline = shared
            .take_pre_update_snapshot_for_publication_at_generation(
                "lib.rs",
                expected_gen,
                third_fence,
            )
            .expect("third publication owns the current snapshot");
        assert!(
            third_baseline
                .symbols
                .iter()
                .any(|symbol| symbol.name == "second")
        );
    }

    #[test]
    fn bridge_only_publication_does_not_invalidate_live_index_reindex_cas() {
        let dir = tempfile::TempDir::new().expect("root");
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, "pub fn before() {}\n").expect("seed");
        let shared = LiveIndex::load(dir.path()).expect("cold load");
        let before = shared.published_generation();
        let health_generation = before.health.generation;

        let prepared = shared.prepare_bridge_rebuild();
        assert!(shared.publish_prepared_bridge(prepared));
        let bridge_only = shared.published_generation();
        assert!(
            bridge_only.publication_generation > before.publication_generation,
            "bridge publication must advance the full publication bundle"
        );
        assert_eq!(
            bridge_only.health.generation, health_generation,
            "bridge publication must retain the live-index health base"
        );

        std::fs::write(&path, "pub fn after() {}\n").expect("edit");
        let receipt = admit_and_index_single_path_with_receipt(
            "lib.rs",
            &path,
            &shared,
            shared.current_project_generation(),
        );
        assert_eq!(receipt.outcome, ReindexOutcome::Reindexed);
        assert!(
            receipt
                .published
                .expect("winning reindex publication")
                .live
                .get_file("lib.rs")
                .expect("reindexed file")
                .symbols
                .iter()
                .any(|symbol| symbol.name == "after")
        );
    }

    #[test]
    fn stale_not_found_fence_preserves_recreated_file_and_reports_rejection() {
        let dir = tempfile::TempDir::new().expect("root");
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, "pub fn first() {}\n").expect("seed");
        let shared = LiveIndex::load(dir.path()).expect("cold load");

        std::fs::remove_file(&path).expect("simulate missing observation");
        let absence_fence = shared.publication_fence();

        std::fs::write(&path, "pub fn recreated() {}\n").expect("recreate");
        assert_eq!(
            finalize_missing_file(
                &shared,
                "lib.rs",
                &path,
                shared.current_project_generation(),
                absence_fence,
            ),
            ReindexOutcome::PublicationRejected,
            "a rejected stale removal must not claim the file was removed"
        );
        assert!(
            shared
                .read()
                .get_file("lib.rs")
                .expect("last-valid indexed file remains")
                .symbols
                .iter()
                .any(|symbol| symbol.name == "first")
        );
        assert!(
            std::fs::read_to_string(&path)
                .expect("recreated disk file")
                .contains("recreated")
        );
    }

    #[test]
    fn missing_file_finalization_ignores_unrelated_same_project_publication() {
        let dir = tempfile::TempDir::new().expect("root");
        let a_path = dir.path().join("a.rs");
        let b_path = dir.path().join("b.rs");
        std::fs::write(&a_path, "pub fn a_before() {}\n").expect("seed a");
        std::fs::write(&b_path, "pub fn b_before() {}\n").expect("seed b");
        let shared = LiveIndex::load(dir.path()).expect("cold load");
        let expected_gen = shared.current_project_generation();

        std::fs::remove_file(&a_path).expect("observe a missing");
        let absence_fence = shared.publication_fence();

        std::fs::write(&b_path, "pub fn b_after() {}\n").expect("edit b");
        let b_receipt =
            admit_and_index_single_path_with_receipt("b.rs", &b_path, &shared, expected_gen);
        assert_eq!(b_receipt.outcome, ReindexOutcome::Reindexed);
        let after_b = shared.publication_fence();
        assert_eq!(after_b.project_generation, absence_fence.project_generation);
        assert_ne!(
            after_b.publication_generation, absence_fence.publication_generation,
            "the regression requires an intervening unrelated publication"
        );

        assert_eq!(
            finalize_missing_file(&shared, "a.rs", &a_path, expected_gen, absence_fence,),
            ReindexOutcome::Removed,
            "an unrelated publication must not prevent convergence to disk absence"
        );
        let published = shared.published_generation();
        assert!(published.live.get_file("a.rs").is_none());
        assert!(
            published
                .live
                .get_file("b.rs")
                .expect("unrelated publication survives")
                .symbols
                .iter()
                .any(|symbol| symbol.name == "b_after")
        );
    }

    #[test]
    fn stale_project_generation_cannot_remove_from_rebound_project() {
        let project_a = tempfile::TempDir::new().expect("project A");
        let project_b = tempfile::TempDir::new().expect("project B");
        std::fs::write(project_a.path().join("lib.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(project_b.path().join("lib.rs"), "pub fn b() {}\n").unwrap();
        let shared = LiveIndex::load(project_a.path()).expect("load A");
        let stale_gen = shared.current_project_generation();
        shared.reload(project_b.path()).expect("rebind to B");
        let rebound_fence = shared.publication_fence();

        assert_eq!(
            finalize_missing_file(
                &shared,
                "lib.rs",
                &project_a.path().join("lib.rs"),
                stale_gen,
                rebound_fence,
            ),
            ReindexOutcome::PublicationRejected
        );
        assert!(
            shared
                .read()
                .get_file("lib.rs")
                .expect("B file survives stale absence finalization")
                .symbols
                .iter()
                .any(|symbol| symbol.name == "b")
        );

        let publication_before = shared.publication_fence();
        let excluded = read_and_index_with_receipt(
            ".git/config",
            &project_b.path().join(".git/config"),
            &shared,
            None::<LanguageId>,
            stale_gen,
        );
        assert_eq!(excluded.outcome, ReindexOutcome::PublicationRejected);
        assert_eq!(shared.publication_fence(), publication_before);
        assert!(shared.read().get_file("lib.rs").is_some());
    }

    #[test]
    fn outbound_link_freshen_skips_and_does_not_index_secret() {
        let dir = tempfile::TempDir::new().expect("repo");
        let plain_marker = "OUTBOUND_LINK_PLAIN_ok";
        std::fs::write(
            dir.path().join("plain.rs"),
            format!("fn plain() {{ let _ = \"{plain_marker}\"; }}\n"),
        )
        .expect("plain");
        let (_outside, link_path) = plant_outbound_secret(dir.path());
        let shared = LiveIndex::load(dir.path()).expect("load");
        let expected_gen = shared.current_project_generation();
        let authority =
            crate::live_index::index_lifecycle::activation::project_source_authority(dir.path());
        let outcome = freshen_file_if_stale(
            link_path,
            &dir.path().join(link_path),
            &shared,
            expected_gen,
            &authority,
            authority.active_observer(),
        );
        // Review H2: a path that resolves outside the repository is never
        // read and never reported fresh; it is not confirmed.
        assert!(
            matches!(outcome, FreshenResult::Unconfirmed(_)),
            "outbound path must skip reindex and stay unconfirmed"
        );
        assert!(
            shared.read().get_file(link_path).is_none()
                || shared.read().get_file(link_path).is_some_and(|file| {
                    !String::from_utf8_lossy(&file.content).contains(OUTBOUND_LINK_SECRET)
                }),
            "freshen must not index the outside secret"
        );

        let plain_abs = dir.path().join("plain.rs");
        let _ = freshen_file_if_stale(
            "plain.rs",
            &plain_abs,
            &shared,
            expected_gen,
            &authority,
            authority.active_observer(),
        );
        let guard = shared.read();
        let plain = guard.get_file("plain.rs").expect("plain indexed");
        assert!(
            String::from_utf8_lossy(&plain.content).contains(plain_marker),
            "ordinary file must remain readable"
        );
    }

    #[test]
    fn an_aborted_file_stays_pending_until_it_is_published() {
        let dir = tempfile::TempDir::new().expect("root");
        let path = dir.path().join("a.rs");
        let other = dir.path().join("b.rs");
        std::fs::write(&path, "pub fn a() {}\n").expect("seed");
        let shared = LiveIndex::load(dir.path()).expect("cold load");
        let generation = shared.current_project_generation();
        std::fs::write(&path, "pub fn a_changed() {}\n").expect("change");
        let mut rival = 0;

        let receipt = read_and_index_with_stable_read_receipt(
            "a.rs",
            &path,
            &shared,
            None,
            generation,
            |abs: &Path, stamp: &crate::domain::FileStamp| {
                rival += 1;
                std::fs::write(&other, format!("pub fn rival_{rival}() {{}}\n")).expect("rival");
                admit_and_index_single_path("b.rs", &other, &shared, generation);
                crate::live_index::store::stable_read_file(abs, stamp)
            },
        );

        assert_eq!(receipt.outcome, ReindexOutcome::PublicationRejected);
        assert_eq!(shared.pending_paths(), ["a.rs"]);

        admit_and_index_single_path("a.rs", &path, &shared, generation);
        assert!(shared.pending_paths().is_empty());
    }
}

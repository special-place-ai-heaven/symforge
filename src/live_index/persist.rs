/// LiveIndex persistence: serialize on shutdown, load on startup.
///
/// Uses postcard (compact binary) for fast round-trips.
/// Durable write (named tmp → fsync → rename; Unix parent-dir fsync) on crash.
/// Background verification corrects stale entries after loading a snapshot.
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::domain::{
    CatalogEntry, CoverageStatus, FileClassification, FileDisposition, HistoryCoverage,
    HistoryLimit, LanguageId, ManifestResourceUsage, ProjectId, ProjectStateDir, ReferenceRecord,
    RepositoryFingerprint, RepositoryId, RepositoryManifest, SnapshotSourceIdentity, SourceId,
    SourceIdentity, SourceLocation, SourceVersion, StatePlacement, SymbolRecord, WorkingTreeState,
};
use crate::gitignore_hygiene::{
    GitVisibilityRefusal, RawWriteGitVisibility, refuse_git_visible_raw_write,
    write_git_hidden_copy,
};
use crate::index_lifecycle::snapshot::{
    RestoreOutcome, SnapshotRefusal, SnapshotSeed, SnapshotStore, seed_digest,
};
use crate::live_index::store::{
    CircuitBreakerState, CodeSignalsSnapshot, IndexLoadSource, IndexedFile, LiveIndex, ParseStatus,
    SnapshotVerifyCompletion, SnapshotVerifyProgress, SnapshotVerifyReport, SnapshotVerifyState,
    normalize_root,
};
use crate::paths;

// ── Constants ─────────────────────────────────────────────────────────────────

use crate::domain::ParseDiagnostic;

// Feature 020 Slice 4 (frozen 020:T065): the V11 activation cut bumps the
// on-disk format from the V10 value 7. A format-7 file found at the snapshot
// path is a PRIOR-FORMAT SEED: it never restores, its original bytes are
// preserved in place for rollback, and a copy is quarantined under the
// `.symforge/v11/` migration namespace (see `try_quarantine_v10_seed`).
//
// 8 → 9 persists the trigram index. A version below current is peeked from
// the leading postcard varint and refused before a full decode, so a prior
// schema cannot decode as corrupt or load as this format. A higher varint is
// not a future snapshot by itself: arbitrary bytes often begin with a
// one-byte varint (`b'n'` is 110). That payload is a version mismatch only
// when it still decodes; otherwise it is corrupt.
//
// 9 → 10 records the secret-dismissal store digest the verdicts were taken
// under (`IndexSnapshot::dismissal_store_digest`). Orchestrator-approved
// (034 dismissal index wiring, 2026-10-06): a format-9 snapshot carries no
// dismissal digest, so treating it as stale is the honest outcome and a
// one-time cold parse per user is acceptable.
// Format 11 appends a SHA-256 checksum covering every serialized snapshot field.
// Format 12 requires a fresh parse: serialized JSX/callable xrefs and JS/TS
// symbol item ranges changed even though the postcard field layout did not.
// Format 13 reparses collection callback references absent from format 12.
// Format 14 stores each file's real bytes beside the secret masks served for it.
const CURRENT_VERSION: u32 = 14;

/// The on-disk snapshot format version this engine writes and restores
/// (embed `engine_info` reporting; a mismatched snapshot fails soft to a
/// cold index, never a panic).
pub const SNAPSHOT_FORMAT_VERSION: u32 = CURRENT_VERSION;
const INDEX_FILENAME: &str = "index.bin";
const INDEX_REJECTED_MARKER_FILENAME: &str = "index.bin.rejected";
const INDEX_TMP_FILENAME: &str = "index.bin.tmp";
const INDEX_TMP_PREFIX: &str = "index.bin.tmp.";
pub const SNAPSHOT_RESET_SCOPE_LABEL: &str = ".symforge/index.bin,.symforge/index.bin.tmp";
pub const CHECKPOINT_INTERVAL_ENV: &str = "SYMFORGE_CHECKPOINT_INTERVAL_SECS";
pub const MIN_CHECKPOINT_INTERVAL_SECS: u64 = 30;
pub const MAX_CHECKPOINT_INTERVAL_SECS: u64 = 3600;
#[derive(Default)]
struct SnapshotPathLock {
    write: Mutex<()>,
    revision: AtomicU64,
}

type SnapshotPathLocks = HashMap<PathBuf, Weak<SnapshotPathLock>>;
static SNAPSHOT_PATH_LOCKS: OnceLock<Mutex<SnapshotPathLocks>> = OnceLock::new();
static SNAPSHOT_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static QUARANTINE_REFUSALS: parking_lot::Mutex<VecDeque<(PathBuf, String)>> =
    parking_lot::Mutex::new(VecDeque::new());

fn record_quarantine_result(state_dir: &Path, result: &anyhow::Result<PathBuf>) {
    let refusal = result
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<GitVisibilityRefusal>());
    if result.is_err() && refusal.is_none() {
        return;
    }
    let Ok(key) = dunce::canonicalize(state_dir) else {
        return;
    };
    let mut entries = QUARANTINE_REFUSALS.lock();
    entries.retain(|(directory, _)| directory != &key);
    if let Some(refusal) = refusal {
        if entries.len() == 64 {
            entries.pop_front();
        }
        entries.push_back((key, refusal.to_string()));
    }
}

pub(crate) fn snapshot_quarantine_refusal(state_dir: &ProjectStateDir) -> Option<String> {
    let key = dunce::canonicalize(state_dir.as_path()).ok()?;
    QUARANTINE_REFUSALS
        .lock()
        .iter()
        .find(|(directory, _)| directory == &key)
        .map(|(_, refusal)| refusal.clone())
}

fn snapshot_path_and_lock(
    state_dir: &ProjectStateDir,
) -> anyhow::Result<(PathBuf, Arc<SnapshotPathLock>)> {
    if !state_dir.as_path().is_absolute() {
        anyhow::bail!(
            "project state directory must be absolute: {}",
            state_dir.as_path().display()
        );
    }
    std::fs::create_dir_all(state_dir.as_path()).map_err(|error| {
        anyhow::anyhow!(
            "creating project state directory {}: {}",
            state_dir.as_path().display(),
            error
        )
    })?;
    let canonical_dir = std::fs::canonicalize(state_dir.as_path()).map_err(|error| {
        anyhow::anyhow!(
            "canonicalizing project state directory {}: {}",
            state_dir.as_path().display(),
            error
        )
    })?;
    let snapshot_path = canonical_dir.join(INDEX_FILENAME);

    let registry = SNAPSHOT_PATH_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = registry
        .lock()
        .map_err(|_| anyhow::anyhow!("snapshot path-lock registry poisoned"))?;
    locks.retain(|_, lock| lock.strong_count() > 0);

    if let Some(lock) = locks.get(&snapshot_path).and_then(Weak::upgrade) {
        return Ok((snapshot_path, lock));
    }

    let lock = Arc::new(SnapshotPathLock::default());
    locks.insert(snapshot_path.clone(), Arc::downgrade(&lock));
    Ok((snapshot_path, lock))
}

fn next_snapshot_temp_path(dir: &Path) -> PathBuf {
    let counter = SNAPSHOT_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(
        "{INDEX_TMP_PREFIX}{}.{counter}",
        std::process::id()
    ))
}

fn is_unique_snapshot_temp_name(name: &std::ffi::OsStr) -> bool {
    let Some(suffix) = name
        .to_str()
        .and_then(|name| name.strip_prefix(INDEX_TMP_PREFIX))
    else {
        return false;
    };
    let mut parts = suffix.split('.');
    let (Some(pid), Some(counter), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };

    !pid.is_empty()
        && !counter.is_empty()
        && pid.bytes().all(|byte| byte.is_ascii_digit())
        && counter.bytes().all(|byte| byte.is_ascii_digit())
}

fn cleanup_snapshot_temp(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!(
            path = %path.display(),
            "failed to clean snapshot temp file after write error: {error}"
        ),
    }
}

/// Named-tmp durable persist: write, flush, `sync_all`, close, rename.
/// Unix also `sync_all`s the destination parent directory. Leftover tmp is
/// removed when the write or rename fails. The file handle is dropped before
/// rename so Windows can replace the destination.
fn persist_named_tmp(
    tmp_path: &Path,
    final_path: &Path,
    bytes: &[u8],
    create_new: bool,
    before_rename: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let file = if create_new {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(tmp_path)
    } else {
        std::fs::File::create(tmp_path)
    };
    let mut file = match file {
        Ok(file) => file,
        Err(error) => {
            if !create_new {
                cleanup_snapshot_temp(tmp_path);
            }
            return Err(error.into());
        }
    };
    if let Err(error) = write_tmp_file_synced(&mut file, bytes) {
        drop(file);
        cleanup_snapshot_temp(tmp_path);
        return Err(error.into());
    }
    drop(file);
    #[cfg(test)]
    if let Some(hook) = BEFORE_PERSIST_RENAME.take() {
        hook(tmp_path);
    }
    if let Err(error) = before_rename() {
        cleanup_snapshot_temp(tmp_path);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(tmp_path, final_path) {
        cleanup_snapshot_temp(tmp_path);
        return Err(error.into());
    }
    note_persist_stage("rename");
    #[cfg(all(test, feature = "server"))]
    {
        let mutate = TEST_MUTATE_WRITTEN_SNAPSHOT.lock().remove(final_path);
        if let Some(mutate) = mutate {
            mutate(final_path);
        }
    }
    #[cfg(unix)]
    {
        let parent = final_path.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("path has no parent directory: {}", final_path.display()),
            )
        })?;
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn write_tmp_file_synced(file: &mut std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    file.write_all(bytes)?;
    file.flush()?;
    #[cfg(test)]
    if FAIL_NAMED_TMP_SYNC_ALL.with(std::cell::Cell::get) {
        return Err(std::io::Error::other("simulated sync_all failure"));
    }
    file.sync_all()?;
    note_persist_stage("sync_all");
    Ok(())
}

fn note_persist_stage(stage: &'static str) {
    #[cfg(test)]
    SNAPSHOT_PERSIST_STAGES.with(|cell| {
        if let Some(stages) = cell.borrow_mut().as_mut() {
            stages.push(stage);
        }
    });
    #[cfg(not(test))]
    let _ = stage;
}

#[cfg(test)]
thread_local! {
    static SNAPSHOT_PERSIST_STAGES: std::cell::RefCell<Option<Vec<&'static str>>> =
        const { std::cell::RefCell::new(None) };
    static FAIL_NAMED_TMP_SYNC_ALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static BEFORE_PERSIST_RENAME: std::cell::Cell<Option<fn(&Path)>> = const {
        std::cell::Cell::new(None)
    };
}

#[cfg(all(test, feature = "server"))]
type SnapshotMutation = fn(&Path);

#[cfg(all(test, feature = "server"))]
static TEST_MUTATE_WRITTEN_SNAPSHOT: std::sync::LazyLock<
    parking_lot::Mutex<HashMap<PathBuf, SnapshotMutation>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(all(test, feature = "server"))]
type SnapshotWriteHook = (PathBuf, Box<dyn FnOnce() + Send>);

#[cfg(all(test, feature = "server"))]
static TEST_BEFORE_SNAPSHOT_WRITE: parking_lot::Mutex<Option<SnapshotWriteHook>> =
    parking_lot::Mutex::new(None);

#[cfg(all(test, feature = "server"))]
pub(crate) fn before_snapshot_write_for_test(path: PathBuf, hook: impl FnOnce() + Send + 'static) {
    *TEST_BEFORE_SNAPSHOT_WRITE.lock() = Some((path, Box::new(hook)));
}

fn resolved_snapshot_state<'a>(
    source_root: &Path,
    placement: &'a StatePlacement,
) -> anyhow::Result<(&'a ProjectStateDir, ProjectId)> {
    let canonical_root = dunce::canonicalize(source_root).map_err(|error| {
        anyhow::anyhow!(
            "canonicalizing snapshot source root {}: {}",
            source_root.display(),
            error
        )
    })?;
    let expected_id = crate::discovery::project_id_for_canonical_root(&canonical_root);
    let directory = match placement {
        StatePlacement::ProjectLocal { directory } => directory,
        StatePlacement::UserLocal {
            directory, root_id, ..
        } => {
            if root_id != &expected_id {
                anyhow::bail!(
                    "project state placement identity mismatch: expected {}, got {}",
                    expected_id.0,
                    root_id.0
                );
            }
            directory
        }
        StatePlacement::MemoryOnly { .. } => {
            anyhow::bail!("project state persistence unavailable: memory-only placement")
        }
    };
    if !directory.as_path().is_absolute() {
        anyhow::bail!(
            "project state directory must be absolute: {}",
            directory.as_path().display()
        );
    }
    Ok((directory, expected_id))
}

// ── Snapshot types ────────────────────────────────────────────────────────────

/// Serializable snapshot of all per-file data in a `LiveIndex`.
///
/// Does NOT include non-serializable fields (Instant, AtomicUsize, RwLock).
/// The trigram index is stored (format 9). The reverse index is still rebuilt
/// from snapshot references on load.
#[derive(Serialize, Deserialize)]
pub struct IndexSnapshot {
    pub version: u32,
    pub project_id: ProjectId,
    pub source_identity: SnapshotSourceIdentity,
    pub files: HashMap<String, IndexedFileSnapshot>,
    pub manifest: RepositoryManifest,
    pub code_signals: PersistedCodeSignals,
    pub trigrams: super::trigram::PersistedTrigramIndex,
    /// Digest of the secret-dismissal store the recorded admission verdicts
    /// were classified under (not the store on disk at write time). A local
    /// snapshot whose digest differs from the repository's store re-scouts.
    pub dismissal_store_digest: String,
    /// Paths that store's records named. A team artifact restored under a
    /// different store re-reads exactly these plus the local store's paths.
    pub dismissal_paths: Vec<String>,
    pub callable_values: Option<super::callable_values::PersistedCallableValues>,
}

/// Serializable provenance for the immutable code-signal slice of a published generation.
#[derive(Clone, Serialize, Deserialize)]
pub struct PersistedCodeSignals {
    pub temporal: super::git_temporal::GitTemporalIndex,
    pub computed_for_content_generation: u64,
    pub computed_for_source_version: SourceVersion,
    pub coverage: HistoryCoverage,
}

impl PersistedCodeSignals {
    fn from_published(code_signals: &CodeSignalsSnapshot) -> Self {
        Self {
            temporal: code_signals.temporal.as_ref().clone(),
            computed_for_content_generation: code_signals.computed_for_content_generation,
            computed_for_source_version: code_signals.computed_for_source_version.clone(),
            coverage: code_signals.coverage.as_ref().clone(),
        }
    }

    fn into_published(self) -> CodeSignalsSnapshot {
        let state = self.temporal.state.clone();
        CodeSignalsSnapshot {
            state,
            temporal: Arc::new(self.temporal),
            computed_for_content_generation: self.computed_for_content_generation,
            computed_for_source_version: self.computed_for_source_version,
            coverage: Arc::new(self.coverage),
        }
    }
}

/// Serializable snapshot of a single indexed file.
#[derive(Serialize, Deserialize, Clone)]
pub struct IndexedFileSnapshot {
    pub relative_path: String,
    pub language: LanguageId,
    pub classification: FileClassification,
    pub content: Vec<u8>,
    pub symbols: Vec<SymbolRecord>,
    pub parse_status: ParseStatus,
    pub parse_diagnostic: Option<ParseDiagnostic>,
    pub byte_len: u64,
    pub content_hash: String,
    pub references: Vec<ReferenceRecord>,
    pub alias_map: HashMap<String, String>,
    /// Seconds since UNIX epoch of the file's last modification time at index time.
    /// Used by `stat_check_files_from_view` for mtime comparison.
    pub mtime_secs: u64,
    pub masks: Vec<crate::knowledge::masking::MaskSpan>,
}

// ── Result type for stat checking ─────────────────────────────────────────────

/// Result of a stat-based freshness check of the loaded index.
pub struct StatCheckResult {
    /// Files whose on-disk mtime or size differs from the indexed values.
    pub changed: Vec<String>,
    /// Files in the index that no longer exist on disk.
    pub deleted: Vec<String>,
    /// Files on disk that are not in the index (new since snapshot was taken).
    pub new_files: Vec<String>,
    /// Why new files could not be discovered. `new_files` is then incomplete
    /// and no absence of new files may be claimed.
    pub discovery_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotResetReport {
    removed: Vec<PathBuf>,
    missing: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotWriteReport {
    pub path: PathBuf,
    pub bytes: usize,
    pub files: usize,
}

impl SnapshotResetReport {
    pub fn removed_count(&self) -> usize {
        self.removed.len()
    }

    pub fn missing_count(&self) -> usize {
        self.missing.len()
    }
}

// ── Public API ─────────────────────────────────────────────────────────────────

fn masked_artifact_input(mut input: SnapshotBuildInput) -> SnapshotBuildInput {
    let mut masked_hashes = HashMap::new();
    for (path, file) in &mut input.files {
        if file.secrets.is_some() {
            let mut masked = file.as_ref().clone();
            masked.secrets = None;
            masked.content_hash = crate::hash::digest_hex(&masked.content);
            masked_hashes.insert(path.as_str(), masked.content_hash.clone());
            match super::callable_values::file_facts(&masked) {
                Some(facts) => {
                    input.callable_values.insert(path.clone(), facts);
                }
                None => {
                    input.callable_values.remove(path);
                }
            }
            *file = Arc::new(masked);
        }
    }
    if !masked_hashes.is_empty() {
        for entry in &mut input.manifest_entries {
            if let Some(hash) = masked_hashes.get(super::store::scouted_catalog_path(&entry.path)) {
                entry.content_hash = Some(hash.clone());
            }
        }
        input.trigrams =
            super::trigram::TrigramIndex::build_from_files(&input.files).to_persisted();
    }
    input
}

fn capture_snapshot_build_input(index: &LiveIndex) -> SnapshotBuildInput {
    SnapshotBuildInput {
        files: index.files.clone(),
        manifest_entries: index.manifest_entries.clone(),
        manifest: None,
        code_signals: None,
        trigrams: index.trigram_index.to_persisted(),
        callable_values: index.callable_values.clone(),
        periodic_dismissals: None,
    }
}

fn indexed_content_digest<'a>(
    files: impl Iterator<Item = (&'a str, &'a [u8])>,
) -> anyhow::Result<String> {
    let mut rows: Vec<(String, u64, String)> = files
        .map(|(path, content)| {
            (
                path.to_string(),
                content.len() as u64,
                crate::hash::digest_hex(content),
            )
        })
        .collect();
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    let mut identity = b"symforge-snapshot-resident-content-v1\0".to_vec();
    identity.extend_from_slice(&postcard::to_stdvec(&rows)?);
    Ok(crate::hash::digest_hex(&identity))
}

#[cfg(unix)]
fn native_path_identity_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(windows)]
fn native_path_identity_bytes(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect()
}

#[cfg(not(any(unix, windows)))]
fn native_path_identity_bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_encoded_bytes().to_vec()
}

fn digest_identity_parts(domain: &[u8], parts: &[&[u8]]) -> String {
    let mut identity = domain.to_vec();
    for part in parts {
        identity.extend_from_slice(&(part.len() as u64).to_le_bytes());
        identity.extend_from_slice(part);
    }
    crate::hash::digest_hex(&identity)
}

fn safe_git_ref_name(reference: &git2::Reference<'_>) -> String {
    reference
        .name()
        .ok()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("bytes:{}", crate::hash::digest_hex(reference.name_bytes())))
}

fn git_working_tree_state(repository: &git2::Repository) -> WorkingTreeState {
    if repository.is_bare() {
        return WorkingTreeState::NotApplicable;
    }

    let mut options = git2::StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);
    let Ok(statuses) = repository.statuses(Some(&mut options)) else {
        return WorkingTreeState::Unknown;
    };
    let dirty = statuses.iter().any(|entry| {
        let path = entry.path_bytes();
        path != b".symforge" && !path.starts_with(b".symforge/")
    });
    if dirty {
        WorkingTreeState::Dirty
    } else {
        WorkingTreeState::Clean
    }
}

fn reachable_history_fingerprint(
    repository: &git2::Repository,
    tip: Option<git2::Oid>,
) -> anyhow::Result<String> {
    let mut object_ids = Vec::new();
    if let Some(tip) = tip {
        let mut walk = repository.revwalk()?;
        walk.push(tip)?;
        for object_id in walk {
            object_ids.push(object_id?.to_string());
        }
        object_ids.sort();
    }
    let mut identity = b"symforge-git-reachable-history-v1\0".to_vec();
    identity.extend_from_slice(&postcard::to_stdvec(&object_ids)?);
    Ok(crate::hash::digest_hex(&identity))
}

pub(crate) fn capture_history_coverage(project_root: &Path) -> HistoryCoverage {
    let Ok(repository) = git2::Repository::open(project_root) else {
        return HistoryCoverage {
            complete_to_root: false,
            limitations: vec![HistoryLimit::WorkingTreeOnly],
        };
    };
    if repository.is_shallow() {
        HistoryCoverage {
            complete_to_root: false,
            limitations: vec![HistoryLimit::Shallow],
        }
    } else if repository.head().is_ok() {
        HistoryCoverage {
            complete_to_root: true,
            limitations: Vec::new(),
        }
    } else {
        HistoryCoverage {
            complete_to_root: false,
            limitations: vec![HistoryLimit::Unavailable],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CapturedRepositorySource {
    pub source: SourceIdentity,
    pub source_version: SourceVersion,
    pub git_fingerprint: Option<RepositoryFingerprint>,
}

pub(crate) fn capture_repository_source(
    project_root: &Path,
    project_id: &ProjectId,
) -> anyhow::Result<CapturedRepositorySource> {
    let canonical_root = dunce::canonicalize(project_root)?;
    let Ok(repository) = git2::Repository::open(&canonical_root) else {
        let repository_id = RepositoryId::new(project_id.0.clone());
        let worktree_id = digest_identity_parts(
            b"symforge-non-git-worktree-id-v1\0",
            &[repository_id.as_str().as_bytes()],
        );
        let source_id = SourceId::new(digest_identity_parts(
            b"symforge-non-git-source-id-v1\0",
            &[repository_id.as_str().as_bytes(), worktree_id.as_bytes()],
        ));
        return Ok(CapturedRepositorySource {
            source: SourceIdentity {
                repository_id,
                source_id,
                location: SourceLocation::WorkingTree { worktree_id },
            },
            source_version: SourceVersion {
                branch: None,
                commit: None,
                working_tree: WorkingTreeState::NotApplicable,
            },
            git_fingerprint: None,
        });
    };

    let common_dir = dunce::canonicalize(repository.commondir())?;
    let repository_id = RepositoryId::new(digest_identity_parts(
        b"symforge-git-repository-id-v1\0",
        &[&native_path_identity_bytes(&common_dir)],
    ));
    let worktree_id = digest_identity_parts(
        b"symforge-git-worktree-id-v1\0",
        &[
            repository_id.as_str().as_bytes(),
            &native_path_identity_bytes(&canonical_root),
        ],
    );
    let source_id = SourceId::new(digest_identity_parts(
        b"symforge-git-source-id-v1\0",
        &[repository_id.as_str().as_bytes(), worktree_id.as_bytes()],
    ));

    let head = repository.head().ok();
    let tip = head.as_ref().and_then(git2::Reference::target);
    let selected_ref_or_head = head
        .as_ref()
        .map(safe_git_ref_name)
        .unwrap_or_else(|| "HEAD:unborn".to_string());
    let branch = head
        .as_ref()
        .filter(|reference| reference.is_branch())
        .map(safe_git_ref_name);
    let commit = tip.map(|object_id| object_id.to_string());
    let object_format = match commit.as_deref().map(str::len) {
        Some(64) => "sha256",
        _ => "sha1",
    }
    .to_string();

    Ok(CapturedRepositorySource {
        source: SourceIdentity {
            repository_id,
            source_id,
            location: SourceLocation::WorkingTree { worktree_id },
        },
        source_version: SourceVersion {
            branch,
            commit: commit.clone(),
            working_tree: git_working_tree_state(&repository),
        },
        git_fingerprint: Some(RepositoryFingerprint::Git {
            object_format,
            selected_ref_or_head,
            tip_object_id: commit.unwrap_or_default(),
            reachable_history_fingerprint: reachable_history_fingerprint(&repository, tip)?,
        }),
    })
}

fn capture_snapshot_source_identity(
    project_root: &Path,
    project_id: ProjectId,
    manifest_digest: String,
    indexed_content_digest: String,
) -> anyhow::Result<SnapshotSourceIdentity> {
    let captured = capture_repository_source(project_root, &project_id)?;
    Ok(snapshot_source_identity_from_captured(
        project_id,
        captured,
        manifest_digest,
        indexed_content_digest,
    ))
}

fn snapshot_source_identity_from_captured(
    project_id: ProjectId,
    captured: CapturedRepositorySource,
    manifest_digest: String,
    indexed_content_digest: String,
) -> SnapshotSourceIdentity {
    SnapshotSourceIdentity {
        project_id,
        repository_id: captured.source.repository_id,
        source_id: captured.source.source_id,
        source_version: captured.source_version,
        repository_fingerprint: captured.git_fingerprint.unwrap_or_else(|| {
            RepositoryFingerprint::NonGit {
                catalog_identity_digest: manifest_digest.clone(),
            }
        }),
        manifest_digest,
        indexed_content_digest,
    }
}

/// The ROOT-INDEPENDENT half of snapshot verification: internal header
/// consistency, canonical manifest-digest reconstruction, and the indexed
/// content digest. Returns `(manifest_digest, indexed_content_digest)` on
/// success. Shared by the same-root verifier below and the explicit portable
/// import lane (which must verify integrity WITHOUT comparing path-derived
/// identities).
fn verify_snapshot_content_integrity(snapshot: &IndexSnapshot) -> anyhow::Result<(String, String)> {
    if snapshot.source_identity.project_id != snapshot.project_id {
        anyhow::bail!("snapshot header project identity disagrees with its placement identity");
    }

    let rebuilt_manifest = RepositoryManifest::new(
        snapshot.manifest.schema_version,
        snapshot.manifest.policy_version,
        snapshot.manifest.secret_policy_version,
        snapshot.manifest.source.clone(),
        snapshot.manifest.source_version.clone(),
        snapshot.manifest.coverage,
        snapshot.manifest.entries.clone(),
        snapshot.manifest.issues.clone(),
        snapshot.manifest.usage,
    )?;
    if rebuilt_manifest.digest != snapshot.manifest.digest {
        anyhow::bail!("snapshot manifest digest failed canonical reconstruction");
    }
    let content_digest = indexed_content_digest(
        snapshot
            .files
            .iter()
            .map(|(path, file)| (path.as_str(), file.content.as_slice())),
    )?;
    Ok((snapshot.manifest.digest.clone(), content_digest))
}

fn verify_snapshot_source_identity(
    snapshot: &IndexSnapshot,
    project_root: &Path,
) -> anyhow::Result<()> {
    let (manifest_digest, content_digest) = verify_snapshot_content_integrity(snapshot)?;
    let current = capture_snapshot_source_identity(
        project_root,
        snapshot.project_id.clone(),
        manifest_digest,
        content_digest,
    )?;
    if current != snapshot.source_identity {
        anyhow::bail!(
            "snapshot source identity, source version, or repository fingerprint no longer matches"
        );
    }
    Ok(())
}

fn verify_snapshot_lineage_continuity(
    existing: &IndexSnapshot,
    current: &SnapshotSourceIdentity,
    project_root: &Path,
) -> anyhow::Result<()> {
    if existing.source_identity.repository_id != current.repository_id
        || existing.source_identity.source_id != current.source_id
    {
        anyhow::bail!("snapshot repository or stable source identity changed");
    }
    match (
        &existing.source_identity.repository_fingerprint,
        &current.repository_fingerprint,
    ) {
        (
            RepositoryFingerprint::Git {
                object_format: existing_format,
                tip_object_id,
                ..
            },
            RepositoryFingerprint::Git {
                object_format: current_format,
                ..
            },
        ) => {
            if existing_format != current_format {
                anyhow::bail!("Git object format changed");
            }
            if tip_object_id.is_empty() {
                if matches!(
                    &current.repository_fingerprint,
                    RepositoryFingerprint::Git { tip_object_id, .. } if tip_object_id.is_empty()
                ) {
                    return Ok(());
                }
                anyhow::bail!("unborn Git source changed before snapshot overwrite");
            }
            let repository = git2::Repository::open(project_root)?;
            let anchor = git2::Oid::from_str(tip_object_id)
                .map_err(|_| anyhow::anyhow!("stored Git anchor tip is invalid"))?;
            repository.find_commit(anchor).map_err(|_| {
                anyhow::anyhow!("stored Git anchor tip is absent from the live object database")
            })?;
            Ok(())
        }
        (RepositoryFingerprint::NonGit { .. }, RepositoryFingerprint::NonGit { .. }) => Ok(()),
        _ => anyhow::bail!("repository kind changed"),
    }
}

fn bind_snapshot_to_current_source(
    snapshot: &mut IndexSnapshot,
    project_root: &Path,
) -> anyhow::Result<()> {
    let (manifest_digest, content_digest) = verify_snapshot_content_integrity(snapshot)?;
    let current = capture_snapshot_source_identity(
        project_root,
        snapshot.project_id.clone(),
        manifest_digest,
        content_digest,
    )?;
    if current == snapshot.source_identity {
        return Ok(());
    }
    let recorded = &snapshot.source_identity;
    if recorded.manifest_digest != current.manifest_digest
        || recorded.indexed_content_digest != current.indexed_content_digest
    {
        anyhow::bail!("snapshot header digests disagree with its recomputed content");
    }
    verify_snapshot_lineage_continuity(snapshot, &current, project_root).map_err(|error| {
        anyhow::anyhow!(
            "snapshot source identity, source version, or repository fingerprint no longer matches: {error}"
        )
    })?;
    info!(
        recorded_commit = ?recorded.source_version.commit,
        current_commit = ?current.source_version.commit,
        recorded_working_tree = ?recorded.source_version.working_tree,
        current_working_tree = ?current.source_version.working_tree,
        "index snapshot from another commit or tree state of this checkout rebound to the current source"
    );
    if recorded.source_version.commit != current.source_version.commit {
        snapshot.code_signals.temporal = super::git_temporal::GitTemporalIndex::pending();
    }
    snapshot.source_identity = current;
    Ok(())
}

fn encode_snapshot(snapshot: &IndexSnapshot) -> anyhow::Result<Vec<u8>> {
    let mut bytes = postcard::to_stdvec(snapshot)?;
    let checksum = crate::hash::digest(&bytes);
    bytes.extend_from_slice(&checksum);
    Ok(bytes)
}

fn decode_snapshot(bytes: &[u8]) -> anyhow::Result<IndexSnapshot> {
    let payload_len = bytes
        .len()
        .checked_sub(32)
        .ok_or_else(|| anyhow::anyhow!("snapshot checksum missing or truncated"))?;
    let (payload, checksum) = bytes.split_at(payload_len);
    anyhow::ensure!(
        crate::hash::digest(payload).as_slice() == checksum,
        "snapshot payload checksum mismatch"
    );
    Ok(postcard::from_bytes(payload)?)
}

fn serialize_captured_snapshot(
    snapshot_input: SnapshotBuildInput,
    project_root: &Path,
    state_placement: &StatePlacement,
    verify_after_write: bool,
) -> anyhow::Result<(SnapshotWriteReport, Option<SnapshotSourceIdentity>)> {
    let (state_dir, project_id) = resolved_snapshot_state(project_root, state_placement)?;
    let snapshot = build_snapshot(snapshot_input, project_root, project_id)?;
    write_snapshot(snapshot, state_dir, project_root, verify_after_write, None)
}

pub fn serialize_shared_index(
    shared: &crate::live_index::store::SharedIndex,
    project_root: &Path,
    state_placement: &StatePlacement,
) -> anyhow::Result<()> {
    checkpoint_shared_index(shared, project_root, state_placement).map(|_| ())
}

pub fn checkpoint_shared_index(
    shared: &crate::live_index::store::SharedIndex,
    project_root: &Path,
    state_placement: &StatePlacement,
) -> anyhow::Result<SnapshotWriteReport> {
    checkpoint_shared_index_with_verification(shared, project_root, state_placement, false)
        .map(|(report, _)| report)
}

pub(crate) fn checkpoint_shared_index_with_verification(
    shared: &crate::live_index::store::SharedIndex,
    project_root: &Path,
    state_placement: &StatePlacement,
    verify_after_write: bool,
) -> anyhow::Result<(SnapshotWriteReport, Option<SnapshotSourceIdentity>)> {
    reconcile_checkpoint_dismissals(shared, project_root);
    let published = checkpoint_generation(shared)?;
    serialize_captured_snapshot(
        snapshot_input_from_generation(&published),
        project_root,
        state_placement,
        verify_after_write,
    )
}

fn reconcile_checkpoint_dismissals(shared: &super::store::SharedIndex, project_root: &Path) {
    if crate::knowledge::secret_dismissals::held_dismissals(project_root).is_some() {
        super::single_file::reconcile_secret_dismissals(shared, project_root);
    }
}

fn checkpoint_generation(
    shared: &super::store::SharedIndex,
) -> anyhow::Result<Arc<super::store::PublishedGeneration>> {
    let published = shared.published_generation();
    refuse_unverified_seed(&published.live)?;
    if published.manifest.is_none() {
        anyhow::bail!(
            "refusing to checkpoint an unvouched published generation (no manifest); would overwrite a genuine snapshot"
        );
    }
    Ok(published)
}

fn snapshot_input_from_generation(
    published: &super::store::PublishedGeneration,
) -> SnapshotBuildInput {
    SnapshotBuildInput {
        files: published.live.files.clone(),
        manifest_entries: published.live.manifest_entries.clone(),
        manifest: published.manifest.as_deref().cloned(),
        code_signals: Some(PersistedCodeSignals::from_published(
            published.code_signals.as_ref(),
        )),
        trigrams: published.live.trigram_index.to_persisted(),
        callable_values: published.live.callable_values.clone(),
        periodic_dismissals: None,
    }
}

struct SnapshotWriteFence {
    lock: Arc<SnapshotPathLock>,
    revision: u64,
}

#[derive(Debug, thiserror::Error)]
#[error("snapshot changed after periodic checkpoint capture")]
struct SnapshotWriteSuperseded;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct SnapshotVerificationFailure {
    message: String,
    pub(crate) written_files: u64,
    pub(crate) written_bytes: u64,
}

#[cfg(feature = "server")]
pub(crate) struct PeriodicCheckpointCapture {
    fence: SnapshotWriteFence,
}

#[cfg(feature = "server")]
pub(crate) struct CapturedPeriodicCheckpoint {
    generation: Arc<super::store::PublishedGeneration>,
    dismissals: crate::knowledge::secret_dismissals::HeldDismissals,
    fence: SnapshotWriteFence,
}

/// Capture the snapshot revision fence before dismissal reconciliation. A
/// periodic checkpoint releases the activation lane while that slow work runs;
/// keeping the pre-reconcile revision makes a concurrent reset supersede the
/// later write instead of being undone by it.
#[cfg(feature = "server")]
pub(crate) fn begin_periodic_checkpoint(
    project_root: &Path,
    state_placement: &StatePlacement,
) -> anyhow::Result<PeriodicCheckpointCapture> {
    let (state_dir, _) = resolved_snapshot_state(project_root, state_placement)?;
    let (_, lock) = snapshot_path_and_lock(state_dir)?;
    let revision = lock.revision.load(Ordering::Acquire);
    Ok(PeriodicCheckpointCapture {
        fence: SnapshotWriteFence { lock, revision },
    })
}

#[cfg(feature = "server")]
pub(crate) fn reconcile_periodic_checkpoint_dismissals(
    shared: &super::store::SharedIndex,
    project_root: &Path,
    expected_generation: u64,
) {
    if crate::knowledge::secret_dismissals::held_dismissals(project_root).is_some() {
        super::single_file::reconcile_secret_dismissals_at_generation(
            shared,
            project_root,
            expected_generation,
        );
    }
}

#[cfg(feature = "server")]
pub(crate) fn capture_periodic_checkpoint(
    shared: &super::store::SharedIndex,
    project_root: &Path,
    capture: PeriodicCheckpointCapture,
) -> anyhow::Result<Option<CapturedPeriodicCheckpoint>> {
    let published = shared.published_generation();
    refuse_unverified_seed(&published.live)?;
    if published.manifest.is_none() {
        // Cold-start bootstrap placeholders have no vouched generation yet;
        // skip quietly until the rooted load publishes its manifest.
        return Ok(None);
    }
    let dismissals = crate::knowledge::secret_dismissals::held_dismissals(project_root)
        .unwrap_or_else(|| crate::knowledge::secret_dismissals::observe_dismissals(project_root));
    Ok(Some(CapturedPeriodicCheckpoint {
        generation: published,
        dismissals,
        fence: capture.fence,
    }))
}

#[cfg(feature = "server")]
pub(crate) fn write_periodic_checkpoint(
    captured: CapturedPeriodicCheckpoint,
    project_root: &Path,
    state_placement: &StatePlacement,
) -> anyhow::Result<Option<SnapshotWriteReport>> {
    let (state_dir, project_id) = resolved_snapshot_state(project_root, state_placement)?;
    let mut input = snapshot_input_from_generation(&captured.generation);
    input.periodic_dismissals = Some(captured.dismissals);
    let snapshot = build_snapshot(input, project_root, project_id)?;
    match write_snapshot(
        snapshot,
        state_dir,
        project_root,
        false,
        Some(&captured.fence),
    ) {
        Ok((report, _)) => Ok(Some(report)),
        Err(error) if error.is::<SnapshotWriteSuperseded>() => Ok(None),
        Err(error) => Err(error),
    }
}

/// A restored index whose verify has not resolved is an unverified seed.
/// Persisting it would stamp its rows with current disk mtimes, and the next
/// restore's stat pass would then trust a stale row with an unchanged size.
fn refuse_unverified_seed(live: &LiveIndex) -> anyhow::Result<()> {
    if live.load_source() != IndexLoadSource::SnapshotRestore {
        return Ok(());
    }
    let state = match live.snapshot_verify_state {
        SnapshotVerifyState::Pending => "pending",
        SnapshotVerifyState::Running(_) => "running",
        SnapshotVerifyState::Failed(_) => "failed",
        SnapshotVerifyState::NotNeeded | SnapshotVerifyState::Completed(_) => return Ok(()),
    };
    anyhow::bail!(
        "refusing to persist a restored snapshot whose verify is {state}: its rows are not \
         verified against disk yet. Retry once the verify completes, as status and health \
         report, or run index_folder to rebuild from source."
    )
}

pub fn checkpoint_interval_from_value(value: Option<&str>) -> Option<Duration> {
    let raw = value?.trim();
    if raw.is_empty()
        || raw == "0"
        || raw.eq_ignore_ascii_case("false")
        || raw.eq_ignore_ascii_case("off")
        || raw.eq_ignore_ascii_case("disabled")
    {
        return None;
    }

    let seconds = raw.parse::<u64>().ok()?;
    if seconds == 0 {
        return None;
    }

    Some(Duration::from_secs(seconds.clamp(
        MIN_CHECKPOINT_INTERVAL_SECS,
        MAX_CHECKPOINT_INTERVAL_SECS,
    )))
}

pub fn checkpoint_interval_from_env() -> Option<Duration> {
    let configured =
        checkpoint_interval_from_value(std::env::var(CHECKPOINT_INTERVAL_ENV).ok().as_deref())?;
    #[cfg(debug_assertions)]
    if let Some(milliseconds) = std::env::var("SYMFORGE_TEST_CHECKPOINT_INTERVAL_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|milliseconds| *milliseconds > 0)
    {
        return Some(Duration::from_millis(milliseconds.min(60_000)));
    }
    Some(configured)
}

pub fn reset_snapshot_state(
    project_root: &Path,
    state_placement: &StatePlacement,
) -> anyhow::Result<SnapshotResetReport> {
    let (state_dir, expected_project_id) = resolved_snapshot_state(project_root, state_placement)?;
    let (snapshot_path, snapshot_lock) = snapshot_path_and_lock(state_dir)?;
    let _reset_guard = snapshot_lock
        .write
        .lock()
        .map_err(|_| anyhow::anyhow!("snapshot path lock poisoned"))?;

    snapshot_lock.revision.fetch_add(1, Ordering::AcqRel);
    if let Ok(existing_bytes) = std::fs::read(&snapshot_path) {
        let mismatch = if let Some(version) = peeked_prior_format_version(&existing_bytes) {
            Some((
                "version-mismatch",
                format!("snapshot version {version}, expected {CURRENT_VERSION}"),
            ))
        } else {
            match decode_snapshot(&existing_bytes) {
                Ok(existing) if existing.version != CURRENT_VERSION => Some((
                    "version-mismatch",
                    format!(
                        "snapshot version {}, expected {}",
                        existing.version, CURRENT_VERSION
                    ),
                )),
                Ok(existing)
                    if existing.manifest.secret_policy_version
                        != crate::knowledge::SECRET_POLICY_VERSION =>
                {
                    Some((
                        "secret-policy-mismatch",
                        format!(
                            "snapshot secret policy {}, expected {}",
                            existing.manifest.secret_policy_version,
                            crate::knowledge::SECRET_POLICY_VERSION
                        ),
                    ))
                }
                Ok(existing) if existing.project_id != expected_project_id => Some((
                    "project-id-mismatch",
                    format!(
                        "snapshot project {}, expected {}",
                        existing.project_id.0, expected_project_id.0
                    ),
                )),
                Ok(existing) => {
                    let current = capture_snapshot_source_identity(
                        project_root,
                        expected_project_id.clone(),
                        existing.source_identity.manifest_digest.clone(),
                        existing.source_identity.indexed_content_digest.clone(),
                    );
                    match current.and_then(|current| {
                        verify_snapshot_lineage_continuity(&existing, &current, project_root)
                    }) {
                        Ok(()) => None,
                        Err(error) => Some(("source-lineage-mismatch", error.to_string())),
                    }
                }
                Err(error) => Some(("deserialize-error", error.to_string())),
            }
        };
        if let Some((reason, detail)) = mismatch {
            let quarantine_path = quarantine_bad_snapshot_locked(
                state_dir,
                &snapshot_path,
                &existing_bytes,
                reason,
                detail,
            )?;
            anyhow::bail!(
                "refusing to reset foreign or invalid snapshot; preserved at {}",
                quarantine_path.display()
            );
        }
    }
    let dir = snapshot_path
        .parent()
        .expect("snapshot path must have a parent directory")
        .to_path_buf();
    let mut targets = vec![snapshot_path.clone(), dir.join(INDEX_TMP_FILENAME)];
    let entries = std::fs::read_dir(&dir).map_err(|error| {
        anyhow::anyhow!(
            "listing snapshot reset directory {}: {}",
            dir.display(),
            error
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            anyhow::anyhow!(
                "reading snapshot reset directory {}: {}",
                dir.display(),
                error
            )
        })?;
        if is_unique_snapshot_temp_name(&entry.file_name()) {
            targets.push(entry.path());
        }
    }
    targets.sort();
    targets.dedup();
    let mut removed = Vec::new();
    let mut missing = Vec::new();

    for target in targets {
        match std::fs::remove_file(&target) {
            Ok(()) => removed.push(target),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => missing.push(target),
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "removing snapshot reset target {}: {}",
                    target.display(),
                    error
                ));
            }
        }
    }
    clear_rejected_snapshot_marker_locked(&snapshot_path);
    Ok(SnapshotResetReport { removed, missing })
}

// ── Team artifact (Program 015 S1a, C-S1A-005) — index.bin.zst export/import ──
//
// contracts/team-artifact.md (frozen 2026-06-30). Promoted in place from the
// SP-0B spike (former `spike_build_compressed` / `spike_compress_snapshot` /
// `spike_import_compressed` / `SpikeArtifactReport`, previously gated behind
// `cbm-spike` — see research.md § SP-0B): one implementation, no parallel
// spike-only path.
//
// R-14 (no secret leak): every function below only (de)serializes the
// snapshot already captured from `LiveIndex` — the same in-memory data
// `serialize_index` writes to `index.bin`. Nothing here re-walks the
// filesystem, so the artifact can never contain a path the discovery walk
// (`src/discovery/mod.rs`, `.gitignore` + hidden-file aware) had excluded.

/// Bare filename of the compressed team-artifact snapshot under `.symforge/`.
pub const ARTIFACT_FILENAME: &str = "index.bin.zst";
/// Bare filename of the artifact's sidecar metadata (content_hash etc.).
pub const ARTIFACT_METADATA_FILENAME: &str = "artifact.json";
const ARTIFACT_TMP_FILENAME: &str = "index.bin.zst.tmp";
/// Compression level for `checkpoint_now(export_artifact=true)` — the only
/// export path wired this sprint (contracts/team-artifact.md § Tiers, Best).
/// The Fast tier (level 3, watcher/periodic checkpoint) is part of the frozen
/// contract's tier vocabulary but has no caller yet — no sprint task wires a
/// background artifact export, so adding it now would be untested, unreachable
/// code. Add a `Fast` level constant + call site when that lands.
const ARTIFACT_BEST_ZSTD_LEVEL: i32 = 9;

/// Report of a completed team-artifact export ([`export_artifact`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactExportReport {
    pub path: PathBuf,
    pub metadata_path: PathBuf,
    pub files: usize,
    pub raw_bytes: usize,
    pub compressed_bytes: usize,
    pub content_hash: String,
    pub git_visibility: ArtifactGitVisibility,
    pub withheld_files: usize,
    pub withheld_listed: Vec<crate::live_index::search::WithheldFileEntry>,
}

impl ArtifactExportReport {
    pub fn receipt_line(&self) -> String {
        let mut line = format!(
            "Artifact exported: {} ({} bytes compressed from {} for {} file(s)); git_visibility={}\nWithheld files: {}",
            self.path.display(),
            self.compressed_bytes,
            self.raw_bytes,
            self.files,
            self.git_visibility.as_str(),
            self.withheld_files
        );
        if self.withheld_listed.is_empty() {
            return line;
        }
        let listed: Vec<String> = self
            .withheld_listed
            .iter()
            .map(|entry| {
                let reason = entry.reason.as_str();
                if entry.rule_ids.is_empty() {
                    format!("{} [{reason}]", entry.path)
                } else {
                    format!("{} [{reason}: {}]", entry.path, entry.rule_ids.join(", "))
                }
            })
            .collect();
        line.push_str(&format!(
            ", held from search; first {} by path: {}",
            listed.len(),
            listed.join("; ")
        ));
        let unlisted = self.withheld_files.saturating_sub(listed.len());
        if unlisted > 0 {
            line.push_str(&format!(" ({unlisted} more not listed)"));
        }
        line
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactGitVisibility {
    AlreadyTracked,
    UntrackedVisible,
    IgnoredForceAddRequired,
    // Deliberately KEEPS the long identifier the dark-model enum in
    // snapshot.rs renamed away: here `rename_all = "snake_case"` derives the
    // frozen FR-051 wire label "git_visibility_unavailable" FROM the
    // identifier, so renaming it would break the artifact-metadata format.
    // (`enum_variant_names` does not fire — no stutter against
    // `ArtifactGitVisibility`.)
    GitVisibilityUnavailable,
}

impl ArtifactGitVisibility {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AlreadyTracked => "already_tracked",
            Self::UntrackedVisible => "untracked_visible",
            Self::IgnoredForceAddRequired => "ignored_force_add_required",
            Self::GitVisibilityUnavailable => "git_visibility_unavailable",
        }
    }
}

fn artifact_git_visibility(project_root: &Path) -> ArtifactGitVisibility {
    let relative_path = Path::new(".symforge/index.bin.zst");
    let Ok(repository) = git2::Repository::open(project_root) else {
        return ArtifactGitVisibility::GitVisibilityUnavailable;
    };
    let Ok(index) = repository.index() else {
        return ArtifactGitVisibility::GitVisibilityUnavailable;
    };
    if index.get_path(relative_path, 0).is_some() {
        return ArtifactGitVisibility::AlreadyTracked;
    }
    match repository.status_should_ignore(relative_path) {
        Ok(true) => ArtifactGitVisibility::IgnoredForceAddRequired,
        Ok(false) => ArtifactGitVisibility::UntrackedVisible,
        Err(_) => ArtifactGitVisibility::GitVisibilityUnavailable,
    }
}

/// Per-file `content_hash` verification report for one in-memory zstd
/// export/import round trip (no disk I/O). Used by real-repo-scale regression
/// coverage (`tests/team_artifact_calibration.rs`) that must not touch a live
/// project's own `.symforge/` directory.
pub struct ArtifactRoundTripReport {
    pub files: usize,
    pub matched: usize,
    /// `"<path>: <before> != <after>"` (or `"<path>: missing"`) per failure.
    pub mismatches: Vec<String>,
    pub raw_bytes: usize,
    pub compressed_bytes: usize,
}

/// Build the snapshot, postcard-serialize, and zstd-compress it in memory.
/// Returns `(snapshot, raw_bytes, compressed_bytes)`.
fn build_compressed_snapshot(
    index: &LiveIndex,
    project_root: &Path,
) -> anyhow::Result<(IndexSnapshot, Vec<u8>, Vec<u8>)> {
    let canonical_root = dunce::canonicalize(project_root)?;
    let project_id = crate::discovery::project_id_for_canonical_root(&canonical_root);
    let input = capture_snapshot_build_input(index);
    let masked: Vec<String> = input
        .files
        .iter()
        .filter(|(_, file)| file.secrets.is_some())
        .map(|(path, _)| path.clone())
        .collect();
    let mut snapshot = build_snapshot(masked_artifact_input(input), project_root, project_id)?;
    for path in &masked {
        if let Some(file) = snapshot.files.get_mut(path) {
            file.mtime_secs = 0;
        }
    }
    let raw = encode_snapshot(&snapshot)?;
    let compressed = zstd::encode_all(raw.as_slice(), ARTIFACT_BEST_ZSTD_LEVEL)?;
    Ok((snapshot, raw, compressed))
}

/// Compress the current snapshot to in-memory `index.bin.zst` bytes (no disk
/// I/O). Building block for [`export_artifact`] and round-trip regression
/// coverage.
pub fn compress_snapshot(index: &LiveIndex, project_root: &Path) -> anyhow::Result<Vec<u8>> {
    Ok(build_compressed_snapshot(index, project_root)?.2)
}

/// Decompress zstd-compressed artifact bytes to raw postcard bytes (no
/// postcard decode, no disk I/O). Kept separate from postcard decode because
/// the Import flow (contracts/team-artifact.md) verifies `content_hash`
/// against these raw bytes *before* deserializing.
pub fn decompress_artifact_bytes(compressed: &[u8]) -> anyhow::Result<Vec<u8>> {
    zstd::decode_all(compressed).map_err(|e| anyhow::anyhow!("zstd decode failed: {e}"))
}

/// Full in-memory round trip: build -> zstd compress -> decompress ->
/// deserialize, then verify every per-file `content_hash` survived
/// byte-exact. No disk I/O — safe to run against a live project's own index
/// (see `tests/team_artifact_calibration.rs`).
pub fn artifact_round_trip_report(
    index: &LiveIndex,
    project_root: &Path,
) -> anyhow::Result<ArtifactRoundTripReport> {
    let (before, raw, compressed) = build_compressed_snapshot(index, project_root)?;
    let decompressed = decompress_artifact_bytes(&compressed)?;
    let after = decode_snapshot(&decompressed)?;

    let mut matched = 0usize;
    let mut mismatches = Vec::new();
    for (path, bf) in &before.files {
        match after.files.get(path) {
            Some(af) if af.content_hash == bf.content_hash => matched += 1,
            Some(af) => mismatches.push(format!(
                "{path}: {} != {}",
                bf.content_hash, af.content_hash
            )),
            None => mismatches.push(format!("{path}: missing after round-trip")),
        }
    }

    Ok(ArtifactRoundTripReport {
        files: before.files.len(),
        matched,
        mismatches,
        raw_bytes: raw.len(),
        compressed_bytes: compressed.len(),
    })
}

/// Export the current index as the Best-tier `.symforge/index.bin.zst` team
/// artifact plus its `artifact.json` sidecar, and ensure the `.gitattributes`
/// `*.zst merge=ours` hint (A-US2-04) exists at `project_root`. Durable write
/// (named tmp, `sync_all`, rename) for the zst, mirroring [`write_snapshot`];
/// `artifact.json` uses [`crate::idempotency::write_bytes_atomic`].
pub fn export_artifact(
    index: &LiveIndex,
    project_root: &Path,
    access_mode: crate::domain::SourceAccessMode,
    state_placement: &crate::domain::StatePlacement,
    capability: &crate::domain::CapabilityStatus,
) -> anyhow::Result<ArtifactExportReport> {
    if !project_root.is_absolute() || !project_root.is_dir() {
        anyhow::bail!("team_artifact_export_refused: invalid_project_root");
    }
    if access_mode != crate::domain::SourceAccessMode::NormalProject {
        anyhow::bail!("team_artifact_export_refused: explicit_protected_source");
    }
    let crate::domain::StatePlacement::ProjectLocal { directory } = state_placement else {
        anyhow::bail!("team_artifact_export_refused: non_project_local_placement");
    };
    if directory.as_path() != paths::resolve_symforge_dir(project_root) {
        anyhow::bail!("team_artifact_export_refused: project_state_directory_mismatch");
    }
    refuse_unverified_seed(index)?;
    if let crate::domain::CapabilityStatus::Unavailable { reason } = capability {
        anyhow::bail!("team_artifact_export_refused: capability_unavailable:{reason:?}");
    }

    let git_visibility = artifact_git_visibility(project_root);
    let (snapshot, raw, compressed) = build_compressed_snapshot(index, project_root)?;
    let file_count = snapshot.files.len();
    let content_hash = crate::hash::digest_hex(&raw);
    let mut withheld_listed = crate::live_index::search::withheld_catalog_entries(
        index,
        &crate::live_index::search::build_code_mode_withheld(index),
        |_| true,
    );
    let withheld_files = withheld_listed.len();
    withheld_listed.truncate(crate::live_index::search::WITHHELD_PATHS_LISTED);

    let dir = paths::ensure_symforge_dir(project_root)?;
    let final_path = dir.join(ARTIFACT_FILENAME);
    let tmp_path = dir.join(ARTIFACT_TMP_FILENAME);
    persist_named_tmp(&tmp_path, &final_path, &compressed, false, || Ok(())).map_err(|e| {
        anyhow::anyhow!("writing team artifact tmp at {}: {}", tmp_path.display(), e)
    })?;

    let metadata_path = dir.join(ARTIFACT_METADATA_FILENAME);
    let metadata = serde_json::json!({
        "content_hash": content_hash,
        "raw_bytes": raw.len(),
        "compressed_bytes": compressed.len(),
        "files": file_count,
        "withheld_files": withheld_files,
    });
    crate::idempotency::write_bytes_atomic(&metadata_path, &serde_json::to_vec_pretty(&metadata)?)
        .map_err(|e| {
            anyhow::anyhow!(
                "writing team artifact metadata at {}: {}",
                metadata_path.display(),
                e
            )
        })?;

    ensure_gitattributes_merge_hint(project_root)?;

    info!(
        bytes = compressed.len(),
        files = file_count,
        path = %final_path.display(),
        "team artifact exported"
    );

    Ok(ArtifactExportReport {
        path: final_path,
        metadata_path,
        files: file_count,
        raw_bytes: raw.len(),
        compressed_bytes: compressed.len(),
        content_hash,
        git_visibility,
        withheld_files,
        withheld_listed,
    })
}

/// Ensure `project_root/.gitattributes` carries the `*.zst merge=ours` hint
/// (contracts/team-artifact.md § Paths) so merging the shared artifact always
/// keeps the current branch's copy instead of a line-diff conflict on binary
/// content. Idempotent: appends only if the line is not already present;
/// preserves any existing file content byte-for-byte otherwise.
fn ensure_gitattributes_merge_hint(project_root: &Path) -> anyhow::Result<()> {
    const HINT_LINE: &str = "*.zst merge=ours";
    let path = project_root.join(".gitattributes");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    if existing.lines().any(|line| line.trim() == HINT_LINE) {
        return Ok(());
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(HINT_LINE);
    updated.push('\n');
    // V11 writer lane (Feature 020 Slice 4, T064): `.gitattributes` is a
    // repository-source byte write and routes through a SourceMutationPermit.
    // The sibling artifact writes in this export lane (`index.bin.zst`,
    // `artifact.json`) are post-image team-artifact STATE writes and stay
    // permit-free per the frozen retirement contract.
    let authority =
        crate::live_index::index_lifecycle::activation::project_source_authority(project_root);
    let mut write = authority.acquire_write_serialized().map_err(|refusal| {
        anyhow::anyhow!("acquiring write authority for .gitattributes: {refusal:?}")
    })?;
    let receipt = write
        .write(Path::new(".gitattributes"), updated.as_bytes())
        .map_err(|refusal| {
            anyhow::anyhow!("writing .gitattributes at {}: {refusal:?}", path.display())
        })?;
    write.finish_committed(receipt).map_err(|refusal| {
        anyhow::anyhow!(
            "committing .gitattributes at {}: {refusal:?}",
            path.display()
        )
    })?;
    Ok(())
}

/// Read the `content_hash` field out of an `artifact.json` sidecar, if it
/// parses. Returns `None` when the sidecar is missing, is invalid JSON, or
/// lacks the field. Per contracts/team-artifact.md § Integrity failure, the
/// caller ([`import_artifact`]) treats `None` as an integrity failure: the
/// artifact's `content_hash` cannot be verified, so it is quarantined and the
/// daemon falls back to a full index build rather than trusting an
/// unverifiable payload.
fn read_artifact_content_hash(metadata_path: &Path) -> Option<String> {
    let bytes = std::fs::read(metadata_path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value.get("content_hash")?.as_str().map(str::to_string)
}

/// Import the team artifact (`.symforge/index.bin.zst`) per
/// contracts/team-artifact.md § Import flow: decompress, verify
/// `content_hash` against the `artifact.json` sidecar, then deserialize. The
/// returned snapshot rehydrates via the same `snapshot_to_live_index` +
/// stat-check path an `index.bin` load already uses (see `load_snapshot`).
///
/// Any integrity failure (corrupt zstd frame, hash mismatch, corrupt
/// postcard, version mismatch) quarantines the artifact under
/// `.symforge/quarantine/artifacts/` and returns `None`, so the caller falls
/// back to a full cold re-index (contract § Integrity failure).
/// A team artifact whose INTEGRITY has been verified (zstd decode, sidecar
/// `content_hash`, postcard decode, snapshot format version, secret-policy
/// version) but whose IDENTITY has not yet been adjudicated. The local lane
/// (`import_artifact`) refuses foreign state; the explicit portable lane
/// (`import_portable_snapshot`) rebinds it.
struct VerifiedArtifact {
    snapshot: IndexSnapshot,
    artifact_path: std::path::PathBuf,
    metadata_path: std::path::PathBuf,
    compressed: Vec<u8>,
}

fn read_verified_artifact(project_root: &Path) -> Option<VerifiedArtifact> {
    let dir = paths::resolve_symforge_dir(project_root);
    let artifact_path = dir.join(ARTIFACT_FILENAME);
    let metadata_path = dir.join(ARTIFACT_METADATA_FILENAME);

    let compressed = std::fs::read(&artifact_path).ok()?;

    let raw = match decompress_artifact_bytes(&compressed) {
        Ok(raw) => raw,
        Err(e) => {
            warn!("failed to decompress team artifact (corrupt zst?): {e}");
            try_quarantine_bad_artifact(
                project_root,
                &artifact_path,
                &metadata_path,
                &compressed,
                "zstd-decode-error",
                e.to_string(),
            );
            return None;
        }
    };

    // contracts/team-artifact.md § Import flow requires "verify content_hash"
    // BEFORE loading. A missing/unparseable sidecar means the hash cannot be
    // verified — reachable when a crash (or partial checkout) lands between
    // `export_artifact`'s artifact rename and its separate sidecar persist.
    // Do NOT silently trust an unverifiable payload: treat it as an
    // integrity failure (§ Integrity failure), quarantine, and fall back to a
    // full index build.
    let Some(expected_hash) = read_artifact_content_hash(&metadata_path) else {
        warn!(
            path = %artifact_path.display(),
            metadata_path = %metadata_path.display(),
            "team artifact sidecar missing or unparseable — content_hash unverifiable; quarantining and falling back to a full index build"
        );
        try_quarantine_bad_artifact(
            project_root,
            &artifact_path,
            &metadata_path,
            &compressed,
            "missing-sidecar",
            format!(
                "artifact.json missing or unparseable at {}",
                metadata_path.display()
            ),
        );
        return None;
    };

    let actual_hash = crate::hash::digest_hex(&raw);
    if actual_hash != expected_hash {
        warn!(
            "team artifact content_hash mismatch (expected {expected_hash}, got {actual_hash}) — quarantining"
        );
        try_quarantine_bad_artifact(
            project_root,
            &artifact_path,
            &metadata_path,
            &compressed,
            "content-hash-mismatch",
            format!("expected {expected_hash}, got {actual_hash}"),
        );
        return None;
    }

    if let Some(version) = peeked_prior_format_version(&raw) {
        warn!(
            "team artifact snapshot version mismatch: got {version}, expected {CURRENT_VERSION} — will cold re-index"
        );
        try_quarantine_bad_artifact(
            project_root,
            &artifact_path,
            &metadata_path,
            &compressed,
            "version-mismatch",
            format!("snapshot version {version}, expected {CURRENT_VERSION}"),
        );
        return None;
    }

    match decode_snapshot(&raw) {
        Ok(snapshot)
            if snapshot.version == CURRENT_VERSION
                && snapshot.manifest.secret_policy_version
                    != crate::knowledge::SECRET_POLICY_VERSION =>
        {
            warn!(
                "team artifact secret policy mismatch: got {}, expected {} — will cold re-index",
                snapshot.manifest.secret_policy_version,
                crate::knowledge::SECRET_POLICY_VERSION
            );
            try_quarantine_bad_artifact(
                project_root,
                &artifact_path,
                &metadata_path,
                &compressed,
                "secret-policy-mismatch",
                format!(
                    "snapshot secret policy {}, expected {}",
                    snapshot.manifest.secret_policy_version,
                    crate::knowledge::SECRET_POLICY_VERSION
                ),
            );
            None
        }
        Ok(snapshot) if snapshot.version == CURRENT_VERSION => Some(VerifiedArtifact {
            snapshot,
            artifact_path,
            metadata_path,
            compressed,
        }),
        Ok(snapshot) => {
            warn!(
                "team artifact snapshot version mismatch: got {}, expected {} — will cold re-index",
                snapshot.version, CURRENT_VERSION
            );
            try_quarantine_bad_artifact(
                project_root,
                &artifact_path,
                &metadata_path,
                &compressed,
                "version-mismatch",
                format!(
                    "snapshot version {}, expected {}",
                    snapshot.version, CURRENT_VERSION
                ),
            );
            None
        }
        Err(e) => {
            warn!("failed to deserialize team artifact (corrupt postcard?): {e}");
            try_quarantine_bad_artifact(
                project_root,
                &artifact_path,
                &metadata_path,
                &compressed,
                "postcard-decode-error",
                e.to_string(),
            );
            None
        }
    }
}

fn import_artifact(project_root: &Path, expected_project_id: &ProjectId) -> Option<IndexSnapshot> {
    let VerifiedArtifact {
        snapshot,
        artifact_path,
        metadata_path,
        compressed,
    } = read_verified_artifact(project_root)?;

    let identity_result = if &snapshot.project_id != expected_project_id {
        Err(anyhow::anyhow!(
            "team artifact project {}, expected {}",
            snapshot.project_id.0,
            expected_project_id.0
        ))
    } else {
        verify_snapshot_source_identity(&snapshot, project_root)
    };
    if let Err(error) = identity_result {
        warn!(
            detail = %error,
            "team artifact source identity mismatch; quarantining foreign or stale state"
        );
        try_quarantine_bad_artifact(
            project_root,
            &artifact_path,
            &metadata_path,
            &compressed,
            "source-identity-mismatch",
            error.to_string(),
        );
        return None;
    }
    // A teammate's artifact carries the verdicts of THEIR dismissal store.
    // Record that as the held state: background verify re-reads every path
    // either store names before the seed becomes queryable, instead of
    // discarding the whole artifact whenever the stores differ.
    crate::knowledge::secret_dismissals::set_held_dismissals(
        project_root,
        crate::knowledge::secret_dismissals::HeldDismissals {
            digest: snapshot.dismissal_store_digest.clone(),
            paths: snapshot.dismissal_paths.iter().cloned().collect(),
        },
    );
    Some(snapshot)
}

/// The provenance a caller CLAIMS for a portable snapshot import. The engine
/// cannot verify this claim — the explicit opt-in in code (never data) is the
/// guard, per the AAP trust addendum (2026-08-04).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortableSnapshotProvenance {
    /// The artifact was baked HOST-side (image builder or pre-credential
    /// clean-layer capture) into a layer that is read-only until this
    /// boot-time import — nothing that ran inside the sandbox could have
    /// produced or replaced it.
    HostBakedImageLayer,
}

/// Restore-once guard for [`import_portable_snapshot`]: the trust model
/// ("restore exactly once at boot") refuses ANY second attempt in-process,
/// successful or not — a mid-life retry is exactly the re-import lane the
/// embedder explicitly does not want (a sandboxed agent can replace the
/// artifact in its own writable overlay after boot).
static PORTABLE_IMPORT_ATTEMPTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
pub(crate) fn reset_portable_import_guard_for_tests() {
    PORTABLE_IMPORT_ATTEMPTED.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// EXPLICIT opt-in import of a host-baked team artifact
/// (`<root>/.symforge/index.bin.zst`) at a root DIFFERENT from the one it was
/// built at — the sanctioned crossing of the anti-foreign-state identity gate
/// (task #23; AAP rooms R3 warm start).
///
/// What stays enforced (everything content-derived):
/// * artifact integrity — zstd decode, sidecar `content_hash`, postcard
///   decode, snapshot format version, secret-policy version;
/// * root-independent integrity — canonical manifest-digest reconstruction,
///   indexed content digest, and both digests matching the baked header;
/// * git drift — when the snapshot carries a git fingerprint, the RESTORING
///   root's repository must exist and match on object format, tip object id,
///   and reachable-history fingerprint (a stale bake or wrongly provisioned
///   workspace is refused). A non-git snapshot has no disk-anchored
///   fingerprint; post-restore drift there is the background verification's
///   job, exactly as on the same-root lane.
///
/// What is rebound (everything path-derived): the project / repository /
/// source identities move to the restoring root, so subsequent same-root
/// loads, checkpoints, and retargets see a coherent local identity.
///
/// Refusals never quarantine the artifact here — it may live on a shared
/// read-only layer that other sandboxes boot from; integrity-stage failures
/// inside the shared reader keep their existing quarantine behavior (the
/// rename simply fails and logs on a read-only filesystem).
pub fn import_portable_snapshot(
    project_root: &Path,
    state_placement: &StatePlacement,
    provenance: PortableSnapshotProvenance,
) -> Option<IndexSnapshot> {
    if PORTABLE_IMPORT_ATTEMPTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        warn!(
            "portable snapshot import refused: already attempted once in this process \
             (restore-once policy)"
        );
        return None;
    }
    let PortableSnapshotProvenance::HostBakedImageLayer = provenance;

    let (_state_dir, expected_project_id) =
        resolved_snapshot_state(project_root, state_placement).ok()?;
    let VerifiedArtifact { mut snapshot, .. } = read_verified_artifact(project_root)?;

    let (manifest_digest, content_digest) = match verify_snapshot_content_integrity(&snapshot) {
        Ok(digests) => digests,
        Err(error) => {
            warn!(detail = %error, "portable snapshot failed root-independent integrity; refusing");
            return None;
        }
    };
    if snapshot.source_identity.manifest_digest != manifest_digest
        || snapshot.source_identity.indexed_content_digest != content_digest
    {
        warn!("portable snapshot header digests disagree with recomputation; refusing");
        return None;
    }

    let current = match capture_snapshot_source_identity(
        project_root,
        expected_project_id.clone(),
        manifest_digest,
        content_digest,
    ) {
        Ok(current) => current,
        Err(error) => {
            warn!(detail = %error, "capturing restoring-root identity failed; refusing portable import");
            return None;
        }
    };

    match (
        &snapshot.source_identity.repository_fingerprint,
        &current.repository_fingerprint,
    ) {
        (
            RepositoryFingerprint::Git {
                object_format: baked_format,
                tip_object_id: baked_tip,
                reachable_history_fingerprint: baked_history,
                ..
            },
            RepositoryFingerprint::Git {
                object_format: current_format,
                tip_object_id: current_tip,
                reachable_history_fingerprint: current_history,
                ..
            },
        ) => {
            if baked_format != current_format
                || baked_tip != current_tip
                || baked_history != current_history
            {
                warn!(
                    "portable snapshot's git fingerprint does not match the restoring \
                     workspace (stale bake or wrong provisioning); refusing"
                );
                return None;
            }
        }
        (RepositoryFingerprint::Git { .. }, _) => {
            warn!(
                "portable snapshot was git-fingerprinted but the restoring root has no \
                 git repository; refusing"
            );
            return None;
        }
        (RepositoryFingerprint::NonGit { .. }, _) => {}
    }

    snapshot.project_id = expected_project_id;
    snapshot.source_identity = current;
    Some(snapshot)
}

fn quarantine_bad_artifact(
    project_root: &Path,
    artifact_path: &Path,
    metadata_path: &Path,
    compressed_bytes: &[u8],
    reason: &str,
    detail: String,
) -> anyhow::Result<PathBuf> {
    let dir = paths::ensure_artifact_quarantine_dir(project_root)?;
    paths::ensure_state_dir_gitignore(&paths::resolve_symforge_dir(project_root))?;
    let hash = crate::hash::digest_hex(compressed_bytes);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let name = format!(
        "{}-{:09}-{}-{}",
        now.as_secs(),
        now.subsec_nanos(),
        &hash[..16],
        reason
    );
    let quarantine_path = dir.join(format!("{name}.zst"));
    let metadata_out_path = dir.join(format!("{name}.json"));

    write_git_hidden_copy(&quarantine_path, compressed_bytes).map_err(|error| {
        error.context(format!(
            "writing quarantined team artifact at {}",
            quarantine_path.display()
        ))
    })?;

    let quarantine_metadata = serde_json::json!({
        "source_path": artifact_path.to_string_lossy(),
        "quarantine_path": quarantine_path.to_string_lossy(),
        "reason": reason,
        "detail": detail,
        "sha256": hash,
        "bytes": compressed_bytes.len(),
        "quarantined_at_unix_seconds": now.as_secs(),
        "quarantined_at_unix_nanos": now.subsec_nanos(),
    });
    let metadata_bytes = serde_json::to_vec_pretty(&quarantine_metadata)?;
    std::fs::write(&metadata_out_path, metadata_bytes).map_err(|e| {
        anyhow::anyhow!(
            "writing team artifact quarantine metadata at {}: {}",
            metadata_out_path.display(),
            e
        )
    })?;

    // Remove the bad artifact (+ its sidecar) so a later cold start does not
    // retry the same corrupt artifact forever.
    match std::fs::remove_file(artifact_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!(
            path = %artifact_path.display(),
            "failed to remove bad team artifact after quarantine: {error}"
        ),
    }
    let _ = std::fs::remove_file(metadata_path);

    Ok(quarantine_path)
}

fn try_quarantine_bad_artifact(
    project_root: &Path,
    artifact_path: &Path,
    metadata_path: &Path,
    compressed_bytes: &[u8],
    reason: &str,
    detail: String,
) {
    let result = quarantine_bad_artifact(
        project_root,
        artifact_path,
        metadata_path,
        compressed_bytes,
        reason,
        detail,
    );
    record_quarantine_result(&paths::resolve_symforge_dir(project_root), &result);
    match result {
        Ok(quarantine_path) => warn!(
            path = %artifact_path.display(),
            quarantine_path = %quarantine_path.display(),
            reason = reason,
            "bad team artifact quarantined"
        ),
        Err(error) => warn!(
            path = %artifact_path.display(),
            reason = reason,
            "failed to quarantine bad team artifact: {error:#}"
        ),
    }
}

fn refuse_snapshot_paths(
    visibility: Option<&RawWriteGitVisibility>,
    final_path: &Path,
    tmp_path: &Path,
) -> Result<(), GitVisibilityRefusal> {
    if let Some(visibility) = visibility {
        visibility.refuse_if_any_stageable(&[final_path, tmp_path])?;
    }
    Ok(())
}

pub(crate) fn project_local_snapshot_paths_are_git_hidden(state_dir: &Path) -> bool {
    let final_path = state_dir.join(INDEX_FILENAME);
    let temp_path = next_snapshot_temp_path(state_dir);
    let Ok(visibility) = RawWriteGitVisibility::discover(state_dir) else {
        return false;
    };
    refuse_snapshot_paths(visibility.as_ref(), &final_path, &temp_path).is_ok()
}

fn write_snapshot(
    snapshot: IndexSnapshot,
    state_dir: &ProjectStateDir,
    project_root: &Path,
    verify_after_write: bool,
    fence: Option<&SnapshotWriteFence>,
) -> anyhow::Result<(SnapshotWriteReport, Option<SnapshotSourceIdentity>)> {
    // Serialize with postcard
    let bytes = encode_snapshot(&snapshot)?;
    let file_count = snapshot.files.len();

    let (final_path, write_lock) = snapshot_path_and_lock(state_dir)?;

    #[cfg(all(test, feature = "server"))]
    {
        let hook = {
            let mut probe = TEST_BEFORE_SNAPSHOT_WRITE.lock();
            if probe.as_ref().is_some_and(|(path, _)| path == &final_path) {
                probe.take().map(|(_, hook)| hook)
            } else {
                None
            }
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    let _write_guard = write_lock
        .write
        .lock()
        .map_err(|_| anyhow::anyhow!("snapshot path lock poisoned"))?;
    if let Some(fence) = fence
        && (!Arc::ptr_eq(&fence.lock, &write_lock)
            || fence.revision != write_lock.revision.load(Ordering::Acquire))
    {
        return Err(SnapshotWriteSuperseded.into());
    }
    let dir = final_path
        .parent()
        .expect("snapshot path must have a parent directory");
    crate::paths::ensure_state_dir_gitignore(dir)?;
    let git_visibility = RawWriteGitVisibility::discover(dir)?;
    let tmp_path = next_snapshot_temp_path(dir);
    refuse_snapshot_paths(git_visibility.as_ref(), &final_path, &tmp_path)?;

    match std::fs::read(&final_path) {
        Ok(existing_bytes) => {
            let mismatch = if let Some(version) = peeked_prior_format_version(&existing_bytes) {
                let preserved = quarantine_prior_format_seed_locked(
                    state_dir,
                    &final_path,
                    &existing_bytes,
                    version,
                );
                record_quarantine_result(state_dir.as_path(), &preserved);
                preserved?;
                None
            } else {
                match decode_snapshot(&existing_bytes) {
                    Ok(existing) => {
                        if existing.version != CURRENT_VERSION {
                            Some((
                                "version-mismatch",
                                format!(
                                    "snapshot version {}, expected {}",
                                    existing.version, CURRENT_VERSION
                                ),
                            ))
                        } else if existing.project_id != snapshot.project_id {
                            Some((
                                "project-id-mismatch",
                                format!(
                                    "snapshot project {}, expected {}",
                                    existing.project_id.0, snapshot.project_id.0
                                ),
                            ))
                        } else {
                            verify_snapshot_lineage_continuity(
                                &existing,
                                &snapshot.source_identity,
                                project_root,
                            )
                            .err()
                            .map(|error| ("source-identity-mismatch", error.to_string()))
                        }
                    }
                    Err(error) => Some(("deserialize-error", error.to_string())),
                }
            };
            if let Some((reason, detail)) = mismatch {
                refuse_snapshot_paths(git_visibility.as_ref(), &final_path, &tmp_path)?;
                let quarantine_path = quarantine_bad_snapshot_locked(
                    state_dir,
                    &final_path,
                    &existing_bytes,
                    reason,
                    detail,
                )?;
                anyhow::bail!(
                    "refusing to overwrite foreign or invalid snapshot; preserved at {}",
                    quarantine_path.display()
                );
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(anyhow::anyhow!(
                "reading existing snapshot identity at {}: {}",
                final_path.display(),
                error
            ));
        }
    }

    refuse_snapshot_paths(git_visibility.as_ref(), &final_path, &tmp_path)?;
    if let Err(error) = persist_named_tmp(&tmp_path, &final_path, &bytes, true, || {
        refuse_snapshot_paths(git_visibility.as_ref(), &final_path, &tmp_path)?;
        if fence.is_some()
            && snapshot.dismissal_store_digest
                != crate::knowledge::secret_dismissals::dismissal_store_digest(project_root)
        {
            anyhow::bail!("secret dismissal store changed during checkpoint");
        }
        write_lock.revision.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }) {
        return Err(error.context(format!(
            "writing index snapshot tmp at {}",
            tmp_path.display()
        )));
    }

    let trigram_postings = snapshot.trigrams.posting_count();
    let verified_identity = if verify_after_write {
        let source_identity = snapshot.source_identity.clone();
        drop(snapshot);
        let verification = (|| -> Result<(), (&'static str, String)> {
            verify_written_snapshot_bytes(&final_path, &bytes)
                .map_err(|detail| ("written-bytes-mismatch", detail))?;
            let canonical_root = dunce::canonicalize(project_root).map_err(|error| {
                (
                    "source-identity-mismatch",
                    format!(
                        "canonicalizing project root {}: {error}",
                        project_root.display()
                    ),
                )
            })?;
            let expected_project_id =
                crate::discovery::project_id_for_canonical_root(&canonical_root);
            let current_dismissal_digest = || {
                Some(crate::knowledge::secret_dismissals::dismissal_store_digest(
                    project_root,
                ))
            };
            validate_snapshot_restore_compatibility(
                &bytes,
                &expected_project_id,
                project_root,
                current_dismissal_digest,
            )
            .map_err(|failure| failure.into_reason_detail(&expected_project_id))?;
            Ok(())
        })();
        match verification {
            Ok(()) => Some(source_identity),
            Err((reason, detail)) => {
                let rejection = reject_bad_snapshot_locked(
                    state_dir,
                    &final_path,
                    &bytes,
                    reason,
                    detail.clone(),
                );
                record_quarantine_result(state_dir.as_path(), &rejection.quarantine);
                let message = format!(
                    "checkpoint verification failed: {reason}: {detail}{}",
                    rejection.describe_actions(&final_path)
                );
                warn!(
                    reason,
                    detail = %detail,
                    path = %final_path.display(),
                    "checkpoint verification rejected the written snapshot: {message}"
                );
                return Err(SnapshotVerificationFailure {
                    message,
                    written_files: file_count as u64,
                    written_bytes: bytes.len() as u64,
                }
                .into());
            }
        }
    } else {
        None
    };
    clear_rejected_snapshot_marker_locked(&final_path);
    info!(
        bytes = bytes.len(),
        files = file_count,
        trigram_postings,
        path = %final_path.display(),
        "index serialized to project data dir"
    );
    prune_quarantined_snapshots(&snapshot_quarantine_dir(state_dir), None);

    Ok((
        SnapshotWriteReport {
            path: final_path,
            bytes: bytes.len(),
            files: file_count,
        },
        verified_identity,
    ))
}

fn verify_written_snapshot_bytes(path: &Path, expected: &[u8]) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let expected_len = expected.len() as u64;
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("written snapshot is missing at {}", path.display())
        } else {
            format!(
                "reading written snapshot metadata at {}: {error}",
                path.display()
            )
        }
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "written snapshot path is not a regular file: {}",
            path.display()
        ));
    }
    if metadata.len() != expected_len {
        return Err(format!(
            "written snapshot size {} does not match expected {} bytes at {}",
            metadata.len(),
            expected_len,
            path.display()
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| format!("opening written snapshot at {}: {error}", path.display()))?;
    let mut file = file.take(expected_len.saturating_add(1));
    let mut buffer = [0; 8192];
    let mut hasher = Sha256::new();
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| format!("reading written snapshot at {}: {error}", path.display()))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    let observed: [u8; 32] = hasher.finalize().into();
    let expected_hash = crate::hash::digest(expected);
    if observed != expected_hash {
        return Err(format!(
            "written snapshot digest {} does not match expected {} at {}",
            crate::hash::digest_hex(&observed),
            crate::hash::digest_hex(expected),
            path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
fn quarantine_bad_snapshot(
    state_dir: &ProjectStateDir,
    snapshot_path: &Path,
    bytes: &[u8],
    reason: &str,
    detail: String,
) -> anyhow::Result<PathBuf> {
    // Recovered finding #10: quarantine removes the ACTIVE snapshot below, so
    // it must hold the same per-path lock as `write_snapshot` /
    // `reset_snapshot_state`; without it, a concurrent atomic publish can have
    // its freshly renamed `index.bin` deleted out from under it. No caller
    // holds this lock when quarantining (load/verify paths are lock-free), so
    // this cannot self-deadlock.
    let (_canonical_snapshot_path, write_lock) = snapshot_path_and_lock(state_dir)?;
    let _write_guard = write_lock
        .write
        .lock()
        .map_err(|_| anyhow::anyhow!("snapshot path lock poisoned"))?;
    quarantine_bad_snapshot_locked(state_dir, snapshot_path, bytes, reason, detail)
}

const KEPT_QUARANTINED_SNAPSHOTS: usize = 2;

fn snapshot_quarantine_dir(state_dir: &ProjectStateDir) -> PathBuf {
    state_dir
        .as_path()
        .join("quarantine")
        .join("index-snapshots")
}

fn quarantined_snapshot_stem(file_name: &str) -> Option<(u64, u32, &str, &str)> {
    let stem = file_name
        .strip_suffix(".bin")
        .or_else(|| file_name.strip_suffix(".json"))?;
    let mut parts = stem.splitn(4, '-');
    let seconds = parts
        .next()
        .filter(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))?;
    let nanos = parts
        .next()
        .filter(|part| part.len() == 9 && part.bytes().all(|byte| byte.is_ascii_digit()))?;
    parts
        .next()
        .filter(|part| part.len() == 16 && part.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
    let reason = parts.next().filter(|reason| {
        !reason.is_empty()
            && reason
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })?;
    Some((seconds.parse().ok()?, nanos.parse().ok()?, stem, reason))
}

type QuarantinedPairs = BTreeMap<(u64, u32, String), Vec<PathBuf>>;

fn prune_quarantined_snapshots(dir: &Path, just_preserved: Option<&str>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut by_reason: HashMap<String, (bool, QuarantinedPairs)> = HashMap::new();
    for path in entries.flatten().map(|entry| entry.path()) {
        let Some((seconds, nanos, stem, reason)) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(quarantined_snapshot_stem)
        else {
            continue;
        };
        let (holds_preserved, older) = by_reason.entry(reason.to_owned()).or_default();
        if Some(stem) == just_preserved {
            *holds_preserved = true;
            continue;
        }
        older
            .entry((seconds, nanos, stem.to_owned()))
            .or_default()
            .push(path);
    }
    for (holds_preserved, older) in by_reason.into_values() {
        let kept = KEPT_QUARANTINED_SNAPSHOTS - usize::from(holds_preserved);
        let excess = older.len().saturating_sub(kept);
        for path in older.into_values().take(excess).flatten() {
            match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => warn!(
                    path = %path.display(),
                    "failed to remove an older quarantined index snapshot: {error}"
                ),
                _ => {}
            }
        }
    }
}

fn rejected_snapshot_marker_path(snapshot_path: &Path) -> PathBuf {
    snapshot_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(INDEX_REJECTED_MARKER_FILENAME)
}

fn rejected_snapshot_marker_matches(snapshot_path: &Path, bytes: &[u8]) -> bool {
    let marker_path = rejected_snapshot_marker_path(snapshot_path);
    if rejected_snapshot_marker_at_path_matches(snapshot_path, &marker_path, bytes) {
        return true;
    }
    let fallback_path = fallback_rejected_snapshot_marker_path(snapshot_path);
    fallback_path != marker_path
        && rejected_snapshot_marker_at_path_matches(snapshot_path, &fallback_path, bytes)
}

fn rejected_snapshot_marker_at_path_matches(
    snapshot_path: &Path,
    marker_path: &Path,
    bytes: &[u8],
) -> bool {
    let marker_bytes = match std::fs::read(marker_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => {
            warn!(
                path = %marker_path.display(),
                "reading rejected snapshot marker failed, refusing snapshot restore: {error}"
            );
            return true;
        }
    };
    let marker: serde_json::Value = match serde_json::from_slice(&marker_bytes) {
        Ok(marker) => marker,
        Err(error) => {
            warn!(
                path = %marker_path.display(),
                "parsing rejected snapshot marker failed, refusing snapshot restore: {error}"
            );
            return true;
        }
    };
    let Some(rejected_hash) = marker.get("sha256").and_then(|value| value.as_str()) else {
        warn!(
            path = %marker_path.display(),
            "rejected snapshot marker has no sha256 binding, refusing snapshot restore"
        );
        return true;
    };
    let active_hash = crate::hash::digest_hex(bytes);
    let matches = rejected_hash == active_hash;
    if matches {
        warn!(
            path = %snapshot_path.display(),
            marker = %marker_path.display(),
            reason = marker
                .get("reason")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown"),
            "refusing to restore rejected index snapshot bytes"
        );
    }
    matches
}

fn fallback_rejected_snapshot_marker_path(snapshot_path: &Path) -> PathBuf {
    let key =
        crate::hash::digest_hex(crate::paths::normalized_path_string(snapshot_path).as_bytes());
    std::env::temp_dir().join(format!("symforge-index-rejected-{key}.json"))
}

fn rejected_snapshot_marker_bytes(
    snapshot_path: &Path,
    bytes: &[u8],
    reason: &str,
    detail: &str,
) -> anyhow::Result<Vec<u8>> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let marker = serde_json::json!({
        "source_path": snapshot_path.to_string_lossy(),
        "reason": reason,
        "detail": detail,
        "sha256": crate::hash::digest_hex(bytes),
        "bytes": bytes.len(),
        "rejected_at_unix_seconds": now.as_secs(),
        "rejected_at_unix_nanos": now.subsec_nanos(),
    });
    Ok(serde_json::to_vec_pretty(&marker)?)
}

fn write_rejected_snapshot_marker_locked(
    snapshot_path: &Path,
    bytes: &[u8],
    reason: &str,
    detail: &str,
) -> anyhow::Result<PathBuf> {
    let marker_path = rejected_snapshot_marker_path(snapshot_path);
    let parent = marker_path.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "rejected snapshot marker path has no parent: {}",
            marker_path.display()
        )
    })?;
    let tmp_path = parent.join(format!(
        "{}.tmp.{}.{}",
        INDEX_REJECTED_MARKER_FILENAME,
        std::process::id(),
        SNAPSHOT_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    crate::gitignore_hygiene::refuse_git_visible_raw_write(&marker_path).map_err(|error| {
        anyhow::anyhow!(
            "refusing git-visible rejected snapshot marker at {}: {error}",
            marker_path.display()
        )
    })?;
    crate::gitignore_hygiene::refuse_git_visible_raw_write(&tmp_path).map_err(|error| {
        anyhow::anyhow!(
            "refusing git-visible rejected snapshot marker tmp at {}: {error}",
            tmp_path.display()
        )
    })?;
    let marker_bytes = rejected_snapshot_marker_bytes(snapshot_path, bytes, reason, detail)?;
    persist_named_tmp(&tmp_path, &marker_path, &marker_bytes, true, || Ok(())).map_err(
        |error| {
            error.context(format!(
                "writing rejected snapshot marker at {}",
                marker_path.display()
            ))
        },
    )?;
    Ok(marker_path)
}

fn write_fallback_rejected_snapshot_marker_locked(
    snapshot_path: &Path,
    bytes: &[u8],
    reason: &str,
    detail: &str,
) -> anyhow::Result<PathBuf> {
    let marker_path = fallback_rejected_snapshot_marker_path(snapshot_path);
    let tmp_path = marker_path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        SNAPSHOT_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let marker_bytes = rejected_snapshot_marker_bytes(snapshot_path, bytes, reason, detail)?;
    persist_named_tmp(&tmp_path, &marker_path, &marker_bytes, true, || Ok(())).map_err(
        |error| {
            error.context(format!(
                "writing fallback rejected snapshot marker at {}",
                marker_path.display()
            ))
        },
    )?;
    Ok(marker_path)
}

fn clear_rejected_snapshot_marker_locked(snapshot_path: &Path) {
    let marker_path = rejected_snapshot_marker_path(snapshot_path);
    match std::fs::remove_file(&marker_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!(
            path = %marker_path.display(),
            "failed to clear stale rejected snapshot marker: {error}"
        ),
    }
    let fallback_path = fallback_rejected_snapshot_marker_path(snapshot_path);
    match std::fs::remove_file(&fallback_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!(
            path = %fallback_path.display(),
            "failed to clear stale fallback rejected snapshot marker: {error}"
        ),
    }
}

enum RejectedSnapshotActiveState {
    Removed,
    Missing,
    PreservedNewer,
    RemoveFailed(std::io::Error),
    Unconfirmed(std::io::Error),
}

struct SnapshotRejectionOutcome {
    quarantine: anyhow::Result<PathBuf>,
    marker: Option<anyhow::Result<PathBuf>>,
    fallback_marker: Option<anyhow::Result<PathBuf>>,
    active: RejectedSnapshotActiveState,
}

impl SnapshotRejectionOutcome {
    fn active_may_still_hold_rejected_bytes(&self) -> bool {
        matches!(
            &self.active,
            RejectedSnapshotActiveState::RemoveFailed(_)
                | RejectedSnapshotActiveState::Unconfirmed(_)
        )
    }

    fn describe_actions(&self, snapshot_path: &Path) -> String {
        let mut actions = String::new();
        match &self.quarantine {
            Ok(quarantine_path) => actions.push_str(&format!(
                "; rejected snapshot quarantined at {}",
                quarantine_path.display()
            )),
            Err(error) => actions.push_str(&format!(
                "; quarantining rejected snapshot failed: {error:#}"
            )),
        }
        match &self.active {
            RejectedSnapshotActiveState::Removed => actions.push_str(&format!(
                "; active rejected snapshot removed from {}",
                snapshot_path.display()
            )),
            RejectedSnapshotActiveState::Missing => {}
            RejectedSnapshotActiveState::PreservedNewer => actions.push_str(&format!(
                "; active snapshot changed during quarantine and was preserved at {}",
                snapshot_path.display()
            )),
            RejectedSnapshotActiveState::RemoveFailed(error) => actions.push_str(&format!(
                "; active rejected snapshot could not be removed from {}: {error}",
                snapshot_path.display()
            )),
            RejectedSnapshotActiveState::Unconfirmed(error) => actions.push_str(&format!(
                "; could not confirm active snapshot removal at {}: {error}",
                snapshot_path.display()
            )),
        }
        if self.active_may_still_hold_rejected_bytes()
            && let Some(marker) = &self.marker
        {
            let marker_path = rejected_snapshot_marker_path(snapshot_path);
            match marker {
                Ok(_) => actions.push_str(&format!(
                    "; rejected snapshot marker at {} refuses future restores of these exact bytes",
                    marker_path.display()
                )),
                Err(error) => actions.push_str(&format!(
                    "; writing rejected snapshot marker at {} failed: {error:#}; rejected snapshot cannot be marked at rest",
                    marker_path.display()
                )),
            }
            if let Some(fallback) = &self.fallback_marker {
                match fallback {
                    Ok(path) => actions.push_str(&format!(
                        "; fallback rejection marker at {} refuses future restores of these exact bytes",
                        path.display()
                    )),
                    Err(error) => actions.push_str(&format!(
                        "; writing fallback rejection marker failed: {error:#}"
                    )),
                }
            }
        }
        actions
    }
}

fn reject_bad_snapshot_locked(
    state_dir: &ProjectStateDir,
    snapshot_path: &Path,
    bytes: &[u8],
    reason: &str,
    detail: String,
) -> SnapshotRejectionOutcome {
    let rejected_hash = crate::hash::digest_hex(bytes);
    let quarantine = quarantine_bad_snapshot_copy_locked(
        state_dir,
        snapshot_path,
        bytes,
        reason,
        detail.clone(),
    );
    let mut marker = None;
    let mut fallback_marker = None;
    let active = match std::fs::read(snapshot_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            RejectedSnapshotActiveState::Missing
        }
        Err(error) => {
            marker = Some(write_rejected_snapshot_marker_locked(
                snapshot_path,
                bytes,
                reason,
                &detail,
            ));
            RejectedSnapshotActiveState::Unconfirmed(error)
        }
        Ok(current) if crate::hash::digest_hex(&current) == rejected_hash => {
            let marker_result =
                write_rejected_snapshot_marker_locked(snapshot_path, bytes, reason, &detail);
            match std::fs::read(snapshot_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if marker_result.is_ok() {
                        clear_rejected_snapshot_marker_locked(snapshot_path);
                    }
                    RejectedSnapshotActiveState::Missing
                }
                Err(error) => {
                    marker = Some(marker_result);
                    RejectedSnapshotActiveState::Unconfirmed(error)
                }
                Ok(current) if crate::hash::digest_hex(&current) != rejected_hash => {
                    if marker_result.is_ok() {
                        clear_rejected_snapshot_marker_locked(snapshot_path);
                    }
                    RejectedSnapshotActiveState::PreservedNewer
                }
                Ok(_) => match std::fs::remove_file(snapshot_path) {
                    Ok(()) => {
                        if marker_result.is_ok() {
                            clear_rejected_snapshot_marker_locked(snapshot_path);
                        }
                        RejectedSnapshotActiveState::Removed
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if marker_result.is_ok() {
                            clear_rejected_snapshot_marker_locked(snapshot_path);
                        }
                        RejectedSnapshotActiveState::Missing
                    }
                    Err(error) => {
                        if marker_result.is_err() {
                            fallback_marker = Some(write_fallback_rejected_snapshot_marker_locked(
                                snapshot_path,
                                bytes,
                                reason,
                                &detail,
                            ));
                        }
                        marker = Some(marker_result);
                        RejectedSnapshotActiveState::RemoveFailed(error)
                    }
                },
            }
        }
        Ok(_) => RejectedSnapshotActiveState::PreservedNewer,
    };
    SnapshotRejectionOutcome {
        quarantine,
        marker,
        fallback_marker,
        active,
    }
}

fn quarantine_bad_snapshot_copy_locked(
    state_dir: &ProjectStateDir,
    snapshot_path: &Path,
    bytes: &[u8],
    reason: &str,
    detail: String,
) -> anyhow::Result<PathBuf> {
    let dir = snapshot_quarantine_dir(state_dir);
    std::fs::create_dir_all(&dir).map_err(|error| {
        anyhow::anyhow!(
            "creating snapshot quarantine directory {}: {}",
            dir.display(),
            error
        )
    })?;
    let hash = crate::hash::digest_hex(bytes);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let name = format!(
        "{}-{:09}-{}-{}",
        now.as_secs(),
        now.subsec_nanos(),
        &hash[..16],
        reason
    );
    let quarantine_path = dir.join(format!("{name}.bin"));
    let metadata_path = dir.join(format!("{name}.json"));
    write_git_hidden_copy(&quarantine_path, bytes).map_err(|error| {
        error.context(format!(
            "writing quarantined index snapshot at {}",
            quarantine_path.display()
        ))
    })?;

    let metadata = serde_json::json!({
        "source_path": snapshot_path.to_string_lossy(),
        "quarantine_path": quarantine_path.to_string_lossy(),
        "reason": reason,
        "detail": detail,
        "sha256": hash,
        "bytes": bytes.len(),
        "quarantined_at_unix_seconds": now.as_secs(),
        "quarantined_at_unix_nanos": now.subsec_nanos(),
    });
    let metadata_bytes = serde_json::to_vec_pretty(&metadata)?;
    std::fs::write(&metadata_path, metadata_bytes).map_err(|e| {
        anyhow::anyhow!(
            "writing index snapshot quarantine metadata at {}: {}",
            metadata_path.display(),
            e
        )
    })?;
    prune_quarantined_snapshots(&dir, Some(&name));
    Ok(quarantine_path)
}

fn quarantine_bad_snapshot_locked(
    state_dir: &ProjectStateDir,
    snapshot_path: &Path,
    bytes: &[u8],
    reason: &str,
    detail: String,
) -> anyhow::Result<PathBuf> {
    reject_bad_snapshot_locked(state_dir, snapshot_path, bytes, reason, detail).quarantine
}

/// Frozen 020:T065 (the live wiring): quarantine a PRIOR-format (V10) seed
/// under the `.symforge/v11/` migration namespace, PRESERVING the original
/// file — the legacy store is the rollback artifact and an 11.x process
/// never destroys it. Dedupes by content digest so repeated starts against
/// the same seed do not accumulate copies. Metadata carries structure only
/// (paths, digest, reason), never file content beyond the seed copy itself.
fn try_quarantine_v10_seed(
    state_dir: &ProjectStateDir,
    snapshot_path: &Path,
    bytes: &[u8],
    version: u32,
) {
    let result = (|| {
        let (_, lock) = snapshot_path_and_lock(state_dir)?;
        let _guard = lock
            .write
            .lock()
            .map_err(|_| anyhow::anyhow!("snapshot path lock poisoned"))?;
        quarantine_prior_format_seed_locked(state_dir, snapshot_path, bytes, version)
    })();
    record_quarantine_result(state_dir.as_path(), &result);
    match result {
        Ok(quarantine_path) => warn!(
            path = %snapshot_path.display(),
            quarantine_path = %quarantine_path.display(),
            "prior-format snapshot preserved for rollback; rebuilding"
        ),
        Err(error) => {
            warn!(path = %snapshot_path.display(), "prior-format snapshot quarantine failed: {error:#}")
        }
    }
}

fn quarantine_prior_format_seed_locked(
    state_dir: &ProjectStateDir,
    snapshot_path: &Path,
    bytes: &[u8],
    version: u32,
) -> anyhow::Result<PathBuf> {
    let dir = state_dir
        .as_path()
        .join("v11")
        .join("quarantine")
        .join("index-snapshots");
    std::fs::create_dir_all(&dir)?;
    paths::ensure_state_dir_gitignore(state_dir.as_path())?;
    let hash = crate::hash::digest_hex(bytes);
    let suffix = format!("-{}-v10-format-seed.bin", &hash[..16]);
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().ends_with(&suffix)
            && entry.file_type()?.is_file()
            && quarantine_copy_matches(&entry.path(), bytes)
        {
            let path = entry.path();
            refuse_git_visible_raw_write(&path)?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)?
                .sync_all()?;
            #[cfg(unix)]
            std::fs::File::open(&dir)?.sync_all()?;
            return Ok(path);
        }
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let name = format!(
        "{}-{:09}-{}-v10-format-seed",
        now.as_secs(),
        now.subsec_nanos(),
        &hash[..16]
    );
    let quarantine_path = dir.join(format!("{name}.bin"));
    let metadata_path = dir.join(format!("{name}.json"));
    write_git_hidden_copy(&quarantine_path, bytes)?;
    let metadata = serde_json::json!({
        "source_path": snapshot_path.to_string_lossy(),
        "quarantine_path": quarantine_path.to_string_lossy(),
        "reason": "v10-format-seed",
        "detail": format!("snapshot format {version}, current {CURRENT_VERSION}"),
        "sha256": hash,
        "bytes": bytes.len(),
        "original_preserved": true,
        "quarantined_at_unix_seconds": now.as_secs(),
        "quarantined_at_unix_nanos": now.subsec_nanos(),
    });
    std::fs::write(metadata_path, serde_json::to_vec_pretty(&metadata)?)?;
    Ok(quarantine_path)
}

fn quarantine_copy_matches(path: &Path, bytes: &[u8]) -> bool {
    use std::io::Read;

    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|metadata| metadata.len() == bytes.len() as u64)
    {
        return false;
    }
    let mut buffer = [0; 8192];
    bytes.chunks(buffer.len()).all(|expected| {
        let observed = &mut buffer[..expected.len()];
        file.read_exact(observed).is_ok() && observed == expected
    })
}

fn try_quarantine_bad_snapshot(
    state_dir: &ProjectStateDir,
    snapshot_path: &Path,
    bytes: &[u8],
    reason: &str,
    detail: String,
) {
    let result = (|| -> anyhow::Result<SnapshotRejectionOutcome> {
        let (_, write_lock) = snapshot_path_and_lock(state_dir)?;
        let _write_guard = write_lock
            .write
            .lock()
            .map_err(|_| anyhow::anyhow!("snapshot path lock poisoned"))?;
        Ok(reject_bad_snapshot_locked(
            state_dir,
            snapshot_path,
            bytes,
            reason,
            detail,
        ))
    })();
    match result {
        Ok(outcome) => {
            record_quarantine_result(state_dir.as_path(), &outcome.quarantine);
            let actions = outcome.describe_actions(snapshot_path);
            match &outcome.quarantine {
                Ok(quarantine_path) => warn!(
                    path = %snapshot_path.display(),
                    quarantine_path = %quarantine_path.display(),
                    reason = reason,
                    "bad index snapshot quarantined{actions}"
                ),
                Err(error) => warn!(
                    path = %snapshot_path.display(),
                    reason = reason,
                    "failed to quarantine bad index snapshot: {error:#}{actions}"
                ),
            }
        }
        Err(error) => warn!(
            path = %snapshot_path.display(),
            reason = reason,
            "failed to quarantine bad index snapshot: {error:#}"
        ),
    }
}

/// Postcard writes `IndexSnapshot.version` as the first varint and no struct
/// header. Peek it so a prior-format payload is a version mismatch even when
/// the rest of the schema no longer decodes.
fn peek_snapshot_version(bytes: &[u8]) -> Option<u32> {
    let mut value: u64 = 0;
    for i in 0..5 {
        let byte = *bytes.get(i)?;
        value |= u64::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            return u32::try_from(value).ok();
        }
    }
    None
}

/// `Some(version)` when the leading varint names a snapshot format older than
/// [`CURRENT_VERSION`]. Those payloads are refused before decode.
///
/// `None` when the varint matches current, cannot be read, or is newer. A
/// newer varint is not a future snapshot until the payload decodes with a
/// different version field. Garbage often starts with a one-byte varint, and
/// treating that as a version mismatch mislabels corrupt bytes.
fn peeked_prior_format_version(bytes: &[u8]) -> Option<u32> {
    let version = peek_snapshot_version(bytes)?;
    (version < CURRENT_VERSION).then_some(version)
}

/// Load an `IndexSnapshot` from the project's data directory.
///
/// Returns `None` (not panic) on:
/// - file not found (first run or crash)
/// - version mismatch (schema upgrade)
/// - corrupt / truncated bytes
pub fn load_snapshot(
    project_root: &Path,
    state_placement: &StatePlacement,
) -> Option<IndexSnapshot> {
    load_snapshot_with_dismissal_digest(project_root, state_placement, || {
        Some(crate::knowledge::secret_dismissals::dismissal_store_digest(
            project_root,
        ))
    })
}

/// Load using the source authority already admitted by the caller. The state
/// directory remains the caller's protected persistence placement; source
/// metadata such as dismissals comes only from the original source anchor.
#[cfg(feature = "server")]
pub(crate) fn load_snapshot_bound(
    project_root: &Path,
    state_placement: &StatePlacement,
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
) -> Result<Option<IndexSnapshot>, BoundRestoreRefusal> {
    let dismissal_digest = admitted_dismissal_store_digest(authority)?;
    let snapshot = load_snapshot_with_dismissal_digest(project_root, state_placement, || {
        Some(dismissal_digest)
    });
    authority
        .verify_physical_root_anchor()
        .map_err(|_| BoundRestoreRefusal::SourceMoved)?;
    Ok(snapshot)
}

/// Digest of the dismissal store read through the admitted source anchor,
/// with the same classes as [`crate::knowledge::secret_dismissals::dismissal_store_digest`]:
/// empty when absent, the refused marker when the store cannot be read as a
/// bounded regular file (a non-directory `.symforge`, a link, an oversize or
/// unreadable file), else the content digest. Only a revoked lease or a failed
/// anchor is `SourceMoved`: one unreadable file beneath the root is not
/// evidence that the root itself was replaced.
#[cfg(any(feature = "server", feature = "embed"))]
pub(crate) fn admitted_dismissal_store_digest(
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
) -> Result<String, BoundRestoreRefusal> {
    use crate::index_lifecycle::physical_root::RootRefusal;
    use crate::knowledge::secret_dismissals as dismissals;
    authority
        .with_source_anchor_read(|lease| {
            match crate::index_lifecycle::physical_root::read_regular_beneath(
                lease,
                Path::new(dismissals::DISMISSAL_STORE_REL),
                dismissals::DISMISSAL_STORE_MAX_BYTES as usize,
            ) {
                Ok(bytes) => Ok(bytes
                    .as_deref()
                    .map(crate::hash::digest_hex)
                    .unwrap_or_default()),
                Err(RootRefusal::LeaseRevoked) => Err(RootRefusal::LeaseRevoked),
                // The same marker `dismissal_store_digest` records for a
                // refused store, so a snapshot taken under it still matches.
                Err(_) => Ok("refused".to_string()),
            }
        })
        .map_err(|_| BoundRestoreRefusal::SourceMoved)
}

#[cfg(feature = "embed")]
pub(crate) fn load_snapshot_with_admitted_dismissals(
    project_root: &Path,
    state_placement: &StatePlacement,
    dismissal_digest: &str,
) -> Option<IndexSnapshot> {
    load_snapshot_with_dismissal_digest(project_root, state_placement, || {
        Some(dismissal_digest.to_owned())
    })
}

#[cfg(test)]
pub(crate) fn read_written_snapshot(
    project_root: &Path,
    state_placement: &StatePlacement,
) -> Option<IndexSnapshot> {
    let (state_dir, _) = resolved_snapshot_state(project_root, state_placement).ok()?;
    decode_snapshot(&std::fs::read(state_dir.as_path().join(INDEX_FILENAME)).ok()?).ok()
}

fn load_snapshot_with_dismissal_digest(
    project_root: &Path,
    state_placement: &StatePlacement,
    dismissal_digest: impl FnOnce() -> Option<String>,
) -> Option<IndexSnapshot> {
    let (state_dir, expected_project_id) =
        resolved_snapshot_state(project_root, state_placement).ok()?;
    let path = state_dir.as_path().join(INDEX_FILENAME);

    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // contracts/team-artifact.md § Import flow: index.bin missing but a
            // team-shared index.bin.zst artifact may be present — import it
            // instead of dropping straight to a full cold re-index. Absent
            // artifact too (the common first-run case) falls through to `None`.
            let snapshot = match state_placement {
                StatePlacement::ProjectLocal { .. } => {
                    import_artifact(project_root, &expected_project_id)
                }
                StatePlacement::UserLocal { .. } | StatePlacement::MemoryOnly { .. } => None,
            }?;
            return Some(snapshot);
        }
        Err(_) => {
            // Any other read failure (permissions, etc.) is the pre-existing
            // "give up, caller re-indexes" behavior.
            return None;
        }
    };
    if rejected_snapshot_marker_matches(&path, &bytes) {
        return None;
    }

    let snapshot = match validate_snapshot_restore_compatibility(
        &bytes,
        &expected_project_id,
        project_root,
        dismissal_digest,
    ) {
        Ok(snapshot) => snapshot,
        Err(failure) => {
            match failure {
                SnapshotCompatibilityFailure::PriorFormat(version) => {
                    warn!(
                        "index snapshot carries prior format {version} (current {CURRENT_VERSION}) — preserved in place, will re-index"
                    );
                    try_quarantine_v10_seed(state_dir, &path, &bytes, version);
                }
                SnapshotCompatibilityFailure::Deserialize(error) => {
                    warn!("failed to deserialize index snapshot (corrupt?): {error}");
                    try_quarantine_bad_snapshot(
                        state_dir,
                        &path,
                        &bytes,
                        "deserialize-error",
                        error.to_string(),
                    );
                }
                SnapshotCompatibilityFailure::VersionMismatch(version) => {
                    warn!(
                        "index snapshot version mismatch: got {version}, expected {CURRENT_VERSION} — will re-index"
                    );
                    try_quarantine_bad_snapshot(
                        state_dir,
                        &path,
                        &bytes,
                        "version-mismatch",
                        format!("snapshot version {version}, expected {CURRENT_VERSION}"),
                    );
                }
                SnapshotCompatibilityFailure::SecretPolicyMismatch(version) => {
                    warn!(
                        "index snapshot secret policy mismatch: got {version}, expected {} — will re-scout",
                        crate::knowledge::SECRET_POLICY_VERSION
                    );
                    try_quarantine_bad_snapshot(
                        state_dir,
                        &path,
                        &bytes,
                        "secret-policy-mismatch",
                        format!(
                            "snapshot secret policy {version}, expected {}",
                            crate::knowledge::SECRET_POLICY_VERSION
                        ),
                    );
                }
                SnapshotCompatibilityFailure::ProjectIdMismatch(actual) => {
                    warn!(
                        expected_project_id = %expected_project_id.0,
                        actual_project_id = %actual.0,
                        "index snapshot project identity mismatch — refusing foreign state"
                    );
                    try_quarantine_bad_snapshot(
                        state_dir,
                        &path,
                        &bytes,
                        "project-id-mismatch",
                        format!(
                            "snapshot project {}, expected {}",
                            actual.0, expected_project_id.0
                        ),
                    );
                }
                SnapshotCompatibilityFailure::SourceIdentityMismatch(error) => {
                    warn!(
                        detail = %error,
                        "index snapshot source identity mismatch — refusing foreign or stale state"
                    );
                    try_quarantine_bad_snapshot(
                        state_dir,
                        &path,
                        &bytes,
                        "source-identity-mismatch",
                        error.to_string(),
                    );
                }
                SnapshotCompatibilityFailure::DismissalMismatch => {
                    warn!("index snapshot secret dismissals changed — will re-scout");
                    try_quarantine_bad_snapshot(
                        state_dir,
                        &path,
                        &bytes,
                        "secret-dismissals-mismatch",
                        "snapshot secret dismissals differ from the repository's".to_string(),
                    );
                }
            }
            return None;
        }
    };
    crate::knowledge::secret_dismissals::set_held_dismissals(
        project_root,
        crate::knowledge::secret_dismissals::HeldDismissals {
            digest: snapshot.dismissal_store_digest.clone(),
            paths: snapshot.dismissal_paths.iter().cloned().collect(),
        },
    );

    Some(snapshot)
}

enum SnapshotCompatibilityFailure {
    PriorFormat(u32),
    Deserialize(anyhow::Error),
    VersionMismatch(u32),
    SecretPolicyMismatch(u32),
    ProjectIdMismatch(ProjectId),
    SourceIdentityMismatch(anyhow::Error),
    DismissalMismatch,
}

impl SnapshotCompatibilityFailure {
    fn into_reason_detail(self, expected_project_id: &ProjectId) -> (&'static str, String) {
        match self {
            Self::PriorFormat(version) | Self::VersionMismatch(version) => (
                "version-mismatch",
                format!("snapshot version {version}, expected {CURRENT_VERSION}"),
            ),
            Self::Deserialize(error) => ("deserialize-error", error.to_string()),
            Self::SecretPolicyMismatch(version) => (
                "secret-policy-mismatch",
                format!(
                    "snapshot secret policy {version}, expected {}",
                    crate::knowledge::SECRET_POLICY_VERSION
                ),
            ),
            Self::ProjectIdMismatch(actual) => (
                "project-id-mismatch",
                format!(
                    "snapshot project {}, expected {}",
                    actual.0, expected_project_id.0
                ),
            ),
            Self::SourceIdentityMismatch(error) => ("source-identity-mismatch", error.to_string()),
            Self::DismissalMismatch => (
                "secret-dismissals-mismatch",
                "snapshot secret dismissals differ from the repository's".to_string(),
            ),
        }
    }
}

fn validate_snapshot_restore_compatibility(
    bytes: &[u8],
    expected_project_id: &ProjectId,
    project_root: &Path,
    dismissal_digest: impl FnOnce() -> Option<String>,
) -> Result<IndexSnapshot, SnapshotCompatibilityFailure> {
    if let Some(version) = peeked_prior_format_version(bytes) {
        return Err(SnapshotCompatibilityFailure::PriorFormat(version));
    }
    let mut snapshot = decode_snapshot(bytes).map_err(SnapshotCompatibilityFailure::Deserialize)?;
    if snapshot.version != CURRENT_VERSION {
        if snapshot.version < CURRENT_VERSION {
            return Err(SnapshotCompatibilityFailure::PriorFormat(snapshot.version));
        }
        return Err(SnapshotCompatibilityFailure::VersionMismatch(
            snapshot.version,
        ));
    }
    if snapshot.manifest.secret_policy_version != crate::knowledge::SECRET_POLICY_VERSION {
        return Err(SnapshotCompatibilityFailure::SecretPolicyMismatch(
            snapshot.manifest.secret_policy_version,
        ));
    }
    if snapshot.project_id != *expected_project_id {
        return Err(SnapshotCompatibilityFailure::ProjectIdMismatch(
            snapshot.project_id,
        ));
    }
    bind_snapshot_to_current_source(&mut snapshot, project_root)
        .map_err(SnapshotCompatibilityFailure::SourceIdentityMismatch)?;
    if Some(snapshot.dismissal_store_digest.as_str()) != dismissal_digest().as_deref() {
        return Err(SnapshotCompatibilityFailure::DismissalMismatch);
    }
    Ok(snapshot)
}

/// The project-local state placement for `project_root`
/// (`<canonical root>/.symforge`) — the placement every default single-project
/// deployment writes its `index.bin` under.
///
/// Embedder-facing (spec: task #22, AAP ask 2a): an embedder holds only a
/// project root; constructing a [`StatePlacement`] otherwise requires the
/// discovery `RootBinding` machinery the embed surface deliberately omits.
/// Errors only when the root cannot be canonicalized (missing directory).
pub fn project_local_state_placement(project_root: &Path) -> anyhow::Result<StatePlacement> {
    let canonical = dunce::canonicalize(project_root).map_err(|error| {
        anyhow::anyhow!(
            "canonicalizing project root {}: {}",
            project_root.display(),
            error
        )
    })?;
    Ok(StatePlacement::ProjectLocal {
        directory: crate::domain::ProjectStateDir::new(crate::paths::resolve_symforge_dir(
            &canonical,
        )),
    })
}

/// [`load_snapshot`] against `project_root`'s project-local placement — the
/// one-argument embedder entry point.
pub fn load_snapshot_for_root(project_root: &Path) -> Option<IndexSnapshot> {
    let placement = project_local_state_placement(project_root).ok()?;
    load_snapshot(project_root, &placement)
}

/// Whether a usable snapshot exists for `project_root` (project-local
/// placement): present, current format + secret-policy version, and matching
/// project/source identity.
///
/// AAP ask 2a's fallback probe. This performs the FULL [`load_snapshot`]
/// validation (a `true` here means the subsequent restore will succeed against
/// unchanged disk state), so a caller about to restore should just call
/// [`load_snapshot_for_root`] once and keep the snapshot instead of probing
/// first — this probe is for readiness reporting, not a fast pre-check.
pub fn snapshot_compatible(project_root: &Path) -> bool {
    load_snapshot_for_root(project_root).is_some()
}

fn snapshot_entry_source_id(path: &str) -> u64 {
    path.as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |acc, byte| {
            acc.wrapping_mul(0x0100_0000_01b3)
                .wrapping_add(u64::from(*byte))
        })
}

fn snapshot_entry_stamp(content_hash: &str) -> u64 {
    content_hash
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |acc, byte| {
            acc.wrapping_mul(0x0100_0000_01b3)
                .wrapping_add(u64::from(*byte))
        })
}

/// Resolve the raw snapshot wire bytes used for restore proof.
///
/// Prefer the live `index.bin`; when absent (team-artifact warm start with only
/// `.symforge/index.bin.zst`), fall back to the verified artifact payload so
/// capacity and declared_len reflect honest wire rather than a fake promote.
fn resolve_snapshot_restore_wire(project_root: &Path) -> Option<Vec<u8>> {
    let placement = project_local_state_placement(project_root).ok()?;
    let (state_dir, _) = resolved_snapshot_state(project_root, &placement).ok()?;
    let path = state_dir.as_path().join(INDEX_FILENAME);
    if let Ok(bytes) = std::fs::read(&path) {
        return Some(bytes);
    }
    let verified = read_verified_artifact(project_root)?;
    decompress_artifact_bytes(&verified.compressed).ok()
}

fn snapshot_restore_wire_declared_len(wire_bytes: Option<&[u8]>) -> u64 {
    wire_bytes.map(|bytes| bytes.len() as u64).unwrap_or(0)
}

fn build_snapshot_seed_from_index(
    snapshot: &IndexSnapshot,
    declared_len: u64,
) -> (SnapshotSeed, BTreeMap<u64, String>) {
    let mut paths: Vec<&String> = snapshot.files.keys().collect();
    paths.sort();
    let mut entries = Vec::with_capacity(paths.len());
    let mut source_to_path = BTreeMap::new();
    for path in paths {
        let file = &snapshot.files[path.as_str()];
        let source = snapshot_entry_source_id(path);
        let stamp = snapshot_entry_stamp(&file.content_hash);
        source_to_path.insert(source, path.clone());
        entries.push((source, stamp));
    }
    let seed = SnapshotSeed {
        version: snapshot.version,
        declared_len,
        root_digest: seed_digest(&entries),
        entries,
        opaque_note: Vec::new(),
    };
    (seed, source_to_path)
}

fn try_quarantine_snapshot_restore_wire(
    project_root: &Path,
    wire_bytes: &[u8],
    reason: &str,
    detail: String,
) {
    let Ok(placement) = project_local_state_placement(project_root) else {
        return;
    };
    let Ok((state_dir, _)) = resolved_snapshot_state(project_root, &placement) else {
        return;
    };
    let index_path = state_dir.as_path().join(INDEX_FILENAME);
    if index_path.exists() {
        try_quarantine_bad_snapshot(state_dir, &index_path, wire_bytes, reason, detail.clone());
        return;
    }
    if let Some(VerifiedArtifact {
        artifact_path,
        metadata_path,
        compressed,
        ..
    }) = read_verified_artifact(project_root)
    {
        try_quarantine_bad_artifact(
            project_root,
            &artifact_path,
            &metadata_path,
            &compressed,
            reason,
            detail,
        );
    }
}

fn snapshot_restore_decode_capacity(snapshot: &IndexSnapshot, wire_len: u64) -> u64 {
    let usage = &snapshot.manifest.usage;
    wire_len
        .saturating_add(usage.catalog_metadata_bytes)
        .saturating_add(snapshot.files.len() as u64 * 16)
        .max(wire_len)
}

#[cfg(test)]
fn prove_snapshot_entry_on_disk(
    project_root: &Path,
    source_to_path: &BTreeMap<u64, String>,
    files: &HashMap<String, IndexedFileSnapshot>,
    source: u64,
    stamp: u64,
) -> bool {
    let Some(path) = source_to_path.get(&source) else {
        return false;
    };
    let Some(file) = files.get(path.as_str()) else {
        return false;
    };
    if snapshot_entry_stamp(&file.content_hash) != stamp {
        return false;
    }
    let abs_path = project_root.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
    let Ok(bytes) = std::fs::read(&abs_path) else {
        return false;
    };
    crate::hash::digest_hex(&bytes) == file.content_hash
}

/// Per-entry restore proof via [`SnapshotStore`]. Aggregate
/// [`SnapshotVerifyState`] on the returned [`LiveIndex`] stays
/// `Pending`→`Running`→`Completed`; this struct carries only the store
/// outcome and rebuild latch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SnapshotRestoreProof {
    pub outcome: Result<RestoreOutcome, SnapshotRefusal>,
    pub rebuild_required: bool,
    pub unproven_paths: Vec<String>,
}

fn run_snapshot_store_restore_proof(
    snapshot: &IndexSnapshot,
    project_root: &Path,
    wire_bytes: Option<&[u8]>,
) -> SnapshotRestoreProof {
    run_snapshot_store_restore_proof_with(snapshot, project_root, wire_bytes, |entries| {
        crate::live_index::store::ordered_parallel_map(entries, |(path, file)| {
            let abs_path = project_root.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
            if std::fs::read(abs_path)
                .is_ok_and(|bytes| crate::hash::digest_hex(&bytes) == file.content_hash)
            {
                RestoreFileProof::Matches
            } else {
                RestoreFileProof::Differs
            }
        })
    })
    .0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RestoreFileProof {
    Matches,
    Differs,
    Refused,
}

fn run_snapshot_store_restore_proof_with(
    snapshot: &IndexSnapshot,
    project_root: &Path,
    wire_bytes: Option<&[u8]>,
    prove_files: impl Fn(&[(&str, &IndexedFileSnapshot)]) -> Vec<RestoreFileProof>,
) -> (SnapshotRestoreProof, bool) {
    let owned_wire_bytes;
    let wire_bytes = match wire_bytes {
        Some(bytes) => Some(bytes),
        None => {
            owned_wire_bytes = resolve_snapshot_restore_wire(project_root);
            owned_wire_bytes.as_deref()
        }
    };

    if let Err(error) = verify_snapshot_source_identity(snapshot, project_root) {
        warn!(
            detail = %error,
            "snapshot restore proof refused: source identity or indexed content integrity mismatch"
        );
        if let Some(wire_bytes) = wire_bytes {
            try_quarantine_snapshot_restore_wire(
                project_root,
                wire_bytes,
                "snapshot-store-integrity",
                error.to_string(),
            );
        }
        let unproven = snapshot.files.len();
        return (
            SnapshotRestoreProof {
                outcome: Ok(RestoreOutcome::SeedRejected { unproven }),
                rebuild_required: unproven > 0,
                unproven_paths: snapshot.files.keys().cloned().collect(),
            },
            false,
        );
    }

    let declared_len = snapshot_restore_wire_declared_len(wire_bytes);
    let (seed, source_to_path) = build_snapshot_seed_from_index(snapshot, declared_len);
    let limit = snapshot_restore_decode_capacity(snapshot, declared_len);
    let files = &snapshot.files;
    let proofs = std::cell::OnceCell::new();
    let prove_all = || -> HashMap<&str, RestoreFileProof> {
        let phase = Instant::now();
        let mut entries: Vec<(&str, &IndexedFileSnapshot)> = files
            .iter()
            .map(|(path, file)| (path.as_str(), file))
            .collect();
        entries.sort_unstable_by_key(|(path, _)| *path);
        let proven = entries
            .iter()
            .map(|(path, _)| *path)
            .zip(prove_files(&entries))
            .collect();
        info!(
            "warm restore: {} source files read and hashed in {:?}",
            entries.len(),
            phase.elapsed()
        );
        proven
    };
    let read_refused = std::cell::Cell::new(false);
    let rejected_paths = std::cell::RefCell::new(Vec::new());
    let mut store = SnapshotStore::new();
    let outcome = store.restore(
        seed,
        limit,
        |entry| *entry,
        |source, stamp| {
            let Some(path) = source_to_path.get(&source) else {
                return false;
            };
            let Some(file) = files.get(path.as_str()) else {
                return false;
            };
            let proven = snapshot_entry_stamp(&file.content_hash) == stamp
                && match proofs.get_or_init(&prove_all).get(path.as_str()) {
                    Some(RestoreFileProof::Matches) => true,
                    Some(RestoreFileProof::Refused) => {
                        read_refused.set(true);
                        false
                    }
                    Some(RestoreFileProof::Differs) | None => false,
                };
            if !proven {
                rejected_paths.borrow_mut().push(path.clone());
            }
            proven
        },
    );
    let rebuild_required = store.rebuild_required() || outcome.is_err();
    let unproven_paths = match &outcome {
        Ok(RestoreOutcome::Promoted { .. }) => Vec::new(),
        Ok(RestoreOutcome::SeedRejected { unproven })
            if *unproven == rejected_paths.borrow().len() =>
        {
            rejected_paths.into_inner()
        }
        _ => files.keys().cloned().collect(),
    };
    for line in store.diagnostics() {
        info!("snapshot restore proof: {line}");
    }
    if let Ok(RestoreOutcome::Quarantined { id }) = &outcome {
        warn!(
            quarantine_id = id,
            "snapshot restore proof quarantined seed integrity failure"
        );
        if let Some(wire_bytes) = wire_bytes {
            try_quarantine_snapshot_restore_wire(
                project_root,
                wire_bytes,
                "snapshot-store-digest-mismatch",
                format!("SnapshotStore quarantine id {id}"),
            );
        }
    } else if rebuild_required {
        warn!(
            outcome = ?outcome,
            promoted_sources = store.current().len(),
            unproven = unproven_paths.len(),
            "snapshot restore proof found rows that do not match disk; background verify re-reads them"
        );
    }
    (
        SnapshotRestoreProof {
            outcome,
            rebuild_required,
            unproven_paths,
        },
        read_refused.get(),
    )
}

#[cfg(any(feature = "server", feature = "embed"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BoundRestoreRefusal {
    SourceMoved,
    SourceReadRefused,
}

/// Read one restore candidate whose snapshot-time size is `expected_len`.
/// `None` means absent or resized: either way the bytes cannot match, so the
/// proof treats it as changed content. Only a genuine read failure (link,
/// special file, escape, I/O error) refuses.
#[cfg(any(feature = "server", feature = "embed"))]
fn read_restore_candidate(
    lease: &crate::index_lifecycle::physical_root::PhysicalRootLease,
    relative: &Path,
    expected_len: usize,
) -> Result<Option<Vec<u8>>, crate::index_lifecycle::physical_root::RootRefusal> {
    use crate::index_lifecycle::physical_root::{RootRefusal, open_regular_beneath};
    use std::io::Read;

    let Some((file, path)) = open_regular_beneath(lease, relative)? else {
        return Ok(None);
    };
    let unreadable = |error: std::io::Error| RootRefusal::Unreadable {
        path: path.clone(),
        message: error.to_string(),
    };
    if file.metadata().map_err(unreadable)?.len() != expected_len as u64 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take((expected_len as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    Ok((bytes.len() == expected_len).then_some(bytes))
}

#[cfg(any(feature = "server", feature = "embed"))]
const RESTORE_DIRECTORY_GROUP_LIMIT: usize = 32;

#[cfg(any(feature = "server", feature = "embed"))]
fn restore_parent_and_leaf(path: &Path) -> Option<(&Path, &std::ffi::OsStr)> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())?;
    let leaf = path.file_name()?;
    path.components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
        .then_some((parent, leaf))
}

#[cfg(any(feature = "server", feature = "embed"))]
fn restore_directory_groups<'a, T>(
    items: &'a [T],
    relative: impl Fn(&'a T) -> &'a Path,
) -> Vec<(Option<&'a Path>, std::ops::Range<usize>)> {
    let mut groups: Vec<(Option<&Path>, std::ops::Range<usize>)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let parent = restore_parent_and_leaf(relative(item)).map(|(parent, _)| parent);
        match groups.last_mut() {
            Some((last, range))
                if parent.is_some()
                    && *last == parent
                    && range.len() < RESTORE_DIRECTORY_GROUP_LIMIT =>
            {
                range.end = index + 1;
            }
            _ => groups.push((parent, index..index + 1)),
        }
    }
    groups
}

#[cfg(any(feature = "server", feature = "embed"))]
fn ordered_parallel_map_by_directory<T, R>(
    lease: &crate::index_lifecycle::physical_root::PhysicalRootLease,
    items: &[T],
    relative: impl Fn(&T) -> &Path + Sync + Send,
    work: impl Fn(&crate::index_lifecycle::physical_root::PhysicalRootLease, &Path, &T) -> R
    + Sync
    + Send,
) -> Vec<R>
where
    T: Sync,
    R: Send,
{
    let groups = restore_directory_groups(items, &relative);
    crate::live_index::store::ordered_parallel_map(&groups, |(parent, range)| {
        let group = &items[range.clone()];
        match parent.and_then(|parent| lease.child_directory(parent, false).ok()) {
            Some(child) => group
                .iter()
                .map(|item| {
                    let path = relative(item);
                    match restore_parent_and_leaf(path) {
                        Some((_, leaf)) => work(&child, Path::new(leaf), item),
                        None => work(lease, path, item),
                    }
                })
                .collect::<Vec<_>>(),
            None => group
                .iter()
                .map(|item| work(lease, relative(item), item))
                .collect(),
        }
    })
    .into_iter()
    .flatten()
    .collect()
}

/// Prove snapshot entries against the source directory originally admitted by
/// the embedded runtime. A path with the same spelling and bytes is not proof
/// when its physical directory has changed.
#[cfg(any(feature = "server", feature = "embed"))]
fn run_snapshot_store_restore_proof_bound(
    snapshot: &IndexSnapshot,
    project_root: &Path,
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
) -> Result<SnapshotRestoreProof, BoundRestoreRefusal> {
    authority
        .verify_physical_root_anchor()
        .map_err(|_| BoundRestoreRefusal::SourceMoved)?;
    let (proof, read_refused) =
        run_snapshot_store_restore_proof_with(snapshot, project_root, None, |entries| {
            entries
                .chunks(SOURCE_ANCHOR_READ_BATCH)
                .flat_map(|chunk| {
                    authority
                        .with_source_anchor_read(|lease| {
                            Ok(ordered_parallel_map_by_directory(
                                lease,
                                chunk,
                                |(path, _)| Path::new(path),
                                |lease, relative, (_, file)| match read_restore_candidate(
                                    lease,
                                    relative,
                                    file.content.len(),
                                ) {
                                    Ok(Some(bytes))
                                        if crate::hash::digest_hex(&bytes) == file.content_hash =>
                                    {
                                        RestoreFileProof::Matches
                                    }
                                    Ok(_) => RestoreFileProof::Differs,
                                    Err(_) => RestoreFileProof::Refused,
                                },
                            ))
                        })
                        .unwrap_or_else(|_| vec![RestoreFileProof::Refused; chunk.len()])
                })
                .collect()
        });
    authority
        .verify_physical_root_anchor()
        .map_err(|_| BoundRestoreRefusal::SourceMoved)?;
    if read_refused {
        return Err(BoundRestoreRefusal::SourceReadRefused);
    }
    Ok(proof)
}

#[cfg(test)]
pub(crate) fn snapshot_store_restore_proof_for_test(
    snapshot: &IndexSnapshot,
    project_root: &Path,
    wire_bytes: Option<&[u8]>,
) -> SnapshotRestoreProof {
    run_snapshot_store_restore_proof(snapshot, project_root, wire_bytes)
}

/// Rehydrate a `LiveIndex` from a persisted snapshot.
///
/// `project_root` is the filesystem root the snapshot was taken from; it is
/// recorded as the index's normalized `indexed_root` so a later project switch
/// triggers a root-mismatch reload (see `SymForgeServer::ensure_local_index`).
/// The snapshot wire format itself does not carry the root, so the caller
/// supplies it — the same root passed to [`load_snapshot`].
pub fn snapshot_to_live_index(snapshot: IndexSnapshot, project_root: &Path) -> LiveIndex {
    snapshot_to_live_index_with_code_signals(snapshot, project_root).0
}

pub fn snapshot_to_live_index_with_code_signals(
    snapshot: IndexSnapshot,
    project_root: &Path,
) -> (LiveIndex, CodeSignalsSnapshot) {
    let proof = run_snapshot_store_restore_proof(&snapshot, project_root, None);
    hydrate_snapshot_with_proof(snapshot, project_root, proof)
}

#[cfg(any(feature = "server", feature = "embed"))]
pub(crate) fn snapshot_to_live_index_with_code_signals_bound(
    snapshot: IndexSnapshot,
    project_root: &Path,
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
) -> Result<(LiveIndex, CodeSignalsSnapshot), BoundRestoreRefusal> {
    let proof = run_snapshot_store_restore_proof_bound(&snapshot, project_root, authority)?;
    let restored = hydrate_snapshot_with_proof(snapshot, project_root, proof);
    authority
        .verify_physical_root_anchor()
        .map_err(|_| BoundRestoreRefusal::SourceMoved)?;
    Ok(restored)
}

fn hydrate_snapshot_with_proof(
    snapshot: IndexSnapshot,
    project_root: &Path,
    proof: SnapshotRestoreProof,
) -> (LiveIndex, CodeSignalsSnapshot) {
    if proof.rebuild_required {
        debug_assert!(
            matches!(
                proof.outcome,
                Ok(RestoreOutcome::SeedRejected { .. })
                    | Ok(RestoreOutcome::Quarantined { .. })
                    | Err(_)
            ),
            "rebuild_required must accompany a rejected, quarantined, or refused restore"
        );
    } else if let Ok(RestoreOutcome::Promoted { sources }) = &proof.outcome {
        debug_assert!(
            sources > &0 || snapshot.files.is_empty(),
            "Promoted restore must prove every entry via SnapshotStore"
        );
    }

    let IndexSnapshot {
        files: snapshot_files,
        manifest,
        code_signals,
        trigrams,
        callable_values,
        ..
    } = snapshot;
    let restore_unproven_paths = proof.unproven_paths;
    let manifest_entries = manifest.entries;
    let mut files: HashMap<String, Arc<IndexedFile>> = HashMap::with_capacity(snapshot_files.len());

    // Warm-restore phase timings. Spec 026 made snapshot restore the COMMON
    // start path, but every derived index below is still rebuilt from scratch
    // on it, and none of it was logged — so a warm start's ~1.1s (2.90s to
    // index-ready minus 1.80s publication) was entirely unattributed. Name each
    // phase, exactly as #488 did for the cold path and #521 for serve runtime
    // construction, so the next decision targets a measurement.
    let phase = Instant::now();
    for (path, snap_file) in snapshot_files {
        let (content, secrets) = if snap_file.masks.is_empty() {
            (snap_file.content, None)
        } else {
            (
                crate::knowledge::masking::apply_masks(&snap_file.content, &snap_file.masks),
                Some(Box::new(crate::live_index::store::FileSecrets {
                    unmasked: snap_file.content.into_boxed_slice(),
                    masks: snap_file.masks.into_boxed_slice(),
                })),
            )
        };
        let indexed_file = IndexedFile {
            relative_path: snap_file.relative_path,
            language: snap_file.language,
            classification: snap_file.classification,
            content,
            symbols: snap_file.symbols,
            parse_status: snap_file.parse_status,
            parse_diagnostic: snap_file.parse_diagnostic,
            byte_len: snap_file.byte_len,
            content_hash: snap_file.content_hash,
            references: snap_file.references,
            alias_map: snap_file.alias_map,
            mtime_secs: snap_file.mtime_secs,
            secrets,
        };
        files.insert(path, Arc::new(indexed_file));
    }

    tracing::info!(
        "warm restore: file map rebuilt ({} files) in {:?}",
        files.len(),
        phase.elapsed()
    );

    let phase = Instant::now();
    let trigram_index = match super::trigram::TrigramIndex::from_persisted(trigrams) {
        Some(index) if index.covers_files(&files) => {
            tracing::info!(
                "warm restore: trigram index loaded from snapshot ({} postings) in {:?}",
                index.posting_count(),
                phase.elapsed()
            );
            index
        }
        _ => {
            tracing::warn!(
                "warm restore: persisted trigram index unusable; rebuilding from restored files"
            );
            let index = super::trigram::TrigramIndex::build_from_files(&files);
            tracing::info!("warm restore: trigram index built in {:?}", phase.elapsed());
            index
        }
    };

    let mut index = LiveIndex {
        files,
        loaded_at: Instant::now(),
        loaded_at_system: SystemTime::now(),
        load_duration: Duration::ZERO,
        cb_state: CircuitBreakerState::new(0.20),
        is_empty: false,
        load_source: IndexLoadSource::SnapshotRestore,
        snapshot_verify_state: SnapshotVerifyState::Pending,
        reverse_index: HashMap::new(),
        callable_values: Default::default(),
        files_by_basename: HashMap::new(),
        files_by_dir_component: HashMap::new(),
        trigram_index,
        gitignore: crate::discovery::load_ignore_matcher(project_root),
        manifest_entries,
        coupling_store: None,
        local_empty_reason: Arc::new(parking_lot::RwLock::new(None)),
        // A snapshot-restored index serves a real project; record its root so a
        // project switch invalidates it the same way a freshly loaded one does.
        indexed_root: Some(normalize_root(project_root)),
        restore_unproven_paths,
    };
    let phase = Instant::now();
    match callable_values.map(|section| section.adopt(&index.files)) {
        Some(Ok(table)) => {
            index.reverse_index = super::store::build_reverse_index_from_files(&index.files);
            let adopted = table.len();
            index.callable_values = table;
            tracing::info!(
                "warm restore: reverse index rebuilt, callable values adopted from snapshot ({adopted} files) in {:?}",
                phase.elapsed()
            );
        }
        rejected => {
            index.rebuild_reverse_index();
            match rejected {
                Some(Err(reason)) => tracing::warn!(
                    "warm restore: {reason}; reverse index and callable values rebuilt from restored files in {:?}",
                    phase.elapsed()
                ),
                _ => tracing::info!(
                    "warm restore: snapshot carries no callable values; reverse index and callable values rebuilt from restored files in {:?}",
                    phase.elapsed()
                ),
            }
        }
    }

    let phase = Instant::now();
    index.rebuild_path_indices();
    tracing::info!(
        "warm restore: path indices rebuilt in {:?}",
        phase.elapsed()
    );
    index.mask_shared_values(None);

    (index, code_signals.into_published())
}

/// Stat-check all files in the index against disk to find changed/deleted/new files.
///
/// Compares `byte_len` and `mtime_secs` stored in the snapshot against current
/// filesystem metadata. Files with differing size or mtime are in `changed`.
/// Files with `ENOENT` go to `deleted`. Files on disk not in the index go to `new_files`.
/// Returns `None` once `stop` reports true; it is polled every
/// [`SNAPSHOT_VERIFY_STOP_EVERY`] files and after new-file discovery.
#[cfg(any(test, not(feature = "embed")))]
#[cfg(any(test, not(any(feature = "server", feature = "embed"))))]
fn stat_check_files_from_view(
    verify_view: &VerifyIndexView,
    snapshot_mtimes: &HashMap<String, u64>,
    root: &Path,
    stop: &dyn Fn() -> bool,
) -> Option<StatCheckResult> {
    stat_check_files_from_view_with(
        verify_view,
        snapshot_mtimes,
        stop,
        |paths| {
            crate::live_index::store::ordered_parallel_map(paths, |relative| {
                let absolute = root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
                Ok(std::fs::metadata(absolute).ok().map(|metadata| {
                    let mtime = metadata
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map(|duration| duration.as_secs())
                        .unwrap_or(0);
                    (metadata.len(), mtime)
                }))
            })
        },
        || {
            let discovered = crate::discovery::discover_files(root);
            #[cfg(test)]
            let discovered = match test_discovery_failure_root().lock().as_deref() {
                Some(failing) if failing == root => Err(anyhow::anyhow!(
                    "injected discovery failure under {}",
                    root.display()
                )),
                _ => discovered,
            };
            discovered
                .map(|files| DiscoveredSource {
                    files: files.into_iter().map(|file| file.relative_path).collect(),
                    observed: HashMap::new(),
                    discovery_error: None,
                })
                .map_err(|error| AnchoredDiscoveryError::Failed(error.to_string()))
        },
    )
}

#[derive(Default)]
struct DiscoveredSource {
    files: Vec<String>,
    observed: HashMap<String, (u64, u64)>,
    discovery_error: Option<String>,
}

#[derive(Debug)]
enum AnchoredDiscoveryError {
    #[cfg(any(feature = "server", feature = "embed"))]
    Cancelled,
    Failed(String),
}

impl From<String> for AnchoredDiscoveryError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

fn stat_check_files_from_view_with(
    verify_view: &VerifyIndexView,
    snapshot_mtimes: &HashMap<String, u64>,
    stop: &dyn Fn() -> bool,
    mut observe: impl FnMut(&[&str]) -> Vec<Result<Option<(u64, u64)>, String>>,
    mut discover: impl FnMut() -> Result<DiscoveredSource, AnchoredDiscoveryError>,
) -> Option<StatCheckResult> {
    let known_paths: std::collections::HashSet<&str> = verify_view
        .files
        .iter()
        .map(|file| file.relative_path.as_str())
        .chain(
            verify_view
                .terminal_catalog_paths
                .iter()
                .map(|(path, _)| path.as_str()),
        )
        .collect();

    let phase = Instant::now();
    let discovered = discover();
    info!(
        "snapshot verify: new-file discovery finished in {:?}",
        phase.elapsed()
    );
    let (discovered_files, walk_observed, discovery_failure) = match discovered {
        Ok(DiscoveredSource {
            files,
            observed,
            discovery_error,
        }) => (files, observed, discovery_error),
        #[cfg(any(feature = "server", feature = "embed"))]
        Err(AnchoredDiscoveryError::Cancelled) => return None,
        Err(AnchoredDiscoveryError::Failed(e)) => {
            warn!("stat_check_files: discover_files failed: {e}");
            (Vec::new(), HashMap::new(), Some(e))
        }
    };

    let mut changed = Vec::new();
    let mut deleted = Vec::new();
    let mut observation_error = None;
    let mut observed_individually = 0usize;

    let rows: Vec<(&str, u64, Option<u64>, bool)> = verify_view
        .files
        .iter()
        .map(|file| {
            let stored_mtime = snapshot_mtimes
                .get(&file.relative_path)
                .copied()
                .unwrap_or(0);
            (
                file.relative_path.as_str(),
                file.byte_len,
                Some(stored_mtime),
                file.restore_unproven,
            )
        })
        .chain(
            verify_view
                .terminal_catalog_paths
                .iter()
                .map(|(path, size)| (path.as_str(), *size, None, false)),
        )
        .collect();

    let phase = Instant::now();
    for chunk in rows.chunks(SNAPSHOT_VERIFY_STOP_EVERY) {
        if stop() {
            return None;
        }
        let from_walk: Vec<Option<(u64, u64)>> = chunk
            .iter()
            .map(|(path, ..)| walk_observed.get(*path).copied())
            .collect();
        let pending: Vec<&str> = chunk
            .iter()
            .zip(&from_walk)
            .filter(|(_, walked)| walked.is_none())
            .map(|((path, ..), _)| *path)
            .collect();
        observed_individually += pending.len();
        let mut fetched = if pending.is_empty() {
            Vec::new()
        } else {
            observe(&pending)
        }
        .into_iter();
        for (&(path, size, stored_mtime, restore_unproven), walked) in chunk.iter().zip(from_walk) {
            let Some(observed) = walked
                .map(|metadata| Ok(Some(metadata)))
                .or_else(|| fetched.next())
            else {
                break;
            };
            match observed {
                Ok(Some((on_disk_size, on_disk_mtime))) => {
                    if restore_unproven
                        || on_disk_size != size
                        || stored_mtime.is_some_and(|stored| stored != on_disk_mtime)
                    {
                        changed.push(path.to_string());
                    }
                }
                Ok(None) => {
                    deleted.push(path.to_string());
                }
                Err(error) => {
                    changed.push(path.to_string());
                    observation_error.get_or_insert(error);
                }
            }
        }
    }
    info!(
        "snapshot verify: stat pass checked {} files and catalog-only entries in {:?} ({} observed individually, {} taken from the discovery walk)",
        rows.len(),
        phase.elapsed(),
        observed_individually,
        rows.len() - observed_individually
    );

    let new_files = discovered_files
        .into_iter()
        .filter(|path| !known_paths.contains(path.as_str()))
        .collect();

    if stop() {
        return None;
    }
    Some(StatCheckResult {
        changed,
        deleted,
        new_files,
        discovery_error: discovery_failure.or(observation_error),
    })
}

#[cfg(any(feature = "server", feature = "embed"))]
fn discover_files_from_source_anchor(
    root: &Path,
    index: &crate::live_index::store::SharedIndex,
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
    stop: &dyn Fn() -> bool,
) -> Result<DiscoveredSource, AnchoredDiscoveryError> {
    #[cfg(test)]
    if test_discovery_failure_root().lock().as_deref() == Some(root) {
        return Err(format!("injected discovery failure under {}", root.display()).into());
    }

    let limits = crate::discovery::DiscoveryLimits::from_env();
    let max_entries = usize::try_from(limits.max_files)
        .unwrap_or(usize::MAX)
        .min(200_000);
    discover_files_from_source_anchor_within(root, index, authority, stop, max_entries)
}

#[cfg(any(feature = "server", feature = "embed"))]
fn discover_files_from_source_anchor_within(
    root: &Path,
    index: &crate::live_index::store::SharedIndex,
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
    stop: &dyn Fn() -> bool,
    max_entries: usize,
) -> Result<DiscoveredSource, AnchoredDiscoveryError> {
    use crate::index_lifecycle::physical_root::{AnchoredEntryKind, list_directory_beneath};

    let exclusions = index.source_exclusions();
    let unlisted = || "the admitted source directory could not be listed".to_string();
    let ancestors = crate::discovery::IgnoreContext::ancestors(root)
        .map_err(|_| "ancestor ignore rules could not be compiled".to_string())?;
    let mut level = vec![(PathBuf::from("."), ancestors)];
    let mut files = Vec::new();
    let mut observed = HashMap::new();
    let mut discovery_error = None;
    let mut visited = 0usize;
    while !level.is_empty() {
        let mut next_level = Vec::new();
        for batch in level.chunks(SOURCE_ANCHOR_READ_BATCH) {
            if stop() {
                return Err(AnchoredDiscoveryError::Cancelled);
            }
            let listed = std::sync::atomic::AtomicUsize::new(visited);
            let list =
                |lease: &crate::index_lifecycle::physical_root::PhysicalRootLease,
                 directory: &(PathBuf, Arc<crate::discovery::IgnoreContext>)| {
                    #[cfg(test)]
                    test_anchor_listings().fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    list_directory_beneath(lease, &directory.0, max_entries)
                };
            let listings = authority
                .with_source_anchor_read(|lease| {
                    Ok(crate::live_index::store::ordered_parallel_map(
                        batch,
                        |directory| {
                            if listed.load(std::sync::atomic::Ordering::Relaxed) > max_entries {
                                return None;
                            }
                            let listing = list(lease, directory);
                            if let Ok(Some(entries)) = &listing {
                                listed
                                    .fetch_add(entries.len(), std::sync::atomic::Ordering::Relaxed);
                            }
                            Some(listing)
                        },
                    ))
                })
                .map_err(|_| unlisted())?;
            for (directory, listing) in batch.iter().zip(listings) {
                let listing = match listing {
                    Some(listing) => listing.map_err(|_| unlisted()),
                    None => authority
                        .with_source_anchor_read(|lease| list(lease, directory))
                        .map_err(|_| unlisted()),
                };
                let entries =
                    listing?.ok_or_else(|| "an admitted source directory vanished".to_string())?;
                visited = visited.saturating_add(entries.len());
                if visited > max_entries {
                    return Err("admitted source discovery exceeds its file bound"
                        .to_string()
                        .into());
                }
                let listed_rule = |name: &str| {
                    entries
                        .iter()
                        .any(|entry| entry.relative.file_name().is_some_and(|file| file == name))
                };
                let has_dotignore = listed_rule(".ignore");
                let has_gitignore = listed_rule(".gitignore");
                let has_git = entries.iter().any(|entry| {
                    entry
                        .relative
                        .file_name()
                        .is_some_and(|name| name == ".git")
                });
                let context = match anchored_ignore_child(
                    root,
                    &directory.0,
                    Arc::clone(&directory.1),
                    authority,
                    Some((has_dotignore, has_gitignore, has_git)),
                ) {
                    Ok(context) => context,
                    Err(_) => {
                        discovery_error.get_or_insert_with(|| {
                            "an admitted ignore directory could not be observed".to_string()
                        });
                        continue;
                    }
                };
                if !context.is_complete() {
                    discovery_error.get_or_insert_with(|| {
                        "some applicable ignore rules are incomplete".to_string()
                    });
                }
                for entry in entries {
                    if crate::discovery::path_is_hard_scope_excluded(&entry.relative)
                        || exclusions.excludes_relative(&entry.relative)
                    {
                        continue;
                    }
                    let relative = entry
                        .relative
                        .to_str()
                        .ok_or_else(|| "source path encoding is unsupported".to_string())?
                        .replace('\\', "/");
                    if crate::discovery::is_under_repo_root_build_dir(&relative, None) {
                        continue;
                    }
                    if context.is_ignored(
                        &root.join(&entry.relative),
                        matches!(entry.kind, AnchoredEntryKind::Directory),
                    ) {
                        continue;
                    }
                    match entry.kind {
                        AnchoredEntryKind::Directory => {
                            next_level.push((entry.relative, context.clone()))
                        }
                        AnchoredEntryKind::Regular => {
                            if let Some(modified_secs) = entry.modified_secs {
                                observed.insert(relative.clone(), (entry.len, modified_secs));
                            }
                            files.push(relative);
                        }
                        AnchoredEntryKind::Link | AnchoredEntryKind::Other => {}
                    }
                }
            }
        }
        level = next_level;
    }
    files.sort();
    files.dedup();
    Ok(DiscoveredSource {
        files,
        observed,
        discovery_error,
    })
}

#[cfg(any(feature = "server", feature = "embed"))]
fn read_dismissals_from_source_anchor(
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
) -> Result<crate::knowledge::secret_dismissals::HeldDismissals, String> {
    use crate::knowledge::secret_dismissals as dismissals;
    let bytes = authority
        .with_source_anchor_read(|lease| {
            crate::index_lifecycle::physical_root::read_regular_beneath(
                lease,
                Path::new(".symforge/secret-dismissals.json"),
                dismissals::DISMISSAL_STORE_MAX_BYTES as usize,
            )
        })
        .map_err(|_| "the admitted dismissal store could not be read".to_string())?;
    let Some(bytes) = bytes else {
        return Ok(dismissals::HeldDismissals::default());
    };
    let records = dismissals::parse_dismissals_bytes(&bytes)
        .map_err(|_| "the admitted dismissal store could not be parsed".to_string())?;
    let held = dismissals::HeldDismissals {
        digest: crate::hash::digest_hex(&bytes),
        paths: records
            .iter()
            .map(|record| record.path.replace('\\', "/"))
            .collect(),
    };
    Ok(held)
}

#[cfg(any(feature = "server", feature = "embed"))]
pub(crate) fn prepare_snapshot_verify_from_source_anchor(
    relative: &str,
    root: &Path,
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
    base: Option<&std::sync::Arc<crate::live_index::store::IndexedFile>>,
) -> Option<crate::live_index::store::SnapshotVerifiedFile> {
    use crate::domain::ScoutDecision;
    let path = Path::new(relative);
    if !authority
        .with_source_anchor_read(|lease| {
            crate::index_lifecycle::physical_root::exact_spelling_beneath(lease, path)
        })
        .ok()?
    {
        return None;
    }
    let (metadata, prefix) = authority
        .with_source_anchor_read(|lease| {
            crate::index_lifecycle::physical_root::probe_regular_beneath(lease, path, 1_048_576)
        })
        .ok()??;
    let absolute = root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    let scouted = crate::discovery::scout_single_path_with_io(
        relative,
        &absolute,
        |_| Ok(metadata.clone()),
        |_, limit| Ok(prefix.iter().take(limit).copied().collect()),
    )
    .ok()?;
    let bytes = if matches!(scouted.decision, ScoutDecision::Ingest { .. }) {
        let observation = authority
            .with_source_anchor_read(|lease| {
                crate::index_lifecycle::physical_root::observe_regular_beneath(
                    lease,
                    path,
                    Some(100 * 1024 * 1024),
                )
            })
            .ok()??;
        if observation.len != scouted.stamp.size
            || observation.metadata.modified().ok() != scouted.stamp.modified_hint
        {
            return None;
        }
        observation.bytes
    } else {
        None
    };
    crate::live_index::single_file::prepare_snapshot_verify_from_observation(
        relative,
        scouted,
        bytes,
        base,
        Some(root),
        |targets, bytes| crate::knowledge::classify_stable_content(relative, targets, bytes),
    )
}

#[cfg(any(feature = "server", feature = "embed"))]
fn publish_snapshot_verify_from_source_anchor(
    index: &crate::live_index::store::SharedIndex,
    root: &Path,
    expected_gen: u64,
    removals: &[(String, PathBuf)],
    files: Vec<crate::live_index::store::SnapshotVerifiedFile>,
    completion: Option<crate::live_index::store::SnapshotVerifyCompletion>,
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
) -> Option<crate::live_index::store::SnapshotVerifyBatchReceipt> {
    authority.verify_physical_root_anchor().ok()?;
    let receipt = index.publish_snapshot_verify_with_observation(
        expected_gen,
        removals,
        files,
        completion,
        |relative, _| {
            if verify_path_excluded(index, relative) {
                return true;
            }
            let absent = authority
                .with_source_anchor_read(|lease| {
                    let path = Path::new(relative);
                    if crate::index_lifecycle::physical_root::exact_spelling_beneath(lease, path)? {
                        crate::index_lifecycle::physical_root::open_regular_beneath(lease, path)
                            .map(|opened| opened.is_none())
                    } else {
                        Ok(true)
                    }
                })
                .unwrap_or(false);
            absent || path_ignored_from_source_anchor(root, relative, authority).unwrap_or(false)
        },
        |relative, scouted| {
            if verify_path_excluded(index, relative)
                || !matches!(
                    path_ignored_from_source_anchor(root, relative, authority),
                    Ok(false)
                )
            {
                return false;
            }
            authority
                .with_source_anchor_read(|lease| {
                    if !crate::index_lifecycle::physical_root::exact_spelling_beneath(
                        lease,
                        Path::new(relative),
                    )? {
                        return Ok(None);
                    }
                    crate::index_lifecycle::physical_root::probe_regular_beneath(
                        lease,
                        Path::new(relative),
                        0,
                    )
                })
                .ok()
                .flatten()
                .is_some_and(|(metadata, _)| {
                    metadata.len() == scouted.stamp.size
                        && metadata.modified().ok() == scouted.stamp.modified_hint
                })
        },
        || authority.verify_physical_root_anchor().is_ok(),
    )?;
    authority.verify_physical_root_anchor().ok()?;
    Some(receipt)
}

/// Test-only fault injection: discovery fails for this project root.
#[cfg(test)]
fn test_discovery_failure_root() -> &'static parking_lot::Mutex<Option<PathBuf>> {
    static ROOT: parking_lot::Mutex<Option<PathBuf>> = parking_lot::Mutex::new(None);
    &ROOT
}

#[cfg(all(test, any(feature = "server", feature = "embed")))]
fn test_anchor_listings() -> &'static std::sync::atomic::AtomicUsize {
    static LISTINGS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    &LISTINGS
}

/// Files a stat pass or spot check handles between two stop checks.
const SNAPSHOT_VERIFY_STOP_EVERY: usize = 1024;

/// Restore-proof files read in parallel under one source-anchor lease.
const SOURCE_ANCHOR_READ_BATCH: usize = 256;

/// Select approximately `sample_pct` of files and check their content hashes.
///
/// Returns the paths whose on-disk content hash differs from the index, and
/// the sampled paths that could not be read at all (neither is verified).
/// Default: 10% (pass 0.10).
#[cfg(any(test, not(feature = "embed")))]
#[cfg(any(test, not(any(feature = "server", feature = "embed"))))]
fn spot_verify_sample_from_view(
    verify_view: &VerifyIndexView,
    root: &Path,
    sample_pct: f64,
    progress: Option<&SnapshotVerifyProgress>,
    stop: &dyn Fn() -> bool,
) -> Option<(Vec<String>, Vec<String>)> {
    spot_verify_sample_from_view_with(verify_view, sample_pct, progress, stop, |paths| {
        crate::live_index::store::ordered_parallel_map(paths, |relative| {
            let absolute = root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
            std::fs::read(absolute)
                .ok()
                .map(|bytes| crate::hash::digest_hex(&bytes))
        })
    })
}

fn spot_verify_sample_from_view_with(
    verify_view: &VerifyIndexView,
    sample_pct: f64,
    progress: Option<&SnapshotVerifyProgress>,
    stop: &dyn Fn() -> bool,
    mut read_digests: impl FnMut(&[&str]) -> Vec<Option<String>>,
) -> Option<(Vec<String>, Vec<String>)> {
    if verify_view.files.is_empty() {
        return Some((Vec::new(), Vec::new()));
    }

    // Deterministic pseudo-random sample: every Nth file
    let total = verify_view.files.len();
    let sample_size = ((total as f64 * sample_pct).ceil() as usize)
        .max(1)
        .min(total);
    let step = total.checked_div(sample_size).unwrap_or(1);
    let step = step.max(1);
    if let Some(progress) = progress {
        progress.start_spot_check(total.div_ceil(step));
    }

    let mut mismatches = Vec::new();
    let mut unreadable = Vec::new();

    let sampled: Vec<&VerifyFileView> = verify_view.files.iter().step_by(step).collect();
    let phase = Instant::now();
    for chunk in sampled.chunks(SNAPSHOT_VERIFY_STOP_EVERY) {
        if stop() {
            return None;
        }
        let paths: Vec<&str> = chunk
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        let digests = read_digests(&paths);
        if let Some(progress) = progress {
            progress.add_processed(chunk.len());
        }
        for (file, digest) in chunk.iter().zip(digests) {
            match digest {
                Some(on_disk_hash) if on_disk_hash == file.content_hash => {}
                Some(_) => mismatches.push(file.relative_path.clone()),
                None => unreadable.push(file.relative_path.clone()),
            }
        }
    }
    info!(
        "snapshot verify: spot check read {} files in {:?}",
        sampled.len(),
        phase.elapsed()
    );

    Some((mismatches, unreadable))
}

// ── FrecencyStore init hook ───────────────────────────────────────────────────

/// Open the per-workspace `FrecencyStore` and apply the graduated HEAD-change
/// reset policy at session startup.
///
/// Startup persistence is gated on the persistent collection policy. With
/// `SYMFORGE_FRECENCY` unset (the default session policy), this is a no-op and
/// the database is never touched at boot.
///
/// With persistent collection enabled:
///
/// 1. Open the SQLite store at `<project_root>/.symforge/frecency.db`,
///    creating the file and parent directory if missing.
/// 2. Look up the stored HEAD SHA from the previous session.
/// 3. Resolve the current HEAD via `git2`. If the project is not a git
///    repository (or git otherwise fails), silently no-op — the feature must
///    not break the tool it hooks into.
/// 4. Compute the commit distance between stored and current HEAD. A transient
///    `Err` here aborts the cycle and preserves the stored HEAD so the next
///    session retries; `Ok(None)` signals "unrelated history / branch change"
///    which the policy correctly maps to a zero reset.
/// 5. Apply the graduated policy via [`crate::live_index::frecency::FrecencyStore::reset_or_halve_on_head_change`],
///    which also persists `current_head` as the new stored HEAD.
///
/// Any error along the happy path is silently dropped: a bad store, a git read
/// failure, or a SQLite transaction failure must never crash the live-index
/// boot path. The next session retries.
///
/// Spec: §"Reset-on-HEAD-change: graduated, not binary" on
/// `[[SymForge Frecency-Weighted File Ranking]]`.
pub fn init_frecency_store(project_root: &Path, project_state: &crate::domain::ProjectStateDir) {
    // Hook registration is unconditional — the hook body resolves collection
    // policy at call time, so a test that flips `SYMFORGE_FRECENCY` after boot
    // still sees edits follow the current policy.
    crate::live_index::frecency::ensure_bump_hook_registered();
    if crate::live_index::frecency::collection_policy_from_env()
        != crate::capability::FrecencyCollectionPolicy::Persistent
    {
        return;
    }
    let db_path = crate::live_index::frecency::frecency_db_path(project_state);
    let _ = run_frecency_init(&db_path, project_root);
}

/// Body of [`init_frecency_store`] with the env-flag check stripped out.
///
/// Split so unit tests can drive the work against a known db path + git repo
/// without process-wide env mutation.
fn run_frecency_init(db_path: &Path, repo_root: &Path) -> Result<(), String> {
    let store =
        crate::live_index::frecency::FrecencyStore::open(db_path).map_err(|e| e.to_string())?;
    store.apply_head_reset_policy(repo_root)
}

// ── Private helpers ───────────────────────────────────────────────────────────

#[derive(Clone)]
pub(crate) struct SnapshotBuildInput {
    files: HashMap<String, Arc<IndexedFile>>,
    manifest_entries: Vec<CatalogEntry>,
    manifest: Option<RepositoryManifest>,
    code_signals: Option<PersistedCodeSignals>,
    trigrams: super::trigram::PersistedTrigramIndex,
    callable_values: super::callable_values::CallableValueIndex,
    periodic_dismissals: Option<crate::knowledge::secret_dismissals::HeldDismissals>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VerifyFileView {
    relative_path: String,
    byte_len: u64,
    content_hash: String,
    restore_unproven: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VerifyIndexView {
    files: Vec<VerifyFileView>,
    /// Paths accounted for by terminal catalog dispositions (metadata-only /
    /// hard-skip). They hold no resident row, but must not be rediscovered as
    /// "new" on every restore.
    terminal_catalog_paths: Vec<(String, u64)>,
}

fn capture_verify_view(index: &LiveIndex) -> VerifyIndexView {
    let restore_unproven: HashSet<&str> = index
        .restore_unproven_paths
        .iter()
        .map(String::as_str)
        .collect();
    let mut files: Vec<VerifyFileView> = index
        .files
        .iter()
        .map(|(path, file)| VerifyFileView {
            relative_path: path.clone(),
            byte_len: file.byte_len,
            content_hash: file.content_hash.clone(),
            restore_unproven: restore_unproven.contains(path.as_str()),
        })
        .collect();
    files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    let mut terminal_catalog_paths: Vec<(String, u64)> = index
        .manifest_entries
        .iter()
        .filter(|entry| {
            matches!(
                entry.disposition,
                FileDisposition::MetadataOnly { .. } | FileDisposition::HardSkip { .. }
            )
        })
        .map(|entry| {
            (
                entry
                    .path
                    .normalized_utf8
                    .as_deref()
                    .unwrap_or(entry.path.public_id.as_str())
                    .to_string(),
                entry.size,
            )
        })
        .collect();
    terminal_catalog_paths.sort();
    terminal_catalog_paths.dedup();
    VerifyIndexView {
        files,
        terminal_catalog_paths,
    }
}

/// Convert captured live-index data to `IndexSnapshot`.
fn build_snapshot(
    snapshot_input: SnapshotBuildInput,
    project_root: &Path,
    project_id: ProjectId,
) -> anyhow::Result<IndexSnapshot> {
    let SnapshotBuildInput {
        files,
        manifest_entries,
        manifest,
        code_signals,
        trigrams,
        callable_values,
        periodic_dismissals,
    } = snapshot_input;
    let mut snap_files = HashMap::with_capacity(files.len());

    for (path, file) in files {
        // Try to get mtime from disk for the snapshot
        let abs_path = project_root.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let mtime_secs = if periodic_dismissals.is_some() {
            file.mtime_secs
        } else {
            std::fs::metadata(&abs_path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0)
        };

        snap_files.insert(
            path.clone(),
            IndexedFileSnapshot {
                relative_path: file.relative_path.clone(),
                language: file.language,
                classification: file.classification,
                content: file.real_bytes().to_vec(),
                symbols: file.symbols.clone(),
                parse_status: file.parse_status.clone(),
                parse_diagnostic: file.parse_diagnostic.clone(),
                byte_len: file.byte_len,
                content_hash: file.content_hash.clone(),
                references: file.references.clone(),
                alias_map: file.alias_map.clone(),
                mtime_secs,
                masks: file.masks().to_vec(),
            },
        );
    }

    let captured_source = capture_repository_source(project_root, &project_id)?;
    let manifest = if let Some(manifest) = manifest {
        if manifest.entries != manifest_entries {
            anyhow::bail!("published manifest entries disagree with the captured live generation");
        }
        if manifest.source != captured_source.source
            || manifest.source_version != captured_source.source_version
        {
            anyhow::bail!(
                "source identity or version advanced while the published generation was checkpointed"
            );
        }
        let rebuilt = RepositoryManifest::new(
            manifest.schema_version,
            manifest.policy_version,
            manifest.secret_policy_version,
            manifest.source.clone(),
            manifest.source_version.clone(),
            manifest.coverage,
            manifest.entries.clone(),
            manifest.issues.clone(),
            manifest.usage,
        )?;
        if rebuilt.digest != manifest.digest {
            anyhow::bail!("published manifest digest failed canonical reconstruction");
        }
        manifest
    } else {
        let coverage = if manifest_entries.iter().any(|entry| {
            matches!(
                entry.disposition,
                FileDisposition::Unreadable { .. }
                    | FileDisposition::UnstableDuringRead
                    | FileDisposition::AbortedCircuitBreaker
            )
        }) {
            CoverageStatus::Degraded
        } else {
            CoverageStatus::Complete
        };
        let usage = ManifestResourceUsage {
            catalog_entries: manifest_entries.len() as u64,
            catalog_metadata_bytes: serde_json::to_vec(&manifest_entries)?.len() as u64,
            admitted_content_bytes: snap_files.values().map(|file| file.byte_len).sum(),
        };
        RepositoryManifest::new(
            1,
            1,
            crate::knowledge::SECRET_POLICY_VERSION,
            captured_source.source.clone(),
            captured_source.source_version.clone(),
            coverage,
            manifest_entries,
            Vec::new(),
            usage,
        )?
    };
    let content_digest = indexed_content_digest(
        snap_files
            .iter()
            .map(|(path, file)| (path.as_str(), file.content.as_slice())),
    )?;
    let source_identity = snapshot_source_identity_from_captured(
        project_id.clone(),
        captured_source,
        manifest.digest.clone(),
        content_digest,
    );

    // Persist the dismissal state the captured verdicts were classified under,
    // never the store as it reads now: a store edited and not yet reconciled
    // must not launder the old verdicts into a snapshot that looks current.
    // ponytail: no held state means no cold load, reload or restore ran for
    // this root in this process (an index assembled by hand); the store as it
    // reads now is the only witness left.
    let held_dismissals = periodic_dismissals.unwrap_or_else(|| {
        crate::knowledge::secret_dismissals::held_dismissals(project_root).unwrap_or_else(|| {
            crate::knowledge::secret_dismissals::observe_dismissals(project_root)
        })
    });

    let code_signals = code_signals.unwrap_or_else(|| PersistedCodeSignals {
        temporal: super::git_temporal::GitTemporalIndex::pending(),
        computed_for_content_generation: 0,
        computed_for_source_version: manifest.source_version.clone(),
        coverage: capture_history_coverage(project_root),
    });

    Ok(IndexSnapshot {
        version: CURRENT_VERSION,
        project_id,
        source_identity,
        files: snap_files,
        manifest,
        code_signals,
        trigrams,
        dismissal_store_digest: held_dismissals.digest,
        dismissal_paths: held_dismissals.paths.into_iter().collect(),
        callable_values: Some(super::callable_values::PersistedCallableValues::capture(
            &callable_values,
        )),
    })
}

/// Files re-read in parallel between two progress updates.
const SNAPSHOT_VERIFY_PREPARE_CHUNK: usize = 256;

/// Re-read content held off-lock before the verify publishes early.
///
/// The verify publishes once: every publication rebuilds the knowledge bridge,
/// authority, and outline of the whole index, which costs minutes on a
/// repository with millions of symbols. Holding the prepared rows until then
/// costs their size, and they become resident anyway once published, so the
/// bound only caps the transient doubling. A restore whose changed set is
/// larger than this publishes once per bound instead of exhausting memory.
const SNAPSHOT_VERIFY_PUBLISH_BYTES: usize = 256 * 1024 * 1024;

/// Background task: verify a loaded index against disk and re-parse stale files.
///
/// Run after `snapshot_to_live_index` to bring the index to current disk state.
/// The pass has no await point, so it runs on the blocking pool rather than
/// pinning a tokio worker for its whole duration. When it returns, the
/// snapshot verify state is resolved to `Completed`, or to `Failed` if the
/// pass died, unless the project was retargeted meanwhile, in which case the
/// replacement owns that state.
pub async fn background_verify(
    index: crate::live_index::store::SharedIndex,
    root: std::path::PathBuf,
    snapshot_mtimes: HashMap<String, u64>,
    observer: crate::live_index::index_lifecycle::observer::ObserverId,
) {
    background_verify_cancellable(index, root, snapshot_mtimes, observer, || false).await;
}

/// [`background_verify`] for an owner that can retire the index under it.
/// `cancelled` is polled between batches and before the publication; once it
/// reports true the pass returns without publishing anything more.
pub(crate) async fn background_verify_cancellable<C>(
    index: crate::live_index::store::SharedIndex,
    root: std::path::PathBuf,
    snapshot_mtimes: HashMap<String, u64>,
    observer: crate::live_index::index_lifecycle::observer::ObserverId,
    cancelled: C,
) where
    C: Fn() -> bool + Send + 'static,
{
    background_verify_with_hook(index, root, snapshot_mtimes, observer, || {}, cancelled).await;
}

/// Verify a restored index against the source authority retained at admission.
/// The caller must not reacquire authority by root spelling after loading.
#[cfg(feature = "server")]
pub(crate) async fn background_verify_cancellable_bound<C>(
    index: crate::live_index::store::SharedIndex,
    root: std::path::PathBuf,
    snapshot_mtimes: HashMap<String, u64>,
    authority: std::sync::Arc<crate::index_lifecycle::activation::ProjectSourceAuthority>,
    cancelled: C,
) where
    C: Fn() -> bool + Send + 'static,
{
    let observer = authority.active_observer();
    background_verify_with_hook_authority(
        index,
        root,
        snapshot_mtimes,
        authority,
        observer,
        || {},
        cancelled,
    )
    .await;
}

/// Synchronous test harness for restore paths that skip tokio's
/// `Handle::try_current()` spawn (unit tests, `bootstrap_project_index` callers).
#[cfg(test)]
pub(crate) fn block_on_background_verify_for_test(
    index: crate::live_index::store::SharedIndex,
    root: &Path,
    snapshot_mtimes: HashMap<String, u64>,
) {
    let observer = crate::live_index::index_lifecycle::activation::project_source_authority(root)
        .active_observer();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("background_verify test runtime")
        .block_on(background_verify(
            index,
            root.to_path_buf(),
            snapshot_mtimes,
            observer,
        ));
}

async fn background_verify_with_hook<F, C>(
    index: crate::live_index::store::SharedIndex,
    root: std::path::PathBuf,
    snapshot_mtimes: HashMap<String, u64>,
    observer: crate::live_index::index_lifecycle::observer::ObserverId,
    after_running: F,
    cancelled: C,
) where
    F: FnOnce() + Send + 'static,
    C: Fn() -> bool + Send + 'static,
{
    let authority = crate::live_index::index_lifecycle::activation::project_source_authority(&root);
    background_verify_with_hook_authority(
        index,
        root,
        snapshot_mtimes,
        authority,
        observer,
        after_running,
        cancelled,
    )
    .await;
}

async fn background_verify_with_hook_authority<F, C>(
    index: crate::live_index::store::SharedIndex,
    root: std::path::PathBuf,
    snapshot_mtimes: HashMap<String, u64>,
    authority: std::sync::Arc<crate::index_lifecycle::activation::ProjectSourceAuthority>,
    observer: crate::live_index::index_lifecycle::observer::ObserverId,
    after_running: F,
    cancelled: C,
) where
    F: FnOnce() + Send + 'static,
    C: Fn() -> bool + Send + 'static,
{
    let expected_gen = index.current_project_generation();
    let task_index = index.clone();
    let joined = tokio::task::spawn_blocking(move || {
        run_background_verify(
            &task_index,
            &root,
            &snapshot_mtimes,
            &authority,
            observer,
            expected_gen,
            after_running,
            cancelled,
        );
    })
    .await;
    if let Err(error) = joined {
        // A pass that died proved nothing. `Failed` keeps the restored rows
        // hidden and the index degraded until a rebuild, rather than leave it
        // `Running` with no one left to finish it, or `Completed`, which would
        // serve every unverified row.
        tracing::error!(%error, "snapshot verify task failed; every restored row is unverified");
        let unverified: Vec<String> = index.read().files.keys().cloned().collect();
        let report = SnapshotVerifyReport::from_mismatched_paths(unverified)
            .with_reason("the snapshot verify task failed before it finished".to_string());
        if !index.mark_snapshot_verify_failed_at_generation(expected_gen, report) {
            warn!("snapshot verify task failed after the project was retargeted");
        }
    }
}

#[cfg(any(feature = "server", feature = "embed"))]
pub(crate) fn background_verify_bound<C>(
    index: &crate::live_index::store::SharedIndex,
    root: &Path,
    snapshot_mtimes: &HashMap<String, u64>,
    authority: &std::sync::Arc<crate::index_lifecycle::activation::ProjectSourceAuthority>,
    cancelled: C,
) where
    C: Fn() -> bool,
{
    let observer = authority.active_observer();
    let expected_gen = index.current_project_generation();
    run_background_verify(
        index,
        root,
        snapshot_mtimes,
        authority,
        observer,
        expected_gen,
        || {},
        cancelled,
    );
}

/// Re-verify one path through the canonical single-file seam, with its
/// bounded retries. Every outcome that leaves the index agreeing with disk
/// counts as reconciled, including a terminal admission (`Skipped`) and a
/// confirmed absence; a read or publication the seam could not complete is
/// the caller's to report, with the reason returned here.
#[cfg(any(feature = "server", feature = "embed"))]
fn verify_path_excluded(index: &crate::live_index::store::SharedIndex, relative: &str) -> bool {
    let path = Path::new(relative);
    crate::discovery::path_is_hard_scope_excluded(path) || index.is_source_excluded(path)
}

#[cfg(any(feature = "server", feature = "embed"))]
pub(crate) fn path_ignored_from_source_anchor(
    root: &Path,
    relative: &str,
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
) -> Result<bool, String> {
    AnchoredIgnoreRules::new(root, authority)?.is_ignored(relative)
}

#[cfg(any(feature = "server", feature = "embed"))]
pub(crate) fn path_directory_ignored_from_source_anchor(
    root: &Path,
    relative: &str,
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
) -> Result<bool, String> {
    AnchoredIgnoreRules::new(root, authority)?.is_ignored_with_kind(relative, true)
}

#[cfg(any(feature = "server", feature = "embed"))]
struct AnchoredIgnoreRules<'a> {
    root: &'a Path,
    authority: &'a crate::index_lifecycle::activation::ProjectSourceAuthority,
    ancestors: Arc<crate::discovery::IgnoreContext>,
    directories: HashMap<PathBuf, Arc<crate::discovery::IgnoreContext>>,
}

#[cfg(any(feature = "server", feature = "embed"))]
impl<'a> AnchoredIgnoreRules<'a> {
    fn new(
        root: &'a Path,
        authority: &'a crate::index_lifecycle::activation::ProjectSourceAuthority,
    ) -> Result<Self, String> {
        Ok(Self {
            root,
            authority,
            ancestors: crate::discovery::IgnoreContext::ancestors(root)
                .map_err(|_| "ancestor ignore rules could not be compiled".to_string())?,
            directories: HashMap::new(),
        })
    }

    // Reuse only for off-lock candidate classification. Publication constructs
    // a fresh proof per path so cached policy never authorizes a later write.
    fn is_ignored(&mut self, relative: &str) -> Result<bool, String> {
        self.is_ignored_with_kind(relative, false)
    }

    fn is_ignored_with_kind(&mut self, relative: &str, is_dir: bool) -> Result<bool, String> {
        let path = Path::new(relative);
        if path
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err("the exclusion path is not root-relative".to_string());
        }
        let mut context = Arc::clone(&self.ancestors);
        let parents: Vec<_> = path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .ancestors()
            .collect();
        for directory in parents.into_iter().rev() {
            if !directory.as_os_str().is_empty() && !context.is_complete() {
                return Err("the containing directory's ignore rules are incomplete".to_string());
            }
            if !directory.as_os_str().is_empty()
                && context.is_ignored(&self.root.join(directory), true)
            {
                self.authority
                    .verify_physical_root_anchor()
                    .map_err(|_| "the admitted exclusion root changed".to_string())?;
                return Ok(true);
            }
            context = if let Some(cached) = self.directories.get(directory) {
                Arc::clone(cached)
            } else {
                let child =
                    anchored_ignore_child(self.root, directory, context, self.authority, None)?;
                self.directories
                    .insert(directory.to_path_buf(), Arc::clone(&child));
                child
            };
        }
        self.authority
            .verify_physical_root_anchor()
            .map_err(|_| "the admitted exclusion root changed".to_string())?;
        if !context.is_complete() {
            return Err("the applicable ignore rules are incomplete".to_string());
        }
        Ok(context.is_ignored(&self.root.join(path), is_dir))
    }
}

#[cfg(any(feature = "server", feature = "embed"))]
fn anchored_ignore_child(
    root: &Path,
    directory: &Path,
    parent: Arc<crate::discovery::IgnoreContext>,
    authority: &crate::index_lifecycle::activation::ProjectSourceAuthority,
    listed: Option<(bool, bool, bool)>,
) -> Result<Arc<crate::discovery::IgnoreContext>, String> {
    let (dotignore, gitignore, has_git) = authority
        .with_source_anchor_read(|lease| {
            use crate::index_lifecycle::physical_root::{
                RootRefusal, entry_metadata_beneath, read_regular_beneath,
            };
            let (dotignore, gitignore, has_git) = match listed {
                Some(listed) => listed,
                None => (
                    true,
                    true,
                    match entry_metadata_beneath(lease, &directory.join(".git")) {
                        Ok(metadata) => metadata.is_some(),
                        // A Git marker may itself be linked. Only the leaf marker
                        // is authorized; links in source directory components remain refused.
                        Err(RootRefusal::LinkComponent { component })
                            if component == lease.root().join(directory).join(".git") =>
                        {
                            true
                        }
                        Err(error) => return Err(error),
                    },
                ),
            };
            Ok((
                if dotignore {
                    read_regular_beneath(lease, &directory.join(".ignore"), 256 * 1024)
                        .map_err(|_| "ignore rules could not be read".to_string())
                } else {
                    Ok(None)
                },
                if gitignore {
                    read_regular_beneath(lease, &directory.join(".gitignore"), 256 * 1024)
                        .map_err(|_| "ignore rules could not be read".to_string())
                } else {
                    Ok(None)
                },
                has_git,
            ))
        })
        .map_err(|_| "the admitted ignore directory could not be observed".to_string())?;
    let decode = |bytes: Result<Option<Vec<u8>>, String>| {
        bytes.and_then(|bytes| {
            bytes
                .map(String::from_utf8)
                .transpose()
                .map_err(|_| "ignore rules are not UTF-8".to_string())
        })
    };
    let dotignore = decode(dotignore);
    let gitignore = decode(gitignore);
    let absolute_directory = if directory == Path::new(".") {
        root.to_path_buf()
    } else {
        root.join(directory)
    };
    let child = crate::discovery::IgnoreContext::child(
        parent,
        &absolute_directory,
        dotignore.as_ref().ok().and_then(|text| text.as_deref()),
        gitignore.as_ref().ok().and_then(|text| text.as_deref()),
        has_git,
    )
    .map_err(|_| "admitted ignore rules could not be compiled".to_string())?;
    Ok(
        crate::discovery::IgnoreContext::with_local_rule_completeness(
            child,
            dotignore.is_ok(),
            gitignore.is_ok(),
        ),
    )
}

#[cfg(any(feature = "server", feature = "embed"))]
fn reverify_through_canonical_seam(
    index: &crate::live_index::store::SharedIndex,
    root: &Path,
    rel_path: &str,
    expected_gen: u64,
    authority: &crate::live_index::index_lifecycle::activation::ProjectSourceAuthority,
    observer: crate::live_index::index_lifecycle::observer::ObserverId,
    stop: &dyn Fn() -> bool,
) -> Result<(), String> {
    #[cfg(test)]
    if crate::live_index::single_file::test_scout_failure_path()
        .lock()
        .as_deref()
        == Some(rel_path)
    {
        return Err("injected scout failure".to_string());
    }
    let relative = Path::new(rel_path);
    let absolute = root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
    for _ in 0..3 {
        if stop() {
            return Err("the admitted re-read was cancelled".to_string());
        }
        let excluded = if verify_path_excluded(index, rel_path) {
            true
        } else {
            path_ignored_from_source_anchor(root, rel_path, authority)?
        };
        if excluded {
            let removals = vec![(rel_path.to_string(), absolute.clone())];
            let receipt = publish_snapshot_verify_from_source_anchor(
                index,
                root,
                expected_gen,
                &removals,
                Vec::new(),
                None,
                authority,
            )
            .ok_or_else(|| "the excluded-path eviction was refused".to_string())?;
            if receipt.refused.is_empty() {
                return Ok(());
            }
            continue;
        }
        read_dismissals_from_source_anchor(authority)?;
        let base = index.read().files.get(rel_path).cloned();
        let prepared =
            prepare_snapshot_verify_from_source_anchor(rel_path, root, authority, base.as_ref());
        let (removals, files) = if let Some(prepared) = prepared {
            (Vec::new(), vec![prepared])
        } else {
            let absent = authority
                .with_source_anchor_read(|lease| {
                    crate::index_lifecycle::physical_root::open_regular_beneath(lease, relative)
                        .map(|opened| opened.is_none())
                })
                .map_err(|_| "the admitted source file could not be read".to_string())?;
            if !absent {
                continue;
            }
            (vec![(rel_path.to_string(), absolute.clone())], Vec::new())
        };
        if stop() {
            return Err("the admitted re-read was cancelled".to_string());
        }
        let receipt = publish_snapshot_verify_from_source_anchor(
            index,
            root,
            expected_gen,
            &removals,
            files,
            None,
            authority,
        )
        .ok_or_else(|| "the admitted source publication was refused".to_string())?;
        if receipt.refused.is_empty() {
            if !receipt.indexed.is_empty()
                && let Err(active) = authority.observe_admission(observer, rel_path)
            {
                tracing::debug!(?observer, ?active, %rel_path, "stale verify admission observation refused");
            }
            return Ok(());
        }
    }
    Err("its admitted re-read could not be published after retries".to_string())
}

/// Why a verify's mismatches exist, in words an agent can act on. Withheld
/// paths are not counted here: status renders them from the live set, which
/// shrinks as re-reads release them.
fn snapshot_verify_mismatch_reason(
    spot_mismatches: usize,
    unreadable_not_reparsed: usize,
    discovery_failed: bool,
    not_reparsed: usize,
) -> String {
    let mut parts = Vec::new();
    if discovery_failed {
        parts.push(
            "new files could not be discovered, so files added since the snapshot may be missing"
                .to_string(),
        );
    }
    if spot_mismatches > 0 {
        parts.push(format!(
            "{spot_mismatches} restored files had changed content behind an unchanged size and mtime"
        ));
    }
    if unreadable_not_reparsed > 0 {
        parts.push(format!(
            "{unreadable_not_reparsed} restored files could not be read for the spot check"
        ));
    }
    if not_reparsed > 0 {
        parts.push(format!(
            "{not_reparsed} changed or new files are not re-parsed in this build"
        ));
    }
    parts.join("; ")
}

#[allow(clippy::too_many_arguments)]
fn run_background_verify<F, C>(
    index: &crate::live_index::store::SharedIndex,
    root: &Path,
    snapshot_mtimes: &HashMap<String, u64>,
    authority: &std::sync::Arc<crate::index_lifecycle::activation::ProjectSourceAuthority>,
    observer: crate::live_index::index_lifecycle::observer::ObserverId,
    expected_gen: u64,
    after_running: F,
    cancelled: C,
) where
    F: FnOnce(),
    C: Fn() -> bool,
{
    // V11 observation lane (Feature 020 Slice 4, T064/T065, C3b): this
    // callback carries the observer incarnation current at its SPAWN. Every
    // re-admission and removal below is observed under that incarnation; a
    // successor registration (watcher (re)start) makes the carried id stale
    // and the lane refuses it — late V10 callbacks are unreachable in the
    // authority lane — while the V10 data-plane reconciliation continues
    // under its own per-path fences (recorded residual until C4 gates it).
    let observe_admissions = |paths: &[String]| {
        for path in paths {
            if let Err(active) = authority.observe_admission(observer, path) {
                tracing::debug!(
                    ?observer,
                    ?active,
                    %path,
                    "stale verify incarnation: admission observation refused"
                );
            }
        }
    };
    let observe_removals = |paths: &[String]| {
        for path in paths {
            if let Err(active) = authority.observe_removal(observer, path) {
                tracing::debug!(
                    ?observer,
                    ?active,
                    %path,
                    "stale verify incarnation: removal observation refused"
                );
            }
        }
    };
    // The only ways out without resolving the state: the project was
    // retargeted, and the replacement index owns its own verification state;
    // or the owner retired this index (its project slot stopped), and nobody
    // reads its state any more.
    let abandoned = |stage: &str| {
        warn!(
            "snapshot verify abandoned at {stage}: the project was retargeted, \
             and its replacement owns its own verification state"
        );
    };
    let stopped = |stage: &str| {
        if index.current_project_generation() != expected_gen {
            abandoned(stage);
            return true;
        }
        if cancelled() {
            info!(
                "snapshot verify cancelled at {stage}: its project slot stopped, \
                 nothing more is published"
            );
            return true;
        }
        false
    };
    let progress = SnapshotVerifyProgress::started(SystemTime::now(), index.read().files.len());
    if !index.mark_snapshot_verify_started_at_generation(expected_gen, progress.clone()) {
        abandoned("start");
        return;
    }
    after_running();
    #[cfg(any(feature = "server", feature = "embed"))]
    if authority.verify_physical_root_anchor().is_err() {
        let unverified: Vec<String> = index.read().files.keys().cloned().collect();
        let report = SnapshotVerifyReport::from_mismatched_paths(unverified)
            .with_reason("the originally admitted source directory moved".to_string());
        index.mark_snapshot_verify_failed_at_generation(expected_gen, report);
        return;
    }

    // 1. Stat-check all files (fast: just metadata reads).
    let base = index.read();
    let verify_view = capture_verify_view(&base);
    #[cfg(any(feature = "server", feature = "embed"))]
    let mut ignore_rules = AnchoredIgnoreRules::new(root, authority);
    #[cfg(any(feature = "server", feature = "embed"))]
    let stat_result = stat_check_files_from_view_with(
        &verify_view,
        snapshot_mtimes,
        &|| stopped("the stat pass"),
        |paths| {
            let unobserved = || "the admitted source could not be observed".to_string();
            let paths: Vec<_> = paths
                .iter()
                .map(|relative| {
                    let excluded = match &mut ignore_rules {
                        Ok(rules) => rules.is_ignored(relative),
                        Err(error) => Err(error.clone()),
                    };
                    (*relative, excluded)
                })
                .collect();
            authority
                .with_source_anchor_read(|lease| {
                    Ok(crate::live_index::store::ordered_parallel_map(
                        &paths,
                        |(relative, excluded)| {
                            let observed =
                                crate::index_lifecycle::physical_root::entry_metadata_beneath(
                                    lease,
                                    Path::new(relative),
                                )
                                .map_err(|_| unobserved())
                                .map(|observed| {
                                    observed.map(|metadata| (metadata.len, metadata.modified_secs))
                                })?;
                            // Uncertain policy cannot prove exclusion. Keep an
                            // unchanged row; fresh read/publication gates refuse
                            // changed content until its rules are established.
                            if matches!(excluded, Ok(true)) {
                                Ok(None)
                            } else {
                                Ok(observed)
                            }
                        },
                    ))
                })
                .unwrap_or_else(|_| paths.iter().map(|_| Err(unobserved())).collect())
        },
        || discover_files_from_source_anchor(root, index, authority, &|| stopped("discovery")),
    );
    #[cfg(not(any(feature = "server", feature = "embed")))]
    let stat_result = stat_check_files_from_view(&verify_view, snapshot_mtimes, root, &|| {
        stopped("the stat pass")
    });
    let Some(stat_result) = stat_result else {
        return;
    };
    let changed_count = stat_result.changed.len();
    let deleted_count = stat_result.deleted.len();
    let new_count = stat_result.new_files.len();

    // 2. Spot-verify a 10% sample of the rows the stat pass cleared: a content
    //    change behind an unchanged size and mtime. Those are re-read, but
    //    reported either way, because the unsampled rows share that blind spot.
    //    A sampled file that cannot be read is re-read too; only a failed
    //    re-read makes it a mismatch.
    let spot = {
        let flagged: HashSet<&str> = stat_result
            .changed
            .iter()
            .chain(&stat_result.deleted)
            .map(String::as_str)
            .collect();
        let cleared = VerifyIndexView {
            files: verify_view
                .files
                .iter()
                .filter(|file| !flagged.contains(file.relative_path.as_str()))
                .cloned()
                .collect(),
            // Spot-check only samples resident rows; terminals stay catalog-only.
            terminal_catalog_paths: Vec::new(),
        };
        #[cfg(any(feature = "server", feature = "embed"))]
        let spot = {
            let lengths: HashMap<&str, usize> = cleared
                .files
                .iter()
                .map(|file| {
                    (
                        file.relative_path.as_str(),
                        usize::try_from(file.byte_len).unwrap_or(usize::MAX),
                    )
                })
                .collect();
            spot_verify_sample_from_view_with(
                &cleared,
                0.10,
                Some(&progress),
                &|| stopped("the spot check"),
                |paths| {
                    authority
                        .with_source_anchor_read(|lease| {
                            Ok(crate::live_index::store::ordered_parallel_map(
                                paths,
                                |relative| {
                                    let limit = lengths.get(relative).copied()?;
                                    crate::index_lifecycle::physical_root::read_regular_beneath(
                                        lease,
                                        Path::new(relative),
                                        limit,
                                    )
                                    .ok()
                                    .flatten()
                                    .map(|bytes| crate::hash::digest_hex(&bytes))
                                },
                            ))
                        })
                        .unwrap_or_else(|_| vec![None; paths.len()])
                },
            )
        };
        #[cfg(not(any(feature = "server", feature = "embed")))]
        let spot = spot_verify_sample_from_view(&cleared, root, 0.10, Some(&progress), &|| {
            stopped("the spot check")
        });
        spot
    };
    let Some((spot_mismatches, spot_unreadable)) = spot else {
        return;
    };
    drop(verify_view);
    let spot_count = spot_mismatches.len();

    // Restored verdicts were classified under the dismissal store recorded
    // with the snapshot (a team artifact may carry a teammate's). When the
    // store here differs, every path either record set names is re-read, so
    // the single publication below carries verdicts taken under THIS store.
    // With no recorded state, every restored path is re-read.
    #[cfg(any(feature = "server", feature = "embed"))]
    let dismissals_now = match read_dismissals_from_source_anchor(authority) {
        Ok(observed) => observed,
        Err(reason) => {
            let unverified: Vec<String> = base.files.keys().cloned().collect();
            let report =
                SnapshotVerifyReport::from_mismatched_paths(unverified).with_reason(reason);
            index.mark_snapshot_verify_failed_at_generation(expected_gen, report);
            return;
        }
    };
    #[cfg(not(any(feature = "server", feature = "embed")))]
    let dismissals_now = crate::knowledge::secret_dismissals::observe_dismissals(root);
    let dismissal_paths: Vec<String> = {
        let candidates: std::collections::BTreeSet<String> =
            match crate::knowledge::secret_dismissals::held_dismissals(root) {
                Some(held) if held.digest == dismissals_now.digest => Default::default(),
                Some(held) => held
                    .paths
                    .into_iter()
                    .chain(dismissals_now.paths.iter().cloned())
                    .collect(),
                None => base
                    .files
                    .keys()
                    .cloned()
                    .chain(dismissals_now.paths.iter().cloned())
                    .collect(),
            };
        candidates
            .into_iter()
            .filter(|path| {
                #[cfg(any(feature = "server", feature = "embed"))]
                {
                    let relative = Path::new(path);
                    relative
                        .components()
                        .all(|component| matches!(component, std::path::Component::Normal(_)))
                        && !crate::discovery::path_is_hard_scope_excluded(relative)
                }
                #[cfg(not(any(feature = "server", feature = "embed")))]
                {
                    matches!(crate::discovery::resolve_repo_path(root, path), Ok(Some(_)))
                }
            })
            .collect()
    };

    // Reported whatever the re-read does. Freshness degrades on them instead
    // of asserting a currency nothing established.
    #[cfg_attr(any(feature = "server", feature = "embed"), allow(unused_mut))]
    let mut reported: Vec<String> = spot_mismatches.clone();
    #[cfg(any(feature = "server", feature = "embed"))]
    reported.retain(|path| !verify_path_excluded(index, path));
    // No path stands for the files nobody could discover. The error goes in
    // its own field, without the machine's absolute project root.
    let discovery_error = stat_result.discovery_error.as_deref().map(|error| {
        // The walker reports canonical paths, so both spellings are elided,
        // the longer canonical one first.
        let canonical = std::fs::canonicalize(root).ok();
        canonical
            .iter()
            .map(PathBuf::as_path)
            .chain(std::iter::once(root))
            .fold(error.to_string(), |error, form| {
                error.replace(form.to_string_lossy().as_ref(), "<project root>")
            })
    });
    // Restored paths the verify could not reconcile, with why. Withheld when
    // the verify resolves.
    let mut unreconciled: BTreeMap<String, String> = BTreeMap::new();

    // Re-parsing uses the same scout/classify/parse core in both surfaces.
    // The embedded caller supplies original-capability observations; the
    // ordinary server caller retains its watcher admission seam.
    #[cfg(any(feature = "server", feature = "embed"))]
    let (to_reparse, not_reparsed, unreadable_not_reparsed) = {
        let mut to_reparse: Vec<String> = stat_result
            .changed
            .iter()
            .chain(&stat_result.new_files)
            .chain(&spot_mismatches)
            .chain(&spot_unreadable)
            .chain(&dismissal_paths)
            .cloned()
            .collect();
        to_reparse.sort();
        to_reparse.dedup();
        (to_reparse, 0usize, 0usize)
    };
    #[cfg(not(any(feature = "server", feature = "embed")))]
    let (to_reparse, not_reparsed, unreadable_not_reparsed) = {
        let not_reparsed = stat_result.changed.len() + stat_result.new_files.len();
        reported.extend(stat_result.changed.iter().cloned());
        reported.extend(stat_result.new_files.iter().cloned());
        reported.extend(spot_unreadable.iter().cloned());
        // Withheld, not merely reported: these rows were admitted under
        // another dismissal store, and this build cannot re-classify them.
        for path in &dismissal_paths {
            unreconciled.insert(
                path.clone(),
                "it was admitted under another secret-dismissal store, and this build \
                 does not re-read"
                    .to_string(),
            );
        }
        (Vec::<String>::new(), not_reparsed, spot_unreadable.len())
    };
    // Rows the stat pass saw, for every path the verify may leave
    // unreconciled: re-read paths, and deleted paths that can come back
    // before the publication re-checks their absence. They are the per-path
    // fence, the parse-free reuse when bytes match, and the exact row to
    // withhold. Every build keeps them, so the read gate and the search lanes
    // agree on what is withheld.
    let base_rows: HashMap<String, Arc<IndexedFile>> = to_reparse
        .iter()
        .chain(&stat_result.deleted)
        .chain(&dismissal_paths)
        .filter_map(|path| {
            base.files
                .get(path)
                .map(|row| (path.clone(), Arc::clone(row)))
        })
        .collect();
    drop(base);
    progress.start_reverify(to_reparse.len());

    #[cfg_attr(not(feature = "server"), allow(unused_mut))]
    let mut removals: Vec<(String, PathBuf)> = stat_result
        .deleted
        .iter()
        .map(|path| (path.clone(), root.join(path)))
        .collect();

    // 3. Re-read and parse off-lock. Everything is published in ONE
    //    publication at the end: on a large repository a single publication
    //    rebuilds the knowledge bridge, authority, and outline, so the count
    //    of publications, not their size, is the cost. Paths the off-lock half
    //    cannot settle go through the canonical seam now, so the final
    //    publication can carry the resolved state.
    #[cfg_attr(not(feature = "server"), allow(unused_mut))]
    let mut prepared: Vec<crate::live_index::store::SnapshotVerifiedFile> = Vec::new();
    #[cfg(any(feature = "server", feature = "embed"))]
    {
        let mut prepared_bytes = 0usize;
        for chunk in to_reparse.chunks(SNAPSHOT_VERIFY_PREPARE_CHUNK) {
            if stopped("an admitted re-read batch") {
                return;
            }
            let mut ignore_rules = AnchoredIgnoreRules::new(root, authority);
            for path in chunk {
                let excluded = if verify_path_excluded(index, path) {
                    Ok(true)
                } else {
                    match &mut ignore_rules {
                        Ok(rules) => rules.is_ignored(path),
                        Err(error) => Err(error.clone()),
                    }
                };
                let excluded = match excluded {
                    Ok(excluded) => excluded,
                    Err(reason) => {
                        unreconciled.insert(path.clone(), reason);
                        progress.add_processed(1);
                        continue;
                    }
                };
                if excluded {
                    removals.push((path.clone(), root.join(path)));
                    progress.add_processed(1);
                    continue;
                }
                let verified = prepare_snapshot_verify_from_source_anchor(
                    path,
                    root,
                    authority,
                    base_rows.get(path),
                );
                if let Some(verified) = verified {
                    prepared_bytes = prepared_bytes.saturating_add(verified.resident_bytes());
                    prepared.push(verified);
                } else {
                    let absent = authority
                        .with_source_anchor_read(|lease| {
                            crate::index_lifecycle::physical_root::open_regular_beneath(
                                lease,
                                Path::new(path),
                            )
                            .map(|opened| opened.is_none())
                        })
                        .unwrap_or(false);
                    if absent {
                        if base_rows.contains_key(path) {
                            removals.push((path.clone(), root.join(path)));
                        }
                    } else {
                        if let Err(reason) = reverify_through_canonical_seam(
                            index,
                            root,
                            path,
                            expected_gen,
                            authority,
                            observer,
                            &|| stopped("a canonical re-read"),
                        ) {
                            unreconciled.insert(path.clone(), reason);
                        }
                    }
                }
                progress.add_processed(1);
            }
            if prepared_bytes >= SNAPSHOT_VERIFY_PUBLISH_BYTES {
                let Some(receipt) = publish_snapshot_verify_from_source_anchor(
                    index,
                    root,
                    expected_gen,
                    &[],
                    std::mem::take(&mut prepared),
                    None,
                    authority,
                ) else {
                    let unverified: Vec<String> = index.read().files.keys().cloned().collect();
                    let report = SnapshotVerifyReport::from_mismatched_paths(unverified)
                        .with_reason("admitted source publication was refused".to_string());
                    index.mark_snapshot_verify_failed_at_generation(expected_gen, report);
                    return;
                };
                observe_admissions(&receipt.indexed);
                for path in receipt.refused {
                    if let Err(reason) = reverify_through_canonical_seam(
                        index,
                        root,
                        &path,
                        expected_gen,
                        authority,
                        observer,
                        &|| stopped("a refused-path retry"),
                    ) {
                        unreconciled.insert(path, reason);
                    }
                }
                prepared_bytes = 0;
            }
        }
    }

    // 4. One publication: deletions, re-read files, and the resolved state,
    //    withholding the restored rows the verify could not reconcile.
    let completion = |unreconciled: &BTreeMap<String, String>| {
        let paths: Vec<String> = reported
            .iter()
            .cloned()
            .chain(unreconciled.keys().cloned())
            .collect();
        let report = SnapshotVerifyReport::from_mismatched_paths(paths)
            .with_reason(snapshot_verify_mismatch_reason(
                spot_count,
                unreadable_not_reparsed,
                discovery_error.is_some(),
                not_reparsed,
            ))
            .with_unverified(unreconciled.clone())
            .with_discovery_error(discovery_error.clone());
        let restored_rows = unreconciled
            .keys()
            .map(|path| (path.clone(), base_rows.get(path).cloned()))
            .collect();
        SnapshotVerifyCompletion {
            report,
            restored_rows,
        }
    };
    if stopped("the publication") {
        return;
    }
    #[cfg(any(feature = "server", feature = "embed"))]
    if authority.verify_physical_root_anchor().is_err() {
        let unverified: Vec<String> = index.read().files.keys().cloned().collect();
        let report = SnapshotVerifyReport::from_mismatched_paths(unverified)
            .with_reason("the originally admitted source directory moved".to_string());
        index.mark_snapshot_verify_failed_at_generation(expected_gen, report);
        return;
    }
    progress.enter_publish();
    let prepared_files = prepared.len();
    let publish_started = Instant::now();
    #[cfg(any(feature = "server", feature = "embed"))]
    let publish = publish_snapshot_verify_from_source_anchor(
        index,
        root,
        expected_gen,
        &removals,
        prepared,
        Some(completion(&unreconciled)),
        authority,
    );
    #[cfg(not(any(feature = "server", feature = "embed")))]
    let publish = index.publish_snapshot_verify_at_generation(
        expected_gen,
        &removals,
        prepared,
        Some(completion(&unreconciled)),
    );
    let Some(receipt) = publish else {
        abandoned("publication");
        return;
    };
    info!(
        "snapshot verify publication: {} prepared files, {} removals, {} superseded by newer writers, {} refused, in {:?}",
        prepared_files,
        receipt.removed.len(),
        receipt.superseded.len(),
        receipt.refused.len(),
        publish_started.elapsed()
    );
    observe_removals(&receipt.removed);
    observe_admissions(&receipt.indexed);

    let final_report = if receipt.completed {
        completion(&unreconciled).report
    } else {
        // The disk moved after the verify read these paths (or a deleted path
        // came back). One canonical retry each, then resolve the state.
        #[cfg(any(feature = "server", feature = "embed"))]
        for path in receipt.refused {
            if stopped("a refused-path retry") {
                return;
            }
            if let Err(reason) = reverify_through_canonical_seam(
                index,
                root,
                &path,
                expected_gen,
                authority,
                observer,
                &|| stopped("a refused-path retry"),
            ) {
                unreconciled.insert(path, reason);
            }
        }
        #[cfg(not(any(feature = "server", feature = "embed")))]
        for path in receipt.refused {
            unreconciled.insert(
                path,
                "it changed again after the verify read it, and this build does not re-read"
                    .to_string(),
            );
        }
        let completion = completion(&unreconciled);
        let final_report = completion.report.clone();
        if !index.mark_snapshot_verify_completed_at_generation(expected_gen, completion) {
            abandoned("completion");
            return;
        }
        final_report
    };
    if final_report.has_mismatches() {
        warn!(
            "background verify reported {} mismatched files: {}; freshness reports \
             SnapshotVerificationFailed",
            final_report.mismatch_count,
            final_report.reason.as_deref().unwrap_or("unknown")
        );
    }
    // The verdicts now answer to this store, unless a re-read dismissal path
    // stayed unreconciled or this build cannot re-read at all.
    if cfg!(any(feature = "server", feature = "embed"))
        && dismissal_paths
            .iter()
            .all(|path| !unreconciled.contains_key(path))
    {
        crate::knowledge::secret_dismissals::set_held_dismissals(root, dismissals_now);
    }
    info!(
        "background verify complete: {} changed, {} deleted, {} new, {} spot-check mismatches, {} reported mismatches, {} withheld as unverified in {:?}",
        changed_count,
        deleted_count,
        new_count,
        spot_count,
        final_report.mismatch_count,
        unreconciled.len(),
        progress.started_at().elapsed().unwrap_or_default()
    );
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// The incarnation a production spawn site would carry: whatever observer
    /// is active on this root's authority at spawn time.
    fn verify_observer(root: &Path) -> crate::live_index::index_lifecycle::observer::ObserverId {
        crate::live_index::index_lifecycle::activation::project_source_authority(root)
            .active_observer()
    }
    use crate::domain::{
        AccessErrorKind, CapabilityStatus, CapabilityUnavailableReason, CatalogEntry, CatalogPath,
        FileDisposition, HardSkipReason, IndexTargets, LanguageId, MetadataOnlyReason,
        ProjectStateDir, ReferenceKind, ReferenceRecord, RootBinding, RootCandidateSource,
        SourceAccessMode, StatePlacement, SymbolKind, SymbolRecord, UserLocalPlacementReason,
    };
    use crate::live_index::store::{
        IndexLoadSource, IndexedFile, ParseStatus, SnapshotVerifyState,
    };
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime};
    use tempfile::TempDir;

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn snapshot_eviction_rechecks_current_complete_anchored_rules() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join("saved.rs"), "fn saved() {}\n").unwrap();
        let index = crate::live_index::LiveIndex::load(root).unwrap();
        let authority = crate::index_lifecycle::activation::project_source_authority(root);
        std::fs::write(root.join(".gitignore"), "saved.rs\n").unwrap();
        assert!(path_ignored_from_source_anchor(root, "saved.rs", &authority).unwrap());
        let removals = vec![("saved.rs".to_string(), root.join("saved.rs"))];
        for rule in [b"!saved.rs\n".as_slice(), &[0xff, 0xfe]] {
            std::fs::write(root.join(".ignore"), rule).unwrap();
            let receipt = publish_snapshot_verify_from_source_anchor(
                &index,
                root,
                index.current_project_generation(),
                &removals,
                Vec::new(),
                None,
                &authority,
            )
            .unwrap();
            assert!(!receipt.refused.is_empty());
            assert!(index.read().get_file("saved.rs").is_some());
        }
        std::fs::remove_file(root.join(".ignore")).unwrap();
        let receipt = publish_snapshot_verify_from_source_anchor(
            &index,
            root,
            index.current_project_generation(),
            &removals,
            Vec::new(),
            None,
            &authority,
        )
        .unwrap();
        assert!(receipt.refused.is_empty());
        assert!(index.read().get_file("saved.rs").is_none());
    }

    mod git_test_helpers {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/git/test_helpers.rs"
        ));
    }

    /// Feature 020 Slice 4, T064 (writers lane): the `.gitattributes` merge
    /// hint is a repository-source byte write and must route through the
    /// source mutation permit. The sibling artifact writes in the same export
    /// lane are post-image team-artifact STATE writes and stay permit-free
    /// per the frozen retirement contract.
    #[test]
    fn gitattributes_merge_hint_routes_through_the_source_mutation_permit() {
        let dir = tempfile::TempDir::new().expect("fixture root");
        let authority =
            crate::live_index::index_lifecycle::activation::project_source_authority(dir.path());
        let before = authority.grants_issued();

        super::ensure_gitattributes_merge_hint(dir.path()).expect("hint write");

        let written = std::fs::read_to_string(dir.path().join(".gitattributes")).expect("read");
        assert!(
            written
                .lines()
                .any(|line| line.trim() == "*.zst merge=ours")
        );
        assert_eq!(
            authority.grants_issued(),
            before + 1,
            "the hint append must obtain a SourceMutationPermit"
        );
        assert!(authority.is_current());

        // Idempotent second call: hint already present, no write, no grant.
        super::ensure_gitattributes_merge_hint(dir.path()).expect("idempotent");
        assert_eq!(authority.grants_issued(), before + 1);
    }

    /// Task #22 (embed snapshot export): the one-argument embedder entry
    /// points round-trip — checkpoint, probe, restore, rehydrate — and the
    /// probe is honest about absence.
    #[test]
    fn embedder_snapshot_helpers_round_trip() {
        let dir = tempfile::TempDir::new().expect("fixture root");
        std::fs::write(dir.path().join("lib.rs"), "pub fn seeded() {}\n").expect("seed file");

        // No snapshot yet: probe says incompatible, restore says None.
        assert!(!super::snapshot_compatible(dir.path()));
        assert!(super::load_snapshot_for_root(dir.path()).is_none());

        let placement =
            super::project_local_state_placement(dir.path()).expect("placement resolves");
        let shared = crate::live_index::LiveIndex::load_for_state_placement(dir.path(), &placement)
            .expect("cold load");
        super::checkpoint_shared_index(&shared, dir.path(), &placement).expect("checkpoint");

        assert!(super::snapshot_compatible(dir.path()));
        let snapshot = super::load_snapshot_for_root(dir.path()).expect("snapshot restores");
        let live = super::snapshot_to_live_index(snapshot, dir.path());
        assert_eq!(live.file_count(), 1);
        assert_eq!(live.load_source(), IndexLoadSource::SnapshotRestore);
    }

    #[test]
    fn checkpoint_shared_index_refuses_unvouched_manifest_none_generation() {
        let dir = tempfile::TempDir::new().expect("fixture root");
        std::fs::write(dir.path().join("lib.rs"), "pub fn seeded() {}\n").expect("seed file");

        let placement =
            super::project_local_state_placement(dir.path()).expect("placement resolves");
        let shared = crate::live_index::LiveIndex::load_for_state_placement(dir.path(), &placement)
            .expect("cold load");
        assert!(
            shared.published_generation().manifest.is_some(),
            "rooted load must publish a vouched manifest"
        );
        super::checkpoint_shared_index(&shared, dir.path(), &placement).expect("rooted checkpoint");

        let snapshot_path = dir.path().join(".symforge/index.bin");
        let before_bytes = std::fs::read(&snapshot_path).expect("index.bin exists");
        let before_hash = crate::hash::digest_hex(&before_bytes);

        let placeholder = crate::live_index::LiveIndex::empty();
        placeholder.update_file(
            "lib.rs".to_string(),
            make_indexed_file("lib.rs", b"pub fn seeded() {}\n"),
        );
        assert!(
            placeholder.published_generation().manifest.is_none(),
            "bootstrap placeholder must not publish a manifest"
        );

        let err = super::checkpoint_shared_index(&placeholder, dir.path(), &placement)
            .expect_err("must refuse unvouched generation");
        assert!(
            err.to_string()
                .contains("refusing to checkpoint an unvouched published generation"),
            "unexpected error: {err}"
        );

        let after_bytes = std::fs::read(&snapshot_path).expect("index.bin still exists");
        assert_eq!(before_hash, crate::hash::digest_hex(&after_bytes));
        assert_eq!(before_bytes, after_bytes, "index.bin must be unchanged");
    }

    fn assert_no_checkpoint_artifacts(root: &Path) {
        let state_dir = root.join(".symforge");
        assert!(!state_dir.join("index.bin").exists());
        let has_tmp = std::fs::read_dir(&state_dir)
            .expect("state directory exists")
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("index.bin.tmp")
            });
        assert!(!has_tmp, "checkpoint temp files must not be written");
        assert!(!state_dir.join("quarantine/index-snapshots").exists());
    }

    fn assert_git_stageability_refusal<T>(result: anyhow::Result<T>) {
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("Git-stageable snapshot bytes must be refused"),
        };
        assert!(matches!(
            error.downcast_ref::<super::GitVisibilityRefusal>(),
            Some(super::GitVisibilityRefusal::Stageable { .. })
        ));
    }

    fn set_empty_global_excludes(repository: &git2::Repository, root: &Path) {
        let excludes = root.join("empty-global-excludes");
        std::fs::write(&excludes, b"").expect("empty global excludes file");
        let mut config = repository
            .config()
            .expect("repository config")
            .open_level(git2::ConfigLevel::Local)
            .expect("local repository config");
        config
            .set_str(
                "core.excludesFile",
                excludes.to_str().expect("excludes path is UTF-8"),
            )
            .expect("isolate global excludes");
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn persist_format_13_upgrade_verifies_the_first_explicit_checkpoint() {
        use crate::protocol::SymForgeServer;
        use crate::protocol::tools::CheckpointNowInput;
        use rmcp::handler::server::wrapper::Parameters;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repository = git2::Repository::init(root).unwrap();
        std::fs::write(root.join(".gitignore"), b"/.symforge/\n").unwrap();
        std::fs::write(root.join("lib.rs"), b"pub fn seeded() {}\n").unwrap();
        let state = root.join(".symforge");
        std::fs::create_dir(&state).unwrap();
        let mut git_index = repository.index().unwrap();
        for path in [".gitignore", "lib.rs"] {
            git_index.add_path(Path::new(path)).unwrap();
        }
        git_index.write().unwrap();
        let tree = repository
            .find_tree(git_index.write_tree().unwrap())
            .unwrap();
        let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        git_test_helpers::commit_head_with_retry(
            &repository,
            &signature,
            &signature,
            "fixture",
            &tree,
            &[],
        );

        let placement = project_local_placement(root);
        let original = LiveIndex::load_for_state_placement(root, &placement).unwrap();
        let mut snapshot = build_snapshot(capture_snapshot_build_input(&original.read()), root);
        let manifest = snapshot.manifest;
        snapshot.manifest = RepositoryManifest::new(
            manifest.schema_version,
            manifest.policy_version,
            12,
            manifest.source,
            manifest.source_version,
            manifest.coverage,
            manifest.entries,
            manifest.issues,
            manifest.usage,
        )
        .unwrap();
        snapshot.source_identity.manifest_digest = snapshot.manifest.digest.clone();
        let files = snapshot
            .files
            .into_iter()
            .map(|(path, file)| {
                (
                    path,
                    (
                        file.relative_path,
                        file.language,
                        file.classification,
                        file.content,
                        file.symbols,
                        file.parse_status,
                        file.parse_diagnostic,
                        file.byte_len,
                        file.content_hash,
                        file.references,
                        file.alias_map,
                        file.mtime_secs,
                    ),
                )
            })
            .collect::<HashMap<_, _>>();
        assert!(files.contains_key("lib.rs"));
        let mut legacy = postcard::to_stdvec(&(
            13u32,
            snapshot.project_id,
            snapshot.source_identity,
            files,
            snapshot.manifest,
            snapshot.code_signals,
            snapshot.trigrams,
            snapshot.dismissal_store_digest,
            snapshot.dismissal_paths,
            snapshot.callable_values,
        ))
        .unwrap();
        legacy.extend_from_slice(&crate::hash::digest(&legacy));
        let active = state.join(INDEX_FILENAME);
        std::fs::write(&active, &legacy).unwrap();
        drop(original);

        let authority = crate::index_lifecycle::activation::project_source_authority(root);
        assert!(
            super::load_snapshot_bound(root, &placement, &authority)
                .unwrap()
                .is_none()
        );
        assert_eq!(std::fs::read(&active).unwrap(), legacy);
        let rebuilt = LiveIndex::load_for_state_placement(root, &placement).unwrap();
        let server = SymForgeServer::new(
            rebuilt,
            "fixture".to_string(),
            Arc::new(parking_lot::Mutex::new(
                crate::watcher::WatcherInfo::default(),
            )),
            Some(root.to_path_buf()),
            None,
        );
        let receipt = server
            .checkpoint_now(Parameters(CheckpointNowInput {
                verify_after_write: Some(true),
                export_artifact: None,
            }))
            .await;
        assert!(receipt.contains("Checkpoint complete"), "{receipt}");
        let written = std::fs::read(active).unwrap();
        assert_eq!(peek_snapshot_version(&written), Some(CURRENT_VERSION));
        let migration = state.join("v11/quarantine/index-snapshots");
        let originals = std::fs::read_dir(migration)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "bin"))
            .collect::<Vec<_>>();
        assert_eq!(originals.len(), 1);
        assert_eq!(std::fs::read(&originals[0]).unwrap(), legacy);
        assert!(!state.join("quarantine/index-snapshots").exists());
        assert!(
            repository
                .statuses(Some(git2::StatusOptions::new().include_untracked(true)))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn persist_raw_byte_destinations_require_git_ignored_and_untracked_paths() {
        type DestinationMatcher = fn(&Path) -> bool;
        let sites: [(&str, DestinationMatcher); 11] = [
            ("checkpoint final", |path| path.ends_with(INDEX_FILENAME)),
            ("checkpoint temp", |path| {
                is_unique_snapshot_temp_name(path.file_name().unwrap())
            }),
            ("migration", |path| {
                path.extension().is_some_and(|ext| ext == "bin")
            }),
            ("snapshot quarantine", |path| {
                path.extension().is_some_and(|ext| ext == "bin")
            }),
            ("artifact quarantine", |path| {
                path.extension().is_some_and(|ext| ext == "zst")
            }),
            ("tee", |path| {
                path.extension().is_some_and(|ext| ext == "rs")
            }),
            ("curation replay final", |path| {
                path.ends_with("fixture.json")
            }),
            ("curation replay temp", |path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".symforge-curation-record-")
            }),
            ("curation quarantine final", |path| {
                path.ends_with("fixture.json")
            }),
            ("curation quarantine temp", |path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".symforge-curation-quarantine-")
            }),
            ("idempotency quarantine", |path| {
                path.extension().is_some_and(|ext| ext == "json")
            }),
        ];
        for (site, track_matches) in sites {
            for (rules, tracked) in [
                (None, false),
                (Some(b"index.bin\n".as_slice()), false),
                (Some(b"".as_slice()), false),
                (None, true),
            ] {
                let tmp = TempDir::new().unwrap();
                let root = tmp.path();
                let repository = git2::Repository::init(root).unwrap();
                set_empty_global_excludes(&repository, &root.join(".git"));
                let source = root.join("lib.rs");
                std::fs::write(&source, b"pub fn seeded() {}\n").unwrap();
                let placement = project_local_placement(root);
                let state = placement.directory().unwrap();
                std::fs::create_dir_all(state.as_path()).unwrap();
                if let Some(rules) = rules {
                    std::fs::write(state.as_path().join(".gitignore"), rules).unwrap();
                } else {
                    paths::ensure_project_state_dir(state).unwrap();
                }
                let snapshot = state.as_path().join(INDEX_FILENAME);
                let artifact = state.as_path().join(ARTIFACT_FILENAME);
                let bytes = b"synthetic snapshot bytes";
                let allowed = rules.is_none() && !tracked;
                let run = || -> anyhow::Result<PathBuf> {
                    match site {
                        "checkpoint final" | "checkpoint temp" => {
                            let index = LiveIndex::load_for_state_placement(root, &placement)?;
                            checkpoint_shared_index(&index, root, &placement)
                                .map(|report| report.path)
                        }
                        "migration" => {
                            let legacy = [13];
                            std::fs::write(&snapshot, legacy)?;
                            if allowed {
                                let dir = state.as_path().join("v11/quarantine/index-snapshots");
                                std::fs::create_dir_all(&dir)?;
                                std::fs::write(
                                    dir.join(format!(
                                        "1-100000000-{}-v10-format-seed.bin",
                                        &crate::hash::digest_hex(&legacy)[..16]
                                    )),
                                    b"incomplete fixture",
                                )?;
                            }
                            let result =
                                quarantine_prior_format_seed_locked(state, &snapshot, &legacy, 13);
                            assert_eq!(std::fs::read(&snapshot)?, legacy);
                            if let Ok(path) = &result {
                                assert_eq!(std::fs::read(path)?, legacy);
                            }
                            result
                        }
                        "snapshot quarantine" => {
                            std::fs::write(&snapshot, bytes)?;
                            let result = super::quarantine_bad_snapshot(
                                state,
                                &snapshot,
                                bytes,
                                "test",
                                String::new(),
                            );
                            assert!(
                                !snapshot.exists(),
                                "rejected active snapshot is removed independently of quarantine copy outcome"
                            );
                            if let Ok(path) = &result {
                                assert_eq!(std::fs::read(path)?, bytes);
                            } else {
                                let wrote_quarantine_bin = std::fs::read_dir(
                                    state.as_path().join("quarantine/index-snapshots"),
                                )
                                .map(|entries| {
                                    entries.filter_map(Result::ok).any(|entry| {
                                        entry.file_name().to_string_lossy().ends_with(".bin")
                                    })
                                })
                                .unwrap_or(false);
                                assert!(
                                    !wrote_quarantine_bin,
                                    "refused snapshot quarantine must not write a .bin copy"
                                );
                            }
                            result
                        }
                        "artifact quarantine" => {
                            std::fs::write(&artifact, bytes)?;
                            let result = quarantine_bad_artifact(
                                root,
                                &artifact,
                                &state.as_path().join(ARTIFACT_METADATA_FILENAME),
                                bytes,
                                "test",
                                String::new(),
                            );
                            assert_eq!(artifact.exists(), result.is_err());
                            if let Ok(path) = &result {
                                assert_eq!(std::fs::read(path)?, bytes);
                            }
                            result
                        }
                        "tee" => {
                            use crate::edit_safety::tee::{Tee, TeeSnapshot};
                            match Tee::for_repo(root, state).snapshot(&source) {
                                Ok(TeeSnapshot::Created(record)) => {
                                    assert_eq!(
                                        std::fs::read(&record.tee_path)?,
                                        std::fs::read(&source)?
                                    );
                                    Ok(record.tee_path)
                                }
                                Err(error) => {
                                    let refusal = error
                                        .into_inner()
                                        .expect("typed tee refusal")
                                        .downcast::<GitVisibilityRefusal>()
                                        .expect("Git visibility refusal");
                                    Err((*refusal).into())
                                }
                                result => panic!("unexpected tee result: {result:?}"),
                            }
                        }
                        "idempotency quarantine" => {
                            use crate::idempotency::{
                                FileReplayStore, IdempotencyError, IdempotencyKey, ReplayDecision,
                                RequestHash,
                            };
                            let store = FileReplayStore::open(state)?;
                            let key = IdempotencyKey::new("fixture")?;
                            let hash =
                                RequestHash::for_tool_request("fixture", &serde_json::Value::Null)?;
                            let ReplayDecision::FirstExecution(reservation) =
                                store.check_or_reserve(&key, &hash)?
                            else {
                                panic!("fresh fixture expected")
                            };
                            let original = state
                                .as_path()
                                .join("idempotency/records")
                                .join(reservation.key_hash)
                                .join("record.json");
                            std::fs::write(&original, bytes)?;
                            match store
                                .check_or_reserve(&key, &hash)
                                .expect_err("corrupt replay expected")
                            {
                                IdempotencyError::CorruptRecordQuarantined {
                                    quarantine_path,
                                    ..
                                } => {
                                    assert!(!original.exists());
                                    assert_eq!(std::fs::read(&quarantine_path)?, bytes);
                                    Ok(quarantine_path)
                                }
                                IdempotencyError::QuarantineRefused { source, .. } => {
                                    assert_eq!(std::fs::read(original)?, bytes);
                                    Err(source.into())
                                }
                                error => Err(error.into()),
                            }
                        }
                        "curation replay final"
                        | "curation replay temp"
                        | "curation quarantine final"
                        | "curation quarantine temp" => {
                            let quarantine = site.starts_with("curation quarantine");
                            let directory = if quarantine {
                                "curation/quarantine"
                            } else {
                                "curation/replay"
                            };
                            let path = state.as_path().join(directory).join("fixture.json");
                            let result = crate::knowledge::curation::write_curation_image_fixture(
                                state.as_path(),
                                &path,
                                quarantine,
                            );
                            assert_eq!(path.exists(), result.is_ok());
                            result.map(|()| path)
                        }
                        _ => unreachable!(),
                    }
                };
                let result = if tracked {
                    crate::gitignore_hygiene::with_tracked_write_destination(track_matches, run)
                } else {
                    run()
                };
                if allowed {
                    let written = result.unwrap_or_else(|error| panic!("{site}: {error:#}"));
                    assert!(written.is_file(), "{site}");
                } else {
                    let error = result.unwrap_err();
                    assert!(
                        matches!(
                            error.downcast_ref::<GitVisibilityRefusal>(),
                            Some(GitVisibilityRefusal::Stageable { .. })
                        ),
                        "{site}: {error:#}"
                    );
                    if site.starts_with("checkpoint") {
                        assert!(!snapshot.exists(), "{site}");
                    }
                }
                if matches!(
                    site,
                    "migration" | "snapshot quarantine" | "artifact quarantine"
                ) && rules.is_some()
                {
                    assert!(super::load_snapshot(root, &placement).is_none());
                    // Direct snapshot quarantine already removed the active corrupt
                    // snapshot above, so load_snapshot has nothing left to retry and
                    // record a quarantine refusal; that site's Git-stageable refusal
                    // is asserted on its returned error and absent .bin copy.
                    if site == "snapshot quarantine" {
                        if let Some(refusal) = snapshot_quarantine_refusal(state) {
                            assert!(refusal.contains("Git-stageable"), "{site}: {refusal}");
                        }
                    } else {
                        assert!(
                            snapshot_quarantine_refusal(state)
                                .unwrap()
                                .contains("Git-stageable"),
                            "{site}"
                        );
                    }
                    let rebuilt = LiveIndex::load_for_state_placement(root, &placement).unwrap();
                    assert!(rebuilt.read().files.contains_key("lib.rs"));
                }
            }
        }
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn persist_startup_health_reports_and_clears_quarantine_refusal() {
        use crate::protocol::SymForgeServer;
        use crate::protocol::tools::HealthInput;
        use rmcp::handler::server::wrapper::Parameters;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repository = git2::Repository::init(root).unwrap();
        set_empty_global_excludes(&repository, &root.join(".git"));
        let placement = project_local_placement(root);
        let state = placement.directory().unwrap().as_path();
        std::fs::create_dir_all(state).unwrap();
        std::fs::write(root.join("lib.rs"), b"pub fn seeded() {}\n").unwrap();
        std::fs::write(state.join(".gitignore"), b"index.bin\n").unwrap();
        std::fs::write(state.join(INDEX_FILENAME), [13]).unwrap();
        assert!(super::load_snapshot(root, &placement).is_none());
        let rebuilt = LiveIndex::load_for_state_placement(root, &placement).unwrap();
        assert!(rebuilt.read().files.contains_key("lib.rs"));
        let server = SymForgeServer::new_with_state_placement(
            rebuilt,
            "fixture".to_string(),
            Arc::new(parking_lot::Mutex::new(
                crate::watcher::WatcherInfo::default(),
            )),
            Some(root.to_path_buf()),
            Some(placement.clone()),
            None,
        );
        assert!(
            server
                .health(Parameters(HealthInput::default()))
                .await
                .contains("snapshot_quarantine_refused")
        );
        assert!(
            server
                .health_compact()
                .await
                .contains("snapshot_quarantine_refused")
        );
        std::fs::write(state.join(".gitignore"), b"*\n").unwrap();
        assert!(super::load_snapshot(root, &placement).is_none());
        assert!(
            !server
                .health_compact()
                .await
                .contains("snapshot_quarantine_refused")
        );
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn persist_startup_git_error_uses_safe_quarantine_diagnostics() {
        use crate::protocol::SymForgeServer;
        use crate::protocol::tools::HealthInput;
        use rmcp::handler::server::wrapper::Parameters;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = git2::Repository::init(root).unwrap();
        let marker = format!("q{}", std::process::id());
        let mut config = std::fs::read_to_string(repo.path().join("config")).unwrap();
        config.push_str(&format!("\n[fixture]\nvalue = \\{marker}\n"));
        std::fs::write(repo.path().join("config"), config).unwrap();
        let git_error = git2::Repository::discover(root).err().unwrap();
        assert!(
            git_error.message().contains(&marker),
            "fixture must reach the Git diagnostic"
        );

        let placement = project_local_placement(root);
        let state = placement.directory().unwrap().as_path();
        std::fs::create_dir_all(state).unwrap();
        std::fs::write(state.join(INDEX_FILENAME), [CURRENT_VERSION as u8 - 1]).unwrap();
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.reopen().unwrap())
            .with_ansi(false)
            .without_time()
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            assert!(super::load_snapshot(root, &placement).is_none());
        });
        let startup = std::fs::read_to_string(log.path()).unwrap();
        assert!(startup.contains("prior-format snapshot quarantine failed"));

        let server = SymForgeServer::new_with_state_placement(
            LiveIndex::empty(),
            "fixture".to_string(),
            Arc::new(parking_lot::Mutex::new(
                crate::watcher::WatcherInfo::default(),
            )),
            Some(root.to_path_buf()),
            Some(placement),
            None,
        );
        let health = server.health(Parameters(HealthInput::default())).await;
        let compact = server.health_compact().await;
        assert!(health.contains("snapshot_quarantine_refused"));
        assert!(compact.contains("snapshot_quarantine_refused"));
        assert_eq!(
            [
                startup.contains(&marker),
                health.contains(&marker),
                compact.contains(&marker),
            ],
            [false; 3]
        );
        for report in [&startup, &health, &compact] {
            assert!(report.contains("repository_discovery_failed"));
            assert!(report.contains("destination=directory"));
        }
    }

    #[test]
    fn checkpoint_refreshes_git_index_once_per_phase_and_rechecks_before_rename() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repository = git2::Repository::init(root).unwrap();
        set_empty_global_excludes(&repository, root);
        let source = format!("pub fn probe_{}() {{}}\n", std::process::id());
        std::fs::write(root.join("lib.rs"), source).unwrap();
        let mut git_index = repository.index().unwrap();
        git_index.add_path(Path::new("lib.rs")).unwrap();
        git_index.write().unwrap();
        let placement = project_local_placement(root);
        let shared = LiveIndex::load_for_state_placement(root, &placement).unwrap();
        let (first, loads) = crate::gitignore_hygiene::count_raw_write_index_loads(|| {
            super::checkpoint_shared_index(&shared, root, &placement)
        });
        let first = first.unwrap();
        let previous = crate::hash::digest(&std::fs::read(&first.path).unwrap());

        super::BEFORE_PERSIST_RENAME.set(Some(|temp| {
            let repo = git2::Repository::discover(temp.parent().unwrap()).unwrap();
            let workdir = dunce::canonicalize(repo.workdir().unwrap()).unwrap();
            let temp = dunce::canonicalize(temp).unwrap();
            let relative = temp.strip_prefix(workdir).unwrap();
            let mut index = repo.index().unwrap();
            index.add_path(relative).unwrap();
            index.write().unwrap();
        }));
        let second = super::checkpoint_shared_index(&shared, root, &placement);
        assert!(super::BEFORE_PERSIST_RENAME.take().is_none());
        assert_git_stageability_refusal(second);
        assert_eq!(
            crate::hash::digest(&std::fs::read(&first.path).unwrap()),
            previous
        );
        assert_eq!(loads, 3);
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn checkpoint_verification_refuses_missing_or_replaced_written_snapshot() {
        use crate::protocol::SymForgeServer;
        use crate::protocol::tools::CheckpointNowInput;
        use rmcp::handler::server::wrapper::Parameters;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let source = format!("pub fn probe_{}() {{}}\n", std::process::id());
        std::fs::write(root.join("lib.rs"), source).unwrap();
        let placement = project_local_placement(root);
        let index = LiveIndex::load_for_state_placement(root, &placement).unwrap();
        let team = export_artifact_legacy(&index.read(), root).unwrap();
        let state = placement.directory().unwrap().as_path();
        let active = std::fs::canonicalize(state).unwrap().join(INDEX_FILENAME);
        assert!(super::load_snapshot(root, &placement).is_some());
        assert!(!active.exists());

        let server = SymForgeServer::new_with_state_placement(
            index,
            "fixture".to_string(),
            Arc::new(parking_lot::Mutex::new(
                crate::watcher::WatcherInfo::default(),
            )),
            Some(root.to_path_buf()),
            Some(placement),
            None,
        );
        let mutations: [fn(&Path); 2] = [
            |path| std::fs::remove_file(path).unwrap(),
            |path| {
                let mut other = decode_snapshot(&std::fs::read(path).unwrap()).unwrap();
                other.code_signals.computed_for_content_generation += 1;
                std::fs::write(path, encode_snapshot(&other).unwrap()).unwrap();
            },
        ];
        let mut rejected = Vec::new();
        for mutate in mutations {
            super::TEST_MUTATE_WRITTEN_SNAPSHOT
                .lock()
                .insert(active.clone(), mutate);
            let receipt = server
                .checkpoint_now(Parameters(CheckpointNowInput {
                    verify_after_write: Some(true),
                    export_artifact: None,
                }))
                .await;
            assert!(
                !super::TEST_MUTATE_WRITTEN_SNAPSHOT
                    .lock()
                    .contains_key(&active)
            );
            rejected.push(receipt.contains("checkpoint verification failed"));
        }
        assert!(team.path.is_file());
        assert_eq!(rejected, [true; 2]);
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn checkpoint_verification_rejects_dismissal_store_drift() {
        use crate::protocol::SymForgeServer;
        use crate::protocol::tools::CheckpointNowInput;
        use rmcp::handler::server::wrapper::Parameters;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("lib.rs"), "pub fn probe() {}\n").unwrap();
        let placement = project_local_placement(root);
        let index = LiveIndex::load_for_state_placement(root, &placement).unwrap();
        let server = SymForgeServer::new_with_state_placement(
            index,
            "fixture".to_string(),
            Arc::new(parking_lot::Mutex::new(
                crate::watcher::WatcherInfo::default(),
            )),
            Some(root.to_path_buf()),
            Some(placement.clone()),
            None,
        );
        std::fs::create_dir_all(placement.directory().unwrap().as_path()).unwrap();
        let active = std::fs::canonicalize(placement.directory().unwrap().as_path())
            .unwrap()
            .join(INDEX_FILENAME);
        super::TEST_MUTATE_WRITTEN_SNAPSHOT
            .lock()
            .insert(active.clone(), |path| {
                std::fs::write(
                    path.parent().unwrap().join("secret-dismissals.json"),
                    b"changed",
                )
                .unwrap();
            });

        let receipt = server
            .checkpoint_now(Parameters(CheckpointNowInput {
                verify_after_write: Some(true),
                export_artifact: None,
            }))
            .await;

        assert!(
            !super::TEST_MUTATE_WRITTEN_SNAPSHOT
                .lock()
                .contains_key(&active)
        );
        assert!(
            receipt.contains("checkpoint verification failed"),
            "a snapshot incompatible with the current dismissal store must fail verification: {receipt}"
        );
        assert!(
            super::load_snapshot(root, &placement).is_none(),
            "the same written bytes must fail the real restore compatibility path"
        );
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn checkpoint_verification_quarantines_rejected_snapshot_immediately() {
        use crate::live_index::store::IndexLoadSource;
        use crate::protocol::SymForgeServer;
        use crate::protocol::tools::CheckpointNowInput;
        use rmcp::handler::server::wrapper::Parameters;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let source = "pub fn ix25_rejected_snapshot_probe() -> i32 { 25 }\n";
        std::fs::write(root.join("lib.rs"), source).unwrap();
        let placement = project_local_placement(root);
        let index = LiveIndex::load_for_state_placement(root, &placement).unwrap();
        let server = SymForgeServer::new_with_state_placement(
            index,
            "fixture".to_string(),
            Arc::new(parking_lot::Mutex::new(
                crate::watcher::WatcherInfo::default(),
            )),
            Some(root.to_path_buf()),
            Some(placement.clone()),
            None,
        );
        let state = placement.directory().unwrap().as_path();
        std::fs::create_dir_all(state).unwrap();
        let active = std::fs::canonicalize(state).unwrap().join(INDEX_FILENAME);
        let store = active.parent().unwrap().join("secret-dismissals.json");
        super::TEST_MUTATE_WRITTEN_SNAPSHOT
            .lock()
            .insert(active.clone(), |path| {
                std::fs::write(
                    path.parent().unwrap().join("secret-dismissals.json"),
                    b"{\"records\":[]}",
                )
                .unwrap();
            });

        let receipt = server
            .checkpoint_now(Parameters(CheckpointNowInput {
                verify_after_write: Some(true),
                export_artifact: None,
            }))
            .await;

        assert!(
            !super::TEST_MUTATE_WRITTEN_SNAPSHOT
                .lock()
                .contains_key(&active)
        );
        assert!(
            receipt.contains("checkpoint verification failed"),
            "snapshot verification must fail for the changed dismissal store: {receipt}"
        );

        // The rejected snapshot must be quarantined at once, not left at the
        // active restore path for a later process to restore.
        let quarantine_dir = active
            .parent()
            .unwrap()
            .join("quarantine")
            .join("index-snapshots");
        let entries: Vec<PathBuf> = std::fs::read_dir(&quarantine_dir)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default();
        let quarantine_bins: Vec<PathBuf> = entries
            .iter()
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("bin"))
            .cloned()
            .collect();
        let quarantine_meta: Vec<PathBuf> = entries
            .iter()
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .cloned()
            .collect();
        assert!(
            !active.exists(),
            "a snapshot rejected by checkpoint verification must not remain at the active restore path {}; quarantine entries={entries:?}",
            active.display()
        );
        assert_eq!(
            quarantine_bins.len(),
            1,
            "failed verification must quarantine exactly one rejected snapshot: {entries:?}"
        );
        assert_eq!(
            quarantine_meta.len(),
            1,
            "failed verification must write matching quarantine metadata: {entries:?}"
        );
        let quarantined_bytes = std::fs::read(&quarantine_bins[0]).unwrap();
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&quarantine_meta[0]).unwrap()).unwrap();
        assert_eq!(
            metadata["sha256"].as_str(),
            Some(crate::hash::digest_hex(&quarantined_bytes).as_str()),
            "quarantine metadata sha256 must bind the quarantined bytes"
        );
        assert_eq!(
            metadata["bytes"].as_u64(),
            Some(quarantined_bytes.len() as u64),
            "quarantine metadata bytes must match the quarantined copy"
        );
        assert!(
            metadata["source_path"]
                .as_str()
                .is_some_and(|path| path.ends_with("index.bin")),
            "quarantine metadata must name the active snapshot source: {metadata}"
        );
        assert!(
            metadata["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "quarantine metadata must record a reason: {metadata}"
        );
        assert!(
            metadata["detail"]
                .as_str()
                .is_some_and(|detail| !detail.is_empty()),
            "quarantine metadata must record a detail: {metadata}"
        );

        // Restore the original compatible dismissal state (the store did not
        // exist before the write). A fresh load must cold-load from source and
        // must not restore the rejected snapshot.
        std::fs::remove_file(&store).unwrap();
        assert!(
            super::load_snapshot(root, &placement).is_none(),
            "a rejected snapshot must not become a valid restore source once compatibility returns"
        );
        assert!(
            !active.exists(),
            "fresh restore must not find an active rejected snapshot"
        );
        let fresh = LiveIndex::load_for_state_placement(root, &placement)
            .expect("cold load after rejected snapshot");
        {
            let live = fresh.read();
            assert_ne!(
                live.load_source(),
                IndexLoadSource::SnapshotRestore,
                "fresh cold load must not restore the rejected snapshot"
            );
            assert!(live.get_file("lib.rs").is_some());
        }
    }

    #[cfg(feature = "server")]
    fn ix25_server_fixture(
        source: &str,
    ) -> (
        TempDir,
        StatePlacement,
        PathBuf,
        PathBuf,
        crate::protocol::SymForgeServer,
    ) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("lib.rs"), source).unwrap();
        let placement = project_local_placement(root);
        let index = LiveIndex::load_for_state_placement(root, &placement).unwrap();
        let server = crate::protocol::SymForgeServer::new_with_state_placement(
            index,
            "fixture".to_string(),
            Arc::new(parking_lot::Mutex::new(
                crate::watcher::WatcherInfo::default(),
            )),
            Some(root.to_path_buf()),
            Some(placement.clone()),
            None,
        );
        let state = placement.directory().unwrap().as_path();
        std::fs::create_dir_all(state).unwrap();
        let active = std::fs::canonicalize(state).unwrap().join(INDEX_FILENAME);
        let store = active.parent().unwrap().join("secret-dismissals.json");
        (tmp, placement, active, store, server)
    }

    #[cfg(feature = "server")]
    async fn ix25_checkpoint(server: &crate::protocol::SymForgeServer) -> String {
        use crate::protocol::tools::CheckpointNowInput;
        use rmcp::handler::server::wrapper::Parameters;
        server
            .checkpoint_now(Parameters(CheckpointNowInput {
                verify_after_write: Some(true),
                export_artifact: None,
            }))
            .await
    }

    #[cfg(feature = "server")]
    fn ix25_rejected_marker_path(active: &Path) -> PathBuf {
        active.parent().unwrap().join("index.bin.rejected")
    }

    #[cfg(feature = "server")]
    fn ix25_read_marker(active: &Path) -> serde_json::Value {
        let marker_path = ix25_rejected_marker_path(active);
        let bytes = std::fs::read(&marker_path).unwrap_or_else(|error| {
            panic!("reading rejected marker {}: {error}", marker_path.display())
        });
        serde_json::from_slice(&bytes).expect("rejected marker must be JSON")
    }

    #[cfg(feature = "server")]
    fn ix25_quarantine_paths(active: &Path, extension: &str) -> Vec<PathBuf> {
        let dir = active
            .parent()
            .unwrap()
            .join("quarantine")
            .join("index-snapshots");
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some(extension))
                    .collect()
            })
            .unwrap_or_default();
        paths.sort();
        paths
    }

    #[cfg(feature = "server")]
    fn ix25_drift_store_hook(path: &Path) {
        std::fs::write(
            path.parent().unwrap().join("secret-dismissals.json"),
            b"{\"records\":[]}",
        )
        .unwrap();
    }

    #[cfg(feature = "server")]
    fn ix25_block_active_hook(path: &Path) {
        let holding = path.parent().unwrap().join("rejected-active.bin");
        std::fs::write(&holding, std::fs::read(path).unwrap()).unwrap();
        ix25_drift_store_hook(path);
        std::fs::remove_file(path).unwrap();
        std::fs::create_dir(path).unwrap();
    }

    #[cfg(feature = "server")]
    fn ix25_restore_rejected_active(active: &Path) -> Vec<u8> {
        let holding = active.parent().unwrap().join("rejected-active.bin");
        let rejected = std::fs::read(&holding).expect("hook must preserve rejected active bytes");
        if active.is_dir() {
            std::fs::remove_dir(active).unwrap();
        } else if active.exists() {
            std::fs::remove_file(active).unwrap();
        }
        std::fs::rename(&holding, active).unwrap();
        rejected
    }

    #[cfg(feature = "server")]
    fn ix25_assert_cold_load(root: &Path, placement: &StatePlacement) {
        let fresh = LiveIndex::load_for_state_placement(root, placement)
            .expect("cold load after rejected snapshot");
        let live = fresh.read();
        assert_ne!(
            live.load_source(),
            IndexLoadSource::SnapshotRestore,
            "fresh cold load must not restore the rejected snapshot"
        );
        assert!(
            live.get_file("lib.rs").is_some(),
            "fresh cold load must index the source file"
        );
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn checkpoint_rejection_removes_active_when_quarantine_copy_fails() {
        let (tmp, placement, active, store, server) =
            ix25_server_fixture("pub fn ix25_quarantine_dir_failure() -> i32 { 1 }\n");
        let root = tmp.path();
        let quarantine = active.parent().unwrap().join("quarantine");
        std::fs::write(&quarantine, b"blocked quarantine directory").unwrap();
        super::TEST_MUTATE_WRITTEN_SNAPSHOT
            .lock()
            .insert(active.clone(), ix25_drift_store_hook);

        let receipt = ix25_checkpoint(&server).await;

        assert!(
            !super::TEST_MUTATE_WRITTEN_SNAPSHOT
                .lock()
                .contains_key(&active)
        );
        assert!(
            receipt.contains("checkpoint verification failed"),
            "quarantine failure must still report verification rejection: {receipt}"
        );
        assert!(
            receipt.contains("quarantining rejected snapshot failed"),
            "receipt must report the failed quarantine copy: {receipt}"
        );
        assert!(
            receipt.contains("active rejected snapshot removed"),
            "receipt must report that active removal still succeeded: {receipt}"
        );
        assert!(
            !active.exists(),
            "active rejected snapshot must still be removed when quarantine copy fails: {receipt}"
        );
        assert!(
            !ix25_rejected_marker_path(&active).exists(),
            "no rejection marker is needed after active removal succeeds"
        );
        assert!(
            quarantine.is_file(),
            "fixture quarantine obstruction must remain"
        );
        std::fs::remove_file(&store).unwrap();
        assert!(
            super::load_snapshot(root, &placement).is_none(),
            "removed rejected snapshot must not become restorable after compatibility returns"
        );
        ix25_assert_cold_load(root, &placement);
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn checkpoint_rejection_keeps_marker_when_active_cannot_be_removed() {
        let (tmp, placement, active, store, server) =
            ix25_server_fixture("pub fn ix25_active_removal_failure() -> i32 { 2 }\n");
        let root = tmp.path();
        super::TEST_MUTATE_WRITTEN_SNAPSHOT
            .lock()
            .insert(active.clone(), ix25_block_active_hook);

        let receipt = ix25_checkpoint(&server).await;

        assert!(
            !super::TEST_MUTATE_WRITTEN_SNAPSHOT
                .lock()
                .contains_key(&active)
        );
        assert!(
            receipt.contains("checkpoint verification failed"),
            "active removal failure must still report verification rejection: {receipt}"
        );
        assert!(
            receipt.contains("rejected snapshot quarantined at"),
            "receipt must report the successful quarantine copy: {receipt}"
        );
        assert!(
            receipt.contains("could not confirm active snapshot removal"),
            "receipt must report the active snapshot could not be removed: {receipt}"
        );
        assert!(
            receipt.contains("refuses future restores of these exact bytes"),
            "receipt must report the durable rejection marker protects future restores: {receipt}"
        );

        let quarantine_bins = ix25_quarantine_paths(&active, "bin");
        let quarantine_meta = ix25_quarantine_paths(&active, "json");
        assert_eq!(
            quarantine_bins.len(),
            1,
            "one quarantine copy expected: {quarantine_bins:?}"
        );
        assert_eq!(
            quarantine_meta.len(),
            1,
            "one quarantine metadata expected: {quarantine_meta:?}"
        );
        let quarantined_bytes = std::fs::read(&quarantine_bins[0]).unwrap();
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&quarantine_meta[0]).unwrap()).unwrap();
        assert_eq!(
            metadata["sha256"].as_str(),
            Some(crate::hash::digest_hex(&quarantined_bytes).as_str()),
            "quarantine metadata must bind the quarantined bytes"
        );

        assert!(
            ix25_rejected_marker_path(&active).is_file(),
            "active removal failure must persist a rejection marker at {}",
            ix25_rejected_marker_path(&active).display()
        );
        let marker = ix25_read_marker(&active);
        assert_eq!(
            marker["sha256"].as_str(),
            Some(crate::hash::digest_hex(&quarantined_bytes).as_str()),
            "marker must bind the exact rejected SHA-256: {marker}"
        );
        assert_eq!(
            marker["bytes"].as_u64(),
            Some(quarantined_bytes.len() as u64),
            "marker byte count must match the rejected bytes: {marker}"
        );
        assert!(
            marker["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "marker must record a reason: {marker}"
        );
        assert!(
            marker["detail"]
                .as_str()
                .is_some_and(|detail| !detail.is_empty()),
            "marker must record a detail: {marker}"
        );
        assert!(
            marker["source_path"]
                .as_str()
                .is_some_and(|path| path.ends_with("index.bin")),
            "marker must name its active snapshot source: {marker}"
        );

        std::fs::remove_file(&store).unwrap();
        let rejected = ix25_restore_rejected_active(&active);
        assert_eq!(rejected, quarantined_bytes);
        assert!(
            super::load_snapshot(root, &placement).is_none(),
            "marker must reject the exact rejected bytes after compatibility is restored"
        );
        ix25_assert_cold_load(root, &placement);
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn checkpoint_rejection_marker_forces_cold_load_until_good_snapshot_replaces_it() {
        let (tmp, placement, active, store, server) =
            ix25_server_fixture("pub fn ix25_both_fail_snapshot_probe() -> i32 { 3 }\n");
        let root = tmp.path();
        let quarantine = active.parent().unwrap().join("quarantine");
        std::fs::write(&quarantine, b"blocked quarantine directory").unwrap();
        super::TEST_MUTATE_WRITTEN_SNAPSHOT
            .lock()
            .insert(active.clone(), ix25_block_active_hook);

        let receipt = ix25_checkpoint(&server).await;

        assert!(
            !super::TEST_MUTATE_WRITTEN_SNAPSHOT
                .lock()
                .contains_key(&active)
        );
        assert!(
            receipt.contains("checkpoint verification failed"),
            "both-fail rejection must report verification failure: {receipt}"
        );
        assert!(
            receipt.contains("quarantining rejected snapshot failed"),
            "both-fail receipt must report the failed quarantine copy: {receipt}"
        );
        assert!(
            receipt.contains("could not confirm active snapshot removal"),
            "both-fail receipt must report the unconfirmed active snapshot: {receipt}"
        );
        assert!(
            receipt.contains("refuses future restores of these exact bytes"),
            "both-fail receipt must report the durable marker: {receipt}"
        );
        assert!(quarantine.is_file(), "quarantine obstruction must remain");
        assert!(
            ix25_quarantine_paths(&active, "bin").is_empty(),
            "no quarantine copy can exist under the blocked directory"
        );

        std::fs::remove_file(&store).unwrap();
        let rejected = ix25_restore_rejected_active(&active);
        let rejected_hash = crate::hash::digest_hex(&rejected);
        let marker = ix25_read_marker(&active);
        assert_eq!(
            marker["sha256"].as_str(),
            Some(rejected_hash.as_str()),
            "marker must bind the exact rejected bytes even when both cleanup paths failed: {marker}"
        );
        assert!(
            super::load_snapshot(root, &placement).is_none(),
            "marker must enforce a cold load when both quarantine and active removal failed"
        );
        ix25_assert_cold_load(root, &placement);

        // A newer good snapshot must clear the marker and restore normally.
        std::fs::remove_file(&quarantine).unwrap();
        std::fs::write(
            root.join("lib.rs"),
            "pub fn ix25_newer_good_snapshot() -> i32 { 260 }\n",
        )
        .unwrap();
        let newer_index = LiveIndex::load_for_state_placement(root, &placement)
            .expect("cold load of newer source");
        let newer_server = crate::protocol::SymForgeServer::new_with_state_placement(
            newer_index,
            "fixture".to_string(),
            Arc::new(parking_lot::Mutex::new(
                crate::watcher::WatcherInfo::default(),
            )),
            Some(root.to_path_buf()),
            Some(placement.clone()),
            None,
        );
        let good_receipt = ix25_checkpoint(&newer_server).await;
        assert!(
            good_receipt.contains("Checkpoint complete"),
            "newer good snapshot checkpoint must succeed: {good_receipt}"
        );
        assert!(
            !ix25_rejected_marker_path(&active).exists(),
            "saving a good snapshot must clear the rejected marker"
        );
        let newer_bytes = std::fs::read(&active).unwrap();
        assert_ne!(
            crate::hash::digest_hex(&newer_bytes),
            rejected_hash,
            "replacement snapshot bytes must differ from the rejected snapshot"
        );
        let restored = super::load_snapshot(root, &placement)
            .expect("newer good snapshot must load after marker is cleared");
        assert!(
            restored.files.contains_key("lib.rs"),
            "restored snapshot must contain the indexed source"
        );
        let restored_index = super::snapshot_to_live_index(restored, root);
        assert_eq!(
            restored_index.load_source(),
            IndexLoadSource::SnapshotRestore,
            "subsequent load must restore the newer good snapshot"
        );
        assert!(
            restored_index.files.contains_key("lib.rs"),
            "restored snapshot must contain the indexed source file"
        );
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn checkpoint_rejection_reports_marker_write_failure_and_keeps_quarantine() {
        let (tmp, placement, active, store, server) =
            ix25_server_fixture("pub fn ix25_marker_blocked_probe() -> i32 { 4 }\n");
        let root = tmp.path();
        let marker_path = ix25_rejected_marker_path(&active);
        std::fs::create_dir(&marker_path).unwrap();
        super::TEST_MUTATE_WRITTEN_SNAPSHOT
            .lock()
            .insert(active.clone(), ix25_block_active_hook);

        let receipt = ix25_checkpoint(&server).await;

        assert!(
            !super::TEST_MUTATE_WRITTEN_SNAPSHOT
                .lock()
                .contains_key(&active)
        );
        assert!(
            receipt.contains("checkpoint verification failed"),
            "marker-blocked rejection must report verification failure: {receipt}"
        );
        assert!(
            receipt.contains("rejected snapshot quarantined at"),
            "marker-blocked rejection must still report the quarantine copy: {receipt}"
        );
        assert!(
            receipt.contains("could not confirm active snapshot removal"),
            "marker-blocked rejection must report the active snapshot remains: {receipt}"
        );
        assert!(
            receipt.contains("writing rejected snapshot marker at"),
            "receipt must report the marker write path failure: {receipt}"
        );
        assert!(
            receipt.contains("rejected snapshot cannot be marked at rest"),
            "receipt must state the snapshot cannot be marked at rest: {receipt}"
        );
        assert!(
            !receipt.contains("refuses future restores"),
            "receipt must not claim a marker protects restores when marker write failed: {receipt}"
        );

        let quarantine_bins = ix25_quarantine_paths(&active, "bin");
        let quarantine_meta = ix25_quarantine_paths(&active, "json");
        assert_eq!(
            quarantine_bins.len(),
            1,
            "quarantine copy should still be written: {quarantine_bins:?}"
        );
        assert_eq!(
            quarantine_meta.len(),
            1,
            "quarantine metadata should still be written: {quarantine_meta:?}"
        );
        let quarantined_bytes = std::fs::read(&quarantine_bins[0]).unwrap();
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&quarantine_meta[0]).unwrap()).unwrap();
        assert_eq!(
            metadata["sha256"].as_str(),
            Some(crate::hash::digest_hex(&quarantined_bytes).as_str()),
            "quarantine metadata must bind the preserved rejected bytes"
        );
        assert!(
            marker_path.is_dir(),
            "blocked marker path must remain a directory"
        );
        let marker_tmp_leftovers: Vec<PathBuf> = std::fs::read_dir(active.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name().is_some_and(|name| {
                    name.to_string_lossy().starts_with("index.bin.rejected.tmp")
                })
            })
            .collect();
        assert!(
            marker_tmp_leftovers.is_empty(),
            "failed marker write must not leave marker temp files: {marker_tmp_leftovers:?}"
        );

        // Honest gap: the marker was never written, so no at-rest marker can
        // reject these bytes if the blocking directory is later removed. Leave
        // the blocker in place; the unreadable marker path fails closed here.
        std::fs::remove_file(&store).unwrap();
        assert!(
            super::load_snapshot(root, &placement).is_none(),
            "unreadable marker path must not allow a snapshot restore"
        );
        ix25_assert_cold_load(root, &placement);
    }

    #[cfg(all(windows, feature = "server"))]
    static IX25_HELD_ACTIVE_HANDLE: std::sync::LazyLock<parking_lot::Mutex<Option<std::fs::File>>> =
        std::sync::LazyLock::new(|| parking_lot::Mutex::new(None));

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn checkpoint_rejection_without_remove_or_marker_does_not_restore_rejected_snapshot() {
        let (tmp, placement, active, store, server) =
            ix25_server_fixture("pub fn ix25_both_cleanup_paths_fail_probe() -> i32 { 6 }\n");
        let root = tmp.path();
        let marker_path = ix25_rejected_marker_path(&active);
        std::fs::create_dir(&marker_path).unwrap();
        super::TEST_MUTATE_WRITTEN_SNAPSHOT
            .lock()
            .insert(active.clone(), |path| {
                ix25_drift_store_hook(path);
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    const FILE_SHARE_READ: u32 = 0x0000_0001;
                    let handle = std::fs::OpenOptions::new()
                        .read(true)
                        .share_mode(FILE_SHARE_READ)
                        .open(path)
                        .unwrap();
                    *IX25_HELD_ACTIVE_HANDLE.lock() = Some(handle);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let parent = path.parent().unwrap();
                    let mut permissions = std::fs::metadata(parent).unwrap().permissions();
                    permissions.set_mode(0o555);
                    std::fs::set_permissions(parent, permissions).unwrap();
                }
            });

        let receipt = ix25_checkpoint(&server).await;

        assert!(
            !super::TEST_MUTATE_WRITTEN_SNAPSHOT
                .lock()
                .contains_key(&active)
        );
        assert!(
            receipt.contains("checkpoint verification failed"),
            "both-cleanup-failure rejection must report verification failure: {receipt}"
        );
        assert!(
            receipt.contains("active rejected snapshot could not be removed"),
            "rejection must report that active snapshot removal failed: {receipt}"
        );
        assert!(
            receipt.contains("rejected snapshot cannot be marked at rest"),
            "rejection must report that the marker write also failed: {receipt}"
        );

        #[cfg(windows)]
        {
            IX25_HELD_ACTIVE_HANDLE.lock().take();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let parent = active.parent().unwrap();
            let mut permissions = std::fs::metadata(parent).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(parent, permissions).unwrap();
        }
        std::fs::remove_dir(&marker_path).unwrap();
        std::fs::remove_file(&store).unwrap();
        assert!(
            !marker_path.exists(),
            "fixture must leave no rejection marker for the new load"
        );
        assert!(
            active.is_file(),
            "fixture must leave the rejected bytes at the active path {}",
            active.display()
        );

        let restored = super::load_snapshot(root, &placement);
        assert!(
            restored.is_none(),
            "a rejected snapshot that could be neither removed nor marked must not be restored by a new load (restored files: {:?})",
            restored
                .as_ref()
                .map(|snapshot| snapshot.files.keys().cloned().collect::<Vec<_>>())
        );
        ix25_assert_cold_load(root, &placement);
    }

    #[cfg(feature = "server")]
    #[test]
    fn rejected_snapshot_marker_rejects_matching_bytes_and_accepts_different_newer_bytes() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("lib.rs"),
            "pub fn ix25_marker_load_probe() -> i32 { 5 }\n",
        )
        .unwrap();
        let placement = project_local_placement(root);
        let shared = LiveIndex::load_for_state_placement(root, &placement).unwrap();
        let report = super::checkpoint_shared_index(&shared, root, &placement)
            .expect("seed snapshot for marker load test");
        assert!(report.path.is_file());
        let active = std::fs::canonicalize(placement.directory().unwrap().as_path())
            .unwrap()
            .join(INDEX_FILENAME);
        let rejected = std::fs::read(&active).unwrap();
        let marker_path = ix25_rejected_marker_path(&active);
        let marker = serde_json::json!({
            "source_path": active.to_string_lossy(),
            "reason": "test-rejected",
            "detail": "fixture",
            "sha256": crate::hash::digest_hex(&rejected),
            "bytes": rejected.len(),
        });
        std::fs::write(&marker_path, serde_json::to_vec_pretty(&marker).unwrap()).unwrap();

        assert!(
            super::load_snapshot(root, &placement).is_none(),
            "load_snapshot must reject active bytes matching the marker sha256"
        );
        assert!(
            marker_path.is_file(),
            "rejected load must leave the marker in place"
        );
        assert_eq!(
            std::fs::read(&active).unwrap(),
            rejected,
            "rejected load must leave active bytes unchanged"
        );

        let mut newer = super::decode_snapshot(&rejected).unwrap();
        newer.code_signals.computed_for_content_generation += 1;
        let newer_bytes = super::encode_snapshot(&newer).unwrap();
        assert_ne!(newer_bytes, rejected, "newer snapshot bytes must differ");
        std::fs::write(&active, &newer_bytes).unwrap();
        let restored = super::load_snapshot(root, &placement).expect(
            "different newer snapshot bytes must be accepted while marker names older bytes",
        );
        assert_eq!(
            restored.code_signals.computed_for_content_generation,
            newer.code_signals.computed_for_content_generation
        );
        let restored_index = super::snapshot_to_live_index(restored, root);
        assert_eq!(
            restored_index.load_source(),
            IndexLoadSource::SnapshotRestore,
            "different newer bytes must load as a snapshot restore"
        );
        assert!(
            restored_index.files.contains_key("lib.rs"),
            "restored snapshot must contain the indexed source file"
        );
    }

    #[test]
    fn checkpoint_git_stageability_refuses_visible_missing_snapshot() {
        let dir = tempfile::TempDir::new().expect("fixture root");
        std::fs::write(dir.path().join("lib.rs"), "pub fn seeded() {}\n").expect("seed file");
        std::fs::create_dir_all(dir.path().join(".symforge")).expect("state directory");
        std::fs::write(dir.path().join(".symforge/.gitignore"), b"")
            .expect("empty state ignore file");
        let repository = git2::Repository::init(dir.path()).expect("init git repository");
        set_empty_global_excludes(&repository, dir.path());
        assert!(
            !repository
                .status_should_ignore(std::path::Path::new(".symforge/index.bin"))
                .expect("query final ignore status")
        );
        assert!(
            !repository
                .status_should_ignore(std::path::Path::new(".symforge/index.bin.tmp.probe"))
                .expect("query temp ignore status")
        );
        let placement = project_local_placement(dir.path());
        let shared = crate::live_index::LiveIndex::load_for_state_placement(dir.path(), &placement)
            .expect("rooted load");
        assert!(!dir.path().join(".symforge/index.bin").exists());

        assert_git_stageability_refusal(super::checkpoint_shared_index(
            &shared,
            dir.path(),
            &placement,
        ));
        assert_no_checkpoint_artifacts(dir.path());
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn empty_project_state_ignore_uses_private_checkpoint_and_restore() {
        use crate::protocol::SymForgeServer;
        use crate::protocol::tools::CheckpointNowInput;
        use rmcp::handler::server::wrapper::Parameters;

        let project = TempDir::new().unwrap();
        let storage = TempDir::new().unwrap();
        let root = project.path();
        let repository = git2::Repository::init(root).unwrap();
        set_empty_global_excludes(&repository, root);
        let source = format!("pub fn probe_{}() {{}}\n", std::process::id());
        std::fs::write(root.join("lib.rs"), source).unwrap();
        let local = root.join(".symforge");
        std::fs::create_dir(&local).unwrap();
        std::fs::File::create(local.join(".gitignore")).unwrap();

        let binding = artifact_binding(root, SourceAccessMode::NormalProject);
        let private = storage.path().join("project");
        let resolve = || {
            crate::discovery::resolve_state_placement_with(
                &binding,
                Some(private.clone()),
                |directory| std::fs::create_dir_all(directory).map_err(|_| AccessErrorKind::Other),
            )
        };
        let placement = resolve();
        let index = LiveIndex::load_for_state_placement(root, &placement).unwrap();
        let server = SymForgeServer::new_with_state_placement(
            index,
            "fixture".to_string(),
            Arc::new(parking_lot::Mutex::new(
                crate::watcher::WatcherInfo::default(),
            )),
            Some(root.to_path_buf()),
            Some(placement.clone()),
            None,
        );

        let receipt = server
            .checkpoint_now(Parameters(CheckpointNowInput {
                verify_after_write: Some(true),
                export_artifact: None,
            }))
            .await;
        assert!(
            receipt.starts_with("Checkpoint complete"),
            "the private checkpoint must verify"
        );
        assert!(matches!(placement, StatePlacement::UserLocal { .. }));
        assert!(private.join(INDEX_FILENAME).is_file());
        assert!(!local.join(INDEX_FILENAME).exists());
        assert_eq!(
            std::fs::metadata(local.join(".gitignore")).unwrap().len(),
            0
        );
        assert!(super::load_snapshot(root, &resolve()).is_some());
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn ignored_project_state_with_empty_local_ignore_keeps_project_checkpoint() {
        use crate::protocol::SymForgeServer;
        use crate::protocol::tools::CheckpointNowInput;
        use rmcp::handler::server::wrapper::Parameters;

        let project = TempDir::new().unwrap();
        let storage = TempDir::new().unwrap();
        let binding = artifact_binding(project.path(), SourceAccessMode::NormalProject);
        let root = binding.canonical_root.as_path();
        let repository = git2::Repository::init(root).unwrap();
        set_empty_global_excludes(&repository, root);
        std::fs::write(root.join(".gitignore"), "/.symforge/\n").unwrap();
        std::fs::write(root.join("lib.rs"), "pub fn probe() {}\n").unwrap();
        let local = root.join(".symforge");
        std::fs::create_dir(&local).unwrap();
        std::fs::File::create(local.join(".gitignore")).unwrap();
        let private = storage.path().join("project");
        let original = project_local_placement(root);
        let index = LiveIndex::load_for_state_placement(root, &original).unwrap();
        super::checkpoint_shared_index(&index, root, &original).unwrap();
        let placement = crate::discovery::resolve_state_placement_with(
            &binding,
            Some(private.clone()),
            |directory| std::fs::create_dir_all(directory).map_err(|_| AccessErrorKind::Other),
        );
        assert_eq!(placement, original);
        assert!(super::load_snapshot(root, &placement).is_some());
        let server = SymForgeServer::new_with_state_placement(
            index,
            "fixture".to_string(),
            Arc::new(parking_lot::Mutex::new(
                crate::watcher::WatcherInfo::default(),
            )),
            Some(root.to_path_buf()),
            Some(placement.clone()),
            None,
        );

        let receipt = server
            .checkpoint_now(Parameters(CheckpointNowInput {
                verify_after_write: Some(true),
                export_artifact: Some(true),
            }))
            .await;

        assert!(receipt.starts_with("Checkpoint complete"), "{receipt}");
        assert!(local.join(INDEX_FILENAME).is_file());
        assert!(local.join("index.bin.zst").is_file());
        assert!(!private.join(INDEX_FILENAME).exists());
        assert!(super::load_snapshot(root, &placement).is_some());
    }

    #[test]
    fn checkpoint_git_stageability_refuses_ignored_tracked_snapshot() {
        let dir = tempfile::TempDir::new().expect("fixture root");
        std::fs::write(dir.path().join("lib.rs"), "pub fn seeded() {}\n").expect("seed file");
        std::fs::create_dir_all(dir.path().join(".symforge")).expect("state directory");
        std::fs::write(dir.path().join(".symforge/.gitignore"), b"")
            .expect("empty state ignore file");
        std::fs::write(dir.path().join(".gitignore"), "/.symforge/\n")
            .expect("ignore state directory");
        let repository = git2::Repository::init(dir.path()).expect("init git repository");
        set_empty_global_excludes(&repository, dir.path());
        assert!(
            repository
                .status_should_ignore(std::path::Path::new(".symforge/index.bin"))
                .expect("query tracked snapshot ignore status")
        );
        let placement = project_local_placement(dir.path());
        let shared = crate::live_index::LiveIndex::load_for_state_placement(dir.path(), &placement)
            .expect("rooted load");
        super::checkpoint_shared_index(&shared, dir.path(), &placement)
            .expect("ignored missing snapshot can be initialized");
        let snapshot = dir.path().join(".symforge/index.bin");
        let valid_bytes = std::fs::read(&snapshot).expect("valid snapshot exists");
        assert!(super::load_snapshot(dir.path(), &placement).is_some());
        let mut index = repository.index().expect("repository index");
        index
            .add_path(std::path::Path::new(".symforge/index.bin"))
            .expect("stage ignored snapshot");
        index.write().expect("write repository index");

        assert_git_stageability_refusal(super::checkpoint_shared_index(
            &shared,
            dir.path(),
            &placement,
        ));
        assert!(valid_bytes == std::fs::read(&snapshot).expect("snapshot remains"));
        let has_tmp = std::fs::read_dir(dir.path().join(".symforge"))
            .expect("state directory exists")
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("index.bin.tmp")
            });
        assert!(!has_tmp, "checkpoint temp files must not be written");
        let quarantine = dir.path().join(".symforge/quarantine/index-snapshots");
        assert!(!quarantine.exists());

        let corrupt_bytes = b"tracked corrupt snapshot";
        std::fs::write(&snapshot, corrupt_bytes).expect("corrupt tracked snapshot");
        assert_git_stageability_refusal(super::checkpoint_shared_index(
            &shared,
            dir.path(),
            &placement,
        ));
        assert!(
            corrupt_bytes.as_slice()
                == std::fs::read(&snapshot)
                    .expect("snapshot remains")
                    .as_slice()
        );
        assert!(!quarantine.exists());
    }

    #[test]
    fn checkpoint_git_stageability_refuses_visible_temp_path() {
        let dir = tempfile::TempDir::new().expect("fixture root");
        std::fs::write(dir.path().join("lib.rs"), "pub fn seeded() {}\n").expect("seed file");
        std::fs::create_dir_all(dir.path().join(".symforge")).expect("state directory");
        std::fs::write(dir.path().join(".symforge/.gitignore"), b"")
            .expect("empty state ignore file");
        std::fs::write(dir.path().join(".gitignore"), "/.symforge/index.bin\n")
            .expect("ignore final snapshot only");
        let repository = git2::Repository::init(dir.path()).expect("init git repository");
        set_empty_global_excludes(&repository, dir.path());
        assert!(
            repository
                .status_should_ignore(std::path::Path::new(".symforge/index.bin"))
                .expect("query final ignore status")
        );
        assert!(
            !repository
                .status_should_ignore(std::path::Path::new(".symforge/index.bin.tmp.probe"))
                .expect("query temp ignore status")
        );
        let placement = project_local_placement(dir.path());
        let shared = crate::live_index::LiveIndex::load_for_state_placement(dir.path(), &placement)
            .expect("rooted load");
        let snapshot = dir.path().join(".symforge/index.bin");
        let corrupt_bytes = b"ignored corrupt snapshot";
        std::fs::write(&snapshot, corrupt_bytes).expect("corrupt ignored snapshot");

        assert_git_stageability_refusal(super::checkpoint_shared_index(
            &shared,
            dir.path(),
            &placement,
        ));
        assert!(
            corrupt_bytes.as_slice()
                == std::fs::read(&snapshot)
                    .expect("snapshot remains")
                    .as_slice()
        );
        let has_tmp = std::fs::read_dir(dir.path().join(".symforge"))
            .expect("state directory exists")
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("index.bin.tmp")
            });
        assert!(!has_tmp, "checkpoint temp files must not be written");
        assert!(
            !dir.path()
                .join(".symforge/quarantine/index-snapshots")
                .exists()
        );
    }

    #[test]
    fn checkpoint_git_stageability_refuses_stageable_quarantine_path() {
        let dir = tempfile::TempDir::new().expect("fixture root");
        std::fs::write(dir.path().join("lib.rs"), "pub fn seeded() {}\n").expect("seed file");
        std::fs::create_dir_all(dir.path().join(".symforge")).expect("state directory");
        std::fs::write(
            dir.path().join(".symforge/.gitignore"),
            "index.bin\nindex.bin.tmp.*\n!quarantine/\n",
        )
        .expect("ignore snapshot and temp, expose quarantine");
        let repository = git2::Repository::init(dir.path()).expect("init git repository");
        set_empty_global_excludes(&repository, dir.path());
        assert!(
            repository
                .status_should_ignore(std::path::Path::new(".symforge/index.bin"))
                .expect("query final ignore status")
        );
        assert!(
            repository
                .status_should_ignore(std::path::Path::new(".symforge/index.bin.tmp.probe"))
                .expect("query temp ignore status")
        );
        assert!(
            !repository
                .status_should_ignore(std::path::Path::new(
                    ".symforge/quarantine/index-snapshots/probe.bin"
                ))
                .expect("query quarantine ignore status")
        );
        let placement = project_local_placement(dir.path());
        let shared = crate::live_index::LiveIndex::load_for_state_placement(dir.path(), &placement)
            .expect("rooted load");
        let snapshot = dir.path().join(".symforge/index.bin");
        let corrupt_bytes = b"ignored corrupt snapshot";
        std::fs::write(&snapshot, corrupt_bytes).expect("corrupt ignored snapshot");

        assert_git_stageability_refusal(super::checkpoint_shared_index(
            &shared,
            dir.path(),
            &placement,
        ));
        let marker = dir.path().join(".symforge/index.bin.rejected");
        assert!(
            !snapshot.exists() || marker.is_file(),
            "rejected active snapshot must be removed despite quarantine refusal, or protected by a rejection marker if removal fails"
        );
        if snapshot.exists() {
            assert_eq!(
                std::fs::read(&snapshot)
                    .expect("remaining snapshot readable")
                    .as_slice(),
                corrupt_bytes.as_slice(),
                "only the rejected bytes may remain when active removal fails"
            );
        } else {
            assert!(
                !marker.exists(),
                "removed active snapshot must not leave a rejection marker"
            );
        }
        let quarantine = dir.path().join(".symforge/quarantine/index-snapshots");
        assert!(
            !std::fs::read_dir(quarantine)
                .expect("quarantine directory exists")
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().ends_with(".bin"))
        );
    }

    #[test]
    fn checkpoint_git_stageability_allows_non_git_destination() {
        let dir = tempfile::TempDir::new().expect("fixture root");
        std::fs::write(dir.path().join("lib.rs"), "pub fn seeded() {}\n").expect("seed file");
        std::fs::create_dir_all(dir.path().join(".symforge")).expect("state directory");
        std::fs::write(dir.path().join(".symforge/.gitignore"), b"")
            .expect("empty state ignore file");
        let placement = project_local_placement(dir.path());
        let shared = crate::live_index::LiveIndex::load_for_state_placement(dir.path(), &placement)
            .expect("rooted load");

        super::checkpoint_shared_index(&shared, dir.path(), &placement)
            .expect("non-Git destination can be checkpointed");
        assert!(dir.path().join(".symforge/index.bin").exists());
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn project_local_placement(project_root: &Path) -> StatePlacement {
        StatePlacement::ProjectLocal {
            directory: ProjectStateDir::new(project_root.join(".symforge")),
        }
    }

    fn artifact_binding(project_root: &Path, access_mode: SourceAccessMode) -> RootBinding {
        let canonical_root = dunce::canonicalize(project_root).expect("canonical project root");
        RootBinding {
            source: RootCandidateSource::ExplicitIndexFolder,
            root_id: crate::discovery::project_id_for_canonical_root(&canonical_root),
            canonical_root,
            access_mode,
        }
    }

    fn export_artifact_legacy(
        index: &LiveIndex,
        project_root: &Path,
    ) -> anyhow::Result<ArtifactExportReport> {
        let binding = artifact_binding(project_root, SourceAccessMode::NormalProject);
        super::export_artifact(
            index,
            &binding.canonical_root,
            binding.access_mode,
            &project_local_placement(&binding.canonical_root),
            &CapabilityStatus::Available,
        )
    }

    fn assert_no_team_artifact_mutation(project_root: &Path) {
        assert!(!project_root.join(".symforge/index.bin.zst").exists());
        assert!(!project_root.join(".symforge/artifact.json").exists());
        assert!(!project_root.join(".gitattributes").exists());
    }

    // Existing snapshot unit cases intentionally exercise the project-local
    // variant. Keep their concise call shape test-only while production APIs
    // require an explicit typed placement.
    fn serialize_index_with_placement(
        index: &LiveIndex,
        project_root: &Path,
        state_placement: &StatePlacement,
    ) -> anyhow::Result<()> {
        let snapshot_input = super::capture_snapshot_build_input(index);
        super::serialize_captured_snapshot(snapshot_input, project_root, state_placement, false)
            .map(|_| ())
    }

    fn serialize_index(index: &LiveIndex, project_root: &Path) -> anyhow::Result<()> {
        serialize_index_with_placement(index, project_root, &project_local_placement(project_root))
    }

    fn load_snapshot(project_root: &Path) -> Option<IndexSnapshot> {
        super::load_snapshot(project_root, &project_local_placement(project_root))
    }

    fn reset_snapshot_state(project_root: &Path) -> anyhow::Result<SnapshotResetReport> {
        super::reset_snapshot_state(project_root, &project_local_placement(project_root))
    }

    fn snapshot_path_and_lock(
        project_root: &Path,
    ) -> anyhow::Result<(PathBuf, Arc<SnapshotPathLock>)> {
        super::snapshot_path_and_lock(match &project_local_placement(project_root) {
            StatePlacement::ProjectLocal { directory } => directory,
            _ => unreachable!(),
        })
    }

    fn quarantine_bad_snapshot(
        project_root: &Path,
        snapshot_path: &Path,
        bytes: &[u8],
        reason: &str,
        detail: String,
    ) -> anyhow::Result<PathBuf> {
        let placement = project_local_placement(project_root);
        let StatePlacement::ProjectLocal { directory } = &placement else {
            unreachable!()
        };
        super::quarantine_bad_snapshot(directory, snapshot_path, bytes, reason, detail)
    }

    fn build_snapshot(snapshot_input: SnapshotBuildInput, project_root: &Path) -> IndexSnapshot {
        let canonical_root = project_root.canonicalize().unwrap();
        let project_id = crate::discovery::project_id_for_canonical_root(&canonical_root);
        super::build_snapshot(snapshot_input, project_root, project_id).unwrap()
    }

    fn make_symbol(name: &str) -> SymbolRecord {
        let byte_range = (0, 10);
        SymbolRecord {
            name: name.to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range,
            item_byte_range: Some(byte_range),
            line_range: (0, 1),
            doc_byte_range: None,
        }
    }

    fn make_reference(name: &str) -> ReferenceRecord {
        ReferenceRecord {
            name: name.to_string(),
            qualified_name: None,
            kind: ReferenceKind::Call,
            byte_range: (5, 10),
            line_range: (0, 0),
            enclosing_symbol_index: None,
        }
    }

    fn make_indexed_file(path: &str, content: &[u8]) -> IndexedFile {
        let mut alias_map = HashMap::new();
        alias_map.insert("Alias".to_string(), "Original".to_string());
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path(path),
            content: content.to_vec(),
            symbols: vec![make_symbol("my_func")],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: content.len() as u64,
            content_hash: crate::hash::digest_hex(content),
            references: vec![make_reference("other_func")],
            alias_map,
            mtime_secs: 0,
            secrets: None,
        }
    }

    fn make_live_index_with_files(files: Vec<(&str, &[u8])>) -> LiveIndex {
        let mut file_map: HashMap<String, Arc<IndexedFile>> = HashMap::new();
        for (path, content) in files {
            file_map.insert(path.to_string(), Arc::new(make_indexed_file(path, content)));
        }
        let trigram_index = crate::live_index::trigram::TrigramIndex::build_from_files(&file_map);
        let mut index = LiveIndex {
            files: file_map,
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

    fn user_local_placement(source_root: &Path, directory: &Path) -> StatePlacement {
        let canonical_root = dunce::canonicalize(source_root).unwrap();
        StatePlacement::UserLocal {
            directory: ProjectStateDir::new(directory.to_path_buf()),
            root_id: crate::discovery::project_id_for_canonical_root(&canonical_root),
            reason: UserLocalPlacementReason::ProjectLocalUnavailable {
                safe_reason: AccessErrorKind::PermissionDenied,
            },
        }
    }

    fn routed_quarantine_files(state_dir: &Path, extension: &str) -> Vec<PathBuf> {
        let directory = state_dir.join("quarantine").join("index-snapshots");
        let mut files = std::fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some(extension))
            .collect::<Vec<_>>();
        files.sort();
        files
    }

    #[test]
    fn global_state_identity_mismatch_is_never_loaded_or_overwritten() {
        let source_a = TempDir::new().unwrap();
        let source_b = TempDir::new().unwrap();
        let global_state = TempDir::new().unwrap();
        let shared_state_dir = global_state
            .path()
            .join("projects")
            .join("forced-collision");
        std::fs::create_dir_all(&shared_state_dir).unwrap();
        let placement_a = user_local_placement(source_a.path(), &shared_state_dir);
        let placement_b = user_local_placement(source_b.path(), &shared_state_dir);
        let index_a = make_live_index_with_files(vec![("src/a.rs", b"fn a() {}\n")]);
        let index_b = make_live_index_with_files(vec![("src/b.rs", b"fn b() {}\n")]);

        serialize_index_with_placement(&index_a, source_a.path(), &placement_a).unwrap();
        let active_snapshot = shared_state_dir.join(INDEX_FILENAME);
        let foreign_bytes = std::fs::read(&active_snapshot).unwrap();

        let overwrite = serialize_index_with_placement(&index_b, source_b.path(), &placement_b);
        assert!(
            overwrite.is_err(),
            "a different source identity sharing a user-local placement must not overwrite foreign state"
        );
        assert!(
            !active_snapshot.exists(),
            "foreign state must be removed from the active slot after quarantine"
        );
        assert!(
            routed_quarantine_files(&shared_state_dir, "bin")
                .iter()
                .any(|path| std::fs::read(path).unwrap() == foreign_bytes),
            "the refused foreign bytes must be preserved exactly in quarantine"
        );

        std::fs::write(&active_snapshot, &foreign_bytes).unwrap();
        assert!(
            super::load_snapshot(source_b.path(), &placement_b).is_none(),
            "foreign user-local state must never be loaded"
        );
        assert!(
            !active_snapshot.exists(),
            "foreign load candidate must leave the active slot quarantined"
        );
        assert!(
            routed_quarantine_files(&shared_state_dir, "bin")
                .iter()
                .filter(|path| std::fs::read(path).unwrap() == foreign_bytes)
                .count()
                >= 2,
            "both the refused overwrite and refused load must preserve the foreign bytes"
        );
    }

    #[test]
    fn snapshot_lifecycle_uses_resolved_state_placement_without_source_fallback() {
        let source = TempDir::new().unwrap();
        let global_state = TempDir::new().unwrap();
        let state_dir = global_state.path().join("projects").join("project-v1-test");
        std::fs::create_dir_all(&state_dir).unwrap();
        let placement = user_local_placement(source.path(), &state_dir);
        let source_state = source.path().join(".symforge");
        std::fs::create_dir_all(&source_state).unwrap();
        std::fs::write(source_state.join("sentinel"), b"source-owned\n").unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        std::fs::write(source.path().join("src/lib.rs"), b"pub fn routed() {}\n").unwrap();

        let shared =
            crate::live_index::LiveIndex::load_for_state_placement(source.path(), &placement)
                .expect("rooted load");
        assert!(
            shared.published_generation().manifest.is_some(),
            "rooted load must publish a vouched manifest before checkpoint"
        );
        super::checkpoint_shared_index(&shared, source.path(), &placement).unwrap();
        let routed_snapshot = state_dir.join(INDEX_FILENAME);
        assert!(routed_snapshot.is_file());
        assert!(!source_state.join(INDEX_FILENAME).exists());

        std::fs::write(&routed_snapshot, b"corrupt routed snapshot").unwrap();
        assert!(super::load_snapshot(source.path(), &placement).is_none());
        assert_eq!(routed_quarantine_files(&state_dir, "bin").len(), 1);
        assert!(
            !source_state.join("quarantine").exists(),
            "quarantine must remain under the selected ProjectStateDir"
        );

        super::checkpoint_shared_index(&shared, source.path(), &placement).unwrap();
        std::fs::write(state_dir.join(INDEX_TMP_FILENAME), b"stale temp").unwrap();
        let report = super::reset_snapshot_state(source.path(), &placement).unwrap();
        assert!(report.removed_count() >= 2);
        assert!(!routed_snapshot.exists());
        assert_eq!(
            std::fs::read(source_state.join("sentinel")).unwrap(),
            b"source-owned\n"
        );
        assert_eq!(
            std::fs::read_dir(&source_state).unwrap().count(),
            1,
            "snapshot/reset/quarantine/checkpoint must not reconstruct source-local state"
        );
    }

    // ── Round-trip tests ──────────────────────────────────────────────────────

    #[test]
    fn snapshot_round_trip_preserves_target_enum_and_catalog_dispositions() {
        let tmp = TempDir::new().unwrap();
        let content = b"fn main() {}\n";
        let mut index = make_live_index_with_files(vec![("src/main.rs", content)]);
        let entry = |path: &str, size: u64, disposition: FileDisposition| CatalogEntry {
            path: CatalogPath {
                public_id: path.to_string(),
                normalized_utf8: Some(path.to_string()),
            },
            size,
            language: LanguageId::from_extension(
                Path::new(path)
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .unwrap_or_default(),
            ),
            classification: crate::domain::FileClassification::for_code_path(path),
            disposition,
            content_hash: None,
        };
        let expected = vec![
            entry(
                "docs/legacy.txt",
                17,
                FileDisposition::MetadataOnly {
                    reason: MetadataOnlyReason::UnsupportedTextEncoding,
                },
            ),
            entry(
                "fixtures/oversized.bin",
                50_000_000,
                FileDisposition::HardSkip {
                    reason: HardSkipReason::PerFileCeiling,
                },
            ),
            entry(
                "src/main.rs",
                content.len() as u64,
                FileDisposition::Indexed {
                    targets: IndexTargets::CodeAndKnowledge,
                    parse_status: crate::domain::index::ParseStatus::Parsed,
                },
            ),
        ];
        index.manifest_entries = expected.clone();

        serialize_index(&index, tmp.path()).expect("serialize should succeed");
        let snapshot = load_snapshot(tmp.path()).expect("fresh snapshot should load");
        let loaded = snapshot_to_live_index(snapshot, tmp.path());

        assert_eq!(loaded.manifest_entries, expected);
    }

    #[test]
    fn test_round_trip_preserves_files_symbols_references_content() {
        let tmp = TempDir::new().unwrap();
        let content = b"fn my_func() { other_func(); }";
        let index =
            make_live_index_with_files(vec![("tests/generated/main.generated.rs", content)]);

        // Serialize
        serialize_index(&index, tmp.path()).expect("serialize should succeed");

        // Load
        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let loaded = snapshot_to_live_index(snapshot, tmp.path());

        // Verify
        assert_eq!(loaded.files.len(), 1);
        let file = loaded
            .files
            .get("tests/generated/main.generated.rs")
            .expect("file should be present");
        assert_eq!(file.content, content);
        assert_eq!(file.symbols.len(), 1);
        assert_eq!(file.symbols[0].name, "my_func");
        assert_eq!(file.references.len(), 1);
        assert_eq!(file.references[0].name, "other_func");
        assert!(file.classification.is_code());
        assert!(file.classification.is_test);
        assert!(file.classification.is_generated);
        assert_eq!(
            file.alias_map.get("Alias").map(|s| s.as_str()),
            Some("Original")
        );
    }

    #[test]
    fn test_round_trip_preserves_crlf_bytes_and_hash() {
        let tmp = TempDir::new().unwrap();
        let content = b"fn my_func() {\r\n    other_func();\r\n}\r\n";
        let index =
            make_live_index_with_files(vec![("tests/generated/main.generated.rs", content)]);

        serialize_index(&index, tmp.path()).expect("serialize should succeed");

        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let loaded = snapshot_to_live_index(snapshot, tmp.path());
        let file = loaded
            .files
            .get("tests/generated/main.generated.rs")
            .expect("file should be present");

        assert_eq!(file.content, content);
        assert_eq!(file.byte_len, content.len() as u64);
        assert_eq!(file.content_hash, crate::hash::digest_hex(content));
    }

    #[test]
    fn test_round_trip_empty_index() {
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![]);

        serialize_index(&index, tmp.path()).expect("serialize empty index should succeed");

        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let loaded = snapshot_to_live_index(snapshot, tmp.path());

        assert_eq!(loaded.files.len(), 0);
    }

    #[test]
    fn test_snapshot_to_live_index_marks_snapshot_restore_pending_verify() {
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}")]);

        serialize_index(&index, tmp.path()).expect("serialize should succeed");
        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let loaded = snapshot_to_live_index(snapshot, tmp.path());

        assert_eq!(loaded.load_source(), IndexLoadSource::SnapshotRestore);
        assert_eq!(loaded.snapshot_verify_state(), SnapshotVerifyState::Pending);
    }

    #[test]
    fn snapshot_store_restore_promotes_when_disk_matches() {
        use crate::index_lifecycle::snapshot::RestoreOutcome;

        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), b"fn main() {}\n").unwrap();
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        serialize_index(&index, tmp.path()).expect("serialize");
        let snapshot = load_snapshot(tmp.path()).expect("snapshot");
        let wire = std::fs::read(tmp.path().join(".symforge/index.bin")).unwrap();

        let proof = snapshot_store_restore_proof_for_test(&snapshot, tmp.path(), Some(&wire));
        assert_eq!(proof.outcome, Ok(RestoreOutcome::Promoted { sources: 1 }));
        assert!(!proof.rebuild_required);
    }

    #[test]
    fn snapshot_store_restore_latches_rebuild_when_disk_differs_but_hydrates() {
        use crate::index_lifecycle::snapshot::RestoreOutcome;

        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), b"fn main() {}\n").unwrap();
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        serialize_index(&index, tmp.path()).expect("serialize");
        let snapshot = load_snapshot(tmp.path()).expect("snapshot");
        let wire = std::fs::read(tmp.path().join(".symforge/index.bin")).unwrap();

        std::fs::write(tmp.path().join("src/main.rs"), b"fn main() { 99 }\n").unwrap();

        let proof = snapshot_store_restore_proof_for_test(&snapshot, tmp.path(), Some(&wire));
        assert_eq!(
            proof.outcome,
            Ok(RestoreOutcome::SeedRejected { unproven: 1 })
        );
        assert!(proof.rebuild_required);

        let loaded = snapshot_to_live_index(snapshot, tmp.path());
        assert_eq!(
            loaded.files.len(),
            1,
            "hydrated map kept for background_verify"
        );
        assert_eq!(
            loaded.snapshot_verify_state(),
            SnapshotVerifyState::Pending,
            "aggregate verify state stays Pending until background_verify"
        );
        assert!(
            loaded.files.contains_key("src/main.rs"),
            "background_verify must see snapshot bytes in the hydrated map"
        );
    }

    #[test]
    fn snapshot_store_restore_proves_team_artifact_without_index_bin() {
        use crate::index_lifecycle::snapshot::RestoreOutcome;

        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), b"fn main() {}\n").unwrap();
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        export_artifact_legacy(&index, tmp.path()).expect("export artifact");
        let index_bin = tmp.path().join(".symforge/index.bin");
        if index_bin.exists() {
            std::fs::remove_file(&index_bin)
                .expect("remove index.bin for team-artifact warm start");
        }
        assert!(
            tmp.path().join(".symforge/index.bin.zst").exists(),
            "team artifact must exist without index.bin"
        );

        let snapshot = load_snapshot(tmp.path()).expect("import team artifact");
        let proof = snapshot_store_restore_proof_for_test(&snapshot, tmp.path(), None);
        assert_eq!(
            proof.outcome,
            Ok(RestoreOutcome::Promoted { sources: 1 }),
            "Promoted requires SnapshotStore prove, not a missing-wire shortcut"
        );
        assert!(
            !proof.rebuild_required,
            "all-proven team-artifact warm start must not latch rebuild"
        );
    }

    #[test]
    fn snapshot_store_restore_rejects_source_identity_without_store_quarantine() {
        use crate::index_lifecycle::snapshot::RestoreOutcome;

        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), b"fn main() {}\n").unwrap();
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        serialize_index(&index, tmp.path()).expect("serialize");
        let mut snapshot = load_snapshot(tmp.path()).expect("snapshot");
        let wire = std::fs::read(tmp.path().join(".symforge/index.bin")).unwrap();
        snapshot.source_identity.indexed_content_digest = "deadbeef".to_string();

        let proof = snapshot_store_restore_proof_for_test(&snapshot, tmp.path(), Some(&wire));
        assert_eq!(
            proof.outcome,
            Ok(RestoreOutcome::SeedRejected { unproven: 1 }),
            "source identity mismatch must reject the seed, not costume-quarantine id 0"
        );
        assert!(proof.rebuild_required);
    }

    #[test]
    fn snapshot_store_restore_quarantines_seed_digest_mismatch() {
        use crate::index_lifecycle::snapshot::{RestoreOutcome, SnapshotStore};

        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), b"fn main() {}\n").unwrap();
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        serialize_index(&index, tmp.path()).expect("serialize");
        let snapshot = load_snapshot(tmp.path()).expect("snapshot");
        let wire = std::fs::read(tmp.path().join(".symforge/index.bin")).unwrap();
        let (mut seed, source_to_path) =
            super::build_snapshot_seed_from_index(&snapshot, wire.len() as u64);
        seed.root_digest ^= 1;
        let limit = super::snapshot_restore_decode_capacity(&snapshot, wire.len() as u64);
        let files = &snapshot.files;
        let root = tmp.path().to_path_buf();
        let mut store = SnapshotStore::new();
        let outcome = store.restore(
            seed,
            limit,
            |entry| *entry,
            |source, stamp| {
                super::prove_snapshot_entry_on_disk(&root, &source_to_path, files, source, stamp)
            },
        );
        assert!(
            matches!(outcome, Ok(RestoreOutcome::Quarantined { id: 0 })),
            "digest mismatch must quarantine inside SnapshotStore, got {outcome:?}"
        );
        assert!(store.rebuild_required());
        assert!(store.quarantine_metadata().iter().any(|meta| meta.id == 0));
    }

    #[test]
    fn verifying_snapshot_is_not_query_ready() {
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        serialize_index(&index, tmp.path()).expect("serialize should succeed");
        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let shared = crate::live_index::SharedIndexHandle::shared(snapshot_to_live_index(
            snapshot,
            tmp.path(),
        ));

        assert_eq!(
            shared.read().snapshot_verify_state(),
            SnapshotVerifyState::Pending
        );
        assert!(
            !shared.read().is_ready(),
            "an unverified snapshot candidate must not be query-ready"
        );
        assert!(
            shared.read().get_file("src/main.rs").is_none(),
            "an unverified snapshot seed must not answer get_file"
        );
        assert_ne!(
            shared.published_state().status,
            crate::live_index::store::PublishedIndexStatus::Ready
        );
        assert_eq!(
            &*shared.freshness_status(),
            &crate::domain::FreshnessStatus::Verifying
        );
    }

    #[tokio::test]
    async fn test_background_verify_marks_snapshot_verify_completed() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("src").join("main.rs");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, b"fn main() {}\n").unwrap();

        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        serialize_index(&index, tmp.path()).expect("serialize should succeed");

        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect::<HashMap<_, _>>();
        let loaded = snapshot_to_live_index(snapshot, tmp.path());
        let shared = crate::live_index::SharedIndexHandle::shared(loaded);

        {
            let guard = shared.read();
            assert_eq!(guard.load_source(), IndexLoadSource::SnapshotRestore);
            assert_eq!(guard.snapshot_verify_state(), SnapshotVerifyState::Pending);
        }

        let before = shared.published_state();
        assert_eq!(before.file_count, 1);
        assert_eq!(before.partial_parse_count, 0);
        assert_eq!(before.failed_count, 0);

        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        let guard = shared.read();
        assert_eq!(guard.load_source(), IndexLoadSource::SnapshotRestore);
        assert_eq!(
            guard.snapshot_verify_state(),
            SnapshotVerifyState::completed_without_mismatches()
        );
        drop(guard);

        let published = shared.published_state();
        assert_eq!(
            published.snapshot_verify_state,
            SnapshotVerifyState::completed_without_mismatches()
        );
        assert!(
            published.generation >= 2,
            "expected published generation to advance through verify transitions"
        );
        assert_eq!(published.file_count, before.file_count);
        assert_eq!(published.partial_parse_count, before.partial_parse_count);
        assert_eq!(published.failed_count, before.failed_count);
    }

    #[tokio::test]
    async fn background_verify_refuses_replaced_original_source_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("source");
        let replacement = tmp.path().join("replacement");
        let displaced = tmp.path().join("displaced");
        for directory in [&root, &replacement] {
            std::fs::create_dir_all(directory.join("src")).unwrap();
            std::fs::write(directory.join("src/main.rs"), b"fn main() {}\n").unwrap();
        }
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        serialize_index(&index, &root).unwrap();
        let snapshot = load_snapshot(&root).unwrap();
        let snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect::<HashMap<_, _>>();
        let shared =
            crate::live_index::SharedIndexHandle::shared(snapshot_to_live_index(snapshot, &root));
        let observer = verify_observer(&root);
        background_verify_with_hook(
            shared.clone(),
            root.clone(),
            snapshot_mtimes,
            observer,
            move || {
                std::fs::rename(&root, &displaced).unwrap();
                std::fs::rename(&replacement, &root).unwrap();
            },
            || false,
        )
        .await;
        assert!(
            !matches!(
                shared.read().snapshot_verify_state(),
                SnapshotVerifyState::Completed(_)
            ),
            "verification must not certify bytes from a replacement physical root"
        );
    }

    #[test]
    fn snapshot_restore_proof_refuses_replaced_original_source_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("source");
        let replacement = tmp.path().join("replacement");
        let displaced = tmp.path().join("displaced");
        for directory in [&root, &replacement] {
            std::fs::create_dir_all(directory.join("src")).unwrap();
            std::fs::write(directory.join("src/main.rs"), b"fn main() {}\n").unwrap();
        }
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        serialize_index(&index, &root).unwrap();
        let snapshot = load_snapshot(&root).unwrap();
        let retained_authority =
            crate::live_index::index_lifecycle::activation::project_source_authority(&root);
        std::fs::rename(&root, &displaced).unwrap();
        std::fs::rename(&replacement, &root).unwrap();
        let proof = run_snapshot_store_restore_proof_bound(&snapshot, &root, &retained_authority);
        assert_eq!(proof, Err(BoundRestoreRefusal::SourceMoved));
    }

    /// A source that grew past its snapshot-time size is changed content, not
    /// an unreadable source: the proof latches the rebuild instead of refusing
    /// startup. A shrunk source takes the same path.
    #[test]
    fn snapshot_restore_proof_rebuilds_when_source_size_changed() {
        for changed in [&b"fn main() {}\nfn grown() {}\n"[..], &b"fn m() {}\n"[..]] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().join("source");
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(root.join("src/main.rs"), b"fn main() {}\n").unwrap();
            let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
            serialize_index(&index, &root).unwrap();
            let snapshot = load_snapshot(&root).unwrap();
            let authority =
                crate::live_index::index_lifecycle::activation::project_source_authority(&root);
            let unchanged = run_snapshot_store_restore_proof_bound(&snapshot, &root, &authority)
                .expect("unchanged source proves");
            assert!(
                !unchanged.rebuild_required,
                "unchanged source needs no rebuild"
            );

            std::fs::write(root.join("src/main.rs"), changed).unwrap();
            let proof = run_snapshot_store_restore_proof_bound(&snapshot, &root, &authority)
                .expect("a resized source is a content mismatch, not a read refusal");
            assert!(
                proof.rebuild_required,
                "a resized source must latch the rebuild"
            );
        }
    }

    /// A genuinely unreadable source (here no longer a regular file) still
    /// refuses the restore rather than passing for changed content.
    #[test]
    fn snapshot_restore_proof_refuses_source_that_is_not_a_regular_file() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("source");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), b"fn main() {}\n").unwrap();
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        serialize_index(&index, &root).unwrap();
        let snapshot = load_snapshot(&root).unwrap();
        let authority =
            crate::live_index::index_lifecycle::activation::project_source_authority(&root);
        std::fs::remove_file(root.join("src/main.rs")).unwrap();
        std::fs::create_dir(root.join("src/main.rs")).unwrap();
        let proof = run_snapshot_store_restore_proof_bound(&snapshot, &root, &authority);
        assert_eq!(proof, Err(BoundRestoreRefusal::SourceReadRefused));
    }

    /// A dismissal store that cannot be read (here `.symforge` is a regular file,
    /// the fixture daemon tests use to block project-local state) is a refused
    /// store, classified fail-closed. It is not a moved source root; only a real
    /// root replacement may refuse the restore as `SourceMoved`.
    #[test]
    fn admitted_dismissal_digest_refuses_store_not_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("source");
        let replacement = tmp.path().join("replacement");
        for directory in [&root, &replacement] {
            std::fs::create_dir_all(directory).unwrap();
            std::fs::write(directory.join(".symforge"), b"not a directory").unwrap();
        }
        let authority =
            crate::live_index::index_lifecycle::activation::project_source_authority(&root);
        assert_eq!(
            admitted_dismissal_store_digest(&authority),
            Ok("refused".to_string()),
            "an unreadable dismissal store must not read as a moved root"
        );

        std::fs::rename(&root, tmp.path().join("displaced")).unwrap();
        std::fs::rename(&replacement, &root).unwrap();
        assert_eq!(
            admitted_dismissal_store_digest(&authority),
            Err(BoundRestoreRefusal::SourceMoved),
            "a replaced root must still refuse"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_restore_rebuilds_current_authority_versions_before_ready() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("README.md"), b"# Restored\nbody\n").unwrap();
        let shared = LiveIndex::load(tmp.path()).unwrap();
        checkpoint_shared_index(&shared, tmp.path(), &project_local_placement(tmp.path())).unwrap();

        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect::<HashMap<_, _>>();
        let (live, code_signals) = snapshot_to_live_index_with_code_signals(snapshot, tmp.path());
        let restored =
            crate::live_index::SharedIndexHandle::shared_with_code_signals(live, code_signals);

        assert!(!restored.read().is_ready());
        let before_ready = restored.published_generation();
        assert_eq!(
            before_ready.authority.versions.authority_rule_version,
            crate::live_index::knowledge_authority::AUTHORITY_RULE_VERSION
        );
        assert_eq!(
            before_ready.authority.versions.policy_version,
            crate::live_index::knowledge_authority::KNOWLEDGE_POLICY_VERSION
        );
        assert_eq!(
            before_ready.authority.versions.secret_policy_version,
            crate::knowledge::SECRET_POLICY_VERSION
        );
        assert!(!before_ready.authority.records.is_empty());

        background_verify(
            restored.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        assert!(restored.read().is_ready());
        let ready = restored.published_generation();
        assert_eq!(ready.authority.versions, before_ready.authority.versions);
        assert_eq!(ready.authority.records, before_ready.authority.records);
    }

    /// Feature 020 Slice 4, T064/T065 (callbacks, C3b): the background verify
    /// callback carries the observer incarnation current at its spawn. Its
    /// per-file re-admissions are observed under that incarnation, and a
    /// SUCCESSOR incarnation makes the carried id stale — the late callback's
    /// observations are refused (unreachable in the authority lane) while the
    /// V10 data plane still reconciles (recorded residual until C4 gates it).
    /// Server-only: the re-parse loops are the watcher admission path.
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn background_verify_observes_admissions_under_the_carried_incarnation() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("src").join("fresh.rs");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, b"pub fn fresh() {}\n").unwrap();

        let authority =
            crate::live_index::index_lifecycle::activation::project_source_authority(tmp.path());
        let observer = authority.register_observer();
        let before = authority.committed_observations("src/fresh.rs");

        let shared =
            crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(Vec::new()));
        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            HashMap::new(),
            observer,
        )
        .await;
        assert!(
            shared.read().files.contains_key("src/fresh.rs"),
            "the new file must be re-indexed by the verify sweep"
        );
        assert_eq!(
            authority.committed_observations("src/fresh.rs"),
            before + 1,
            "a verify re-admission must be observed under the carried incarnation"
        );

        std::fs::write(&file_path, b"pub fn fresh() { let _ = 1; }\n").unwrap();
        let _successor = authority.register_observer();
        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            HashMap::new(),
            observer,
        )
        .await;
        assert!(
            shared
                .read()
                .files
                .get("src/fresh.rs")
                .is_some_and(|file| file.content == b"pub fn fresh() { let _ = 1; }\n"),
            "the stale-incarnation sweep still reconciles the data plane (C4 residual)"
        );
        assert_eq!(
            authority.committed_observations("src/fresh.rs"),
            before + 1,
            "a stale incarnation must not land observations"
        );
    }

    // Server-only: exercises the watcher admission reparse path, which the embed
    // build (no watcher) does not run.
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn background_verify_uses_shared_admission_for_large_new_file() {
        let tmp = TempDir::new().unwrap();
        let relative_path = "src/oversized.rs";
        let file_path = tmp.path().join("src").join("oversized.rs");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(&file_path).unwrap();
        file.set_len(crate::domain::index::METADATA_ONLY_CODE_BYTES + 1)
            .unwrap();
        drop(file);

        let shared =
            crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(Vec::new()));
        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            HashMap::new(),
            verify_observer(tmp.path()),
        )
        .await;

        let guard = shared.read();
        assert!(
            !guard.files.contains_key(relative_path),
            "metadata-terminal files must never enter resident content"
        );
        let disposition = guard
            .manifest_entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some(relative_path))
            .map(|entry| &entry.disposition);
        assert!(
            matches!(
                disposition,
                Some(FileDisposition::MetadataOnly {
                    reason: MetadataOnlyReason::OversizedData
                })
            ),
            "background verification must publish the shared metadata-first admission outcome"
        );
    }

    // Server-only: drives the watcher admission + reconcile paths directly, which
    // the embed build (no watcher) does not compile.
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn cold_watch_reconcile_and_background_verify_have_identical_knowledge_units_and_dispositions()
     {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("README.md"), b"# Root\n## Child\nbody\n").unwrap();
        std::fs::write(tmp.path().join("guide.rst"), b"Guide\n=====\nbody\n").unwrap();
        std::fs::write(tmp.path().join("settings.toml"), b"enabled = true\n").unwrap();
        std::fs::write(tmp.path().join(".env"), b"placeholder=true\n").unwrap();
        std::fs::write(tmp.path().join("invalid.txt"), [0xff, 0xfe, b'x']).unwrap();
        std::fs::write(
            tmp.path().join("pointer.md"),
            b"version https://git-lfs.github.com/spec/v1\noid sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\nsize 42\n",
        )
        .unwrap();
        let detector_payload = format!(
            "{}={}\n",
            ["to", "ken"].concat(),
            ["runtime", "-", "canary", "-", "parity"].concat()
        );
        std::fs::write(tmp.path().join(".env.example"), detector_payload.as_bytes()).unwrap();

        let source = SourceIdentity {
            repository_id: RepositoryId::new("repository-fixture"),
            source_id: SourceId::new("source-fixture"),
            location: crate::domain::SourceLocation::WorkingTree {
                worktree_id: "worktree-fixture".to_string(),
            },
        };
        let make_empty_shared = || {
            let mut index = make_live_index_with_files(Vec::new());
            index.indexed_root = Some(tmp.path().to_path_buf());
            crate::live_index::SharedIndexHandle::shared(index)
        };
        let capture = |shared: &crate::live_index::store::SharedIndex| {
            let index = shared.read();
            let mut manifest = index.manifest_entries.clone();
            manifest.sort_by_key(|entry| {
                entry
                    .path
                    .normalized_utf8
                    .clone()
                    .unwrap_or_else(|| entry.path.public_id.clone())
            });
            let mut units = index
                .files
                .values()
                .filter(|file| file.language == LanguageId::Markdown)
                .flat_map(|file| {
                    crate::knowledge::project_markdown_sections(
                        &source,
                        &file.relative_path,
                        &file.content_hash,
                        &file.symbols,
                    )
                })
                .collect::<Vec<_>>();
            units.sort_by_key(|unit| (unit.path.clone(), unit.byte_range.start));
            let authority = shared.published_generation().authority.clone();
            let mut authority_records = authority.records.clone();
            for record in &mut authority_records {
                // The four paths publish at intentionally different generation
                // counters. H-R08 compares semantic derivation, not the receipt
                // number carried by otherwise identical anchors.
                record.unit.content_generation = 0;
                if let crate::live_index::knowledge_authority::LifecycleEvidence::DeclaredSpan(
                    anchor,
                ) = &mut record.lifecycle_evidence
                {
                    anchor.content_generation = 0;
                }
                match &mut record.authority_domain_evidence {
                    crate::live_index::knowledge_authority::AuthorityDomainEvidence::DeclaredSpan(
                        anchor,
                    )
                    | crate::live_index::knowledge_authority::AuthorityDomainEvidence::RoleRule {
                        anchor,
                        ..
                    } => anchor.content_generation = 0,
                    _ => {}
                }
                if let Some(successor) = &mut record.successor {
                    successor.content_generation = 0;
                }
            }
            (
                manifest,
                units,
                authority_records,
                authority.policy_status.clone(),
                authority.coverage.clone(),
            )
        };

        let cold = LiveIndex::load(tmp.path()).unwrap();

        let watch = make_empty_shared();
        let expected_gen = watch.current_project_generation();
        for relative_path in [
            ".env",
            ".env.example",
            "README.md",
            "guide.rst",
            "invalid.txt",
            "pointer.md",
            "settings.toml",
        ] {
            let absolute_path = tmp.path().join(relative_path);
            let _ = crate::live_index::single_file::admit_and_index_single_path(
                relative_path,
                &absolute_path,
                &watch,
                expected_gen,
            );
        }

        let reconcile = make_empty_shared();
        crate::watcher::reconcile_stale_files(tmp.path(), &reconcile);

        let background = make_empty_shared();
        background_verify(
            background.clone(),
            tmp.path().to_path_buf(),
            HashMap::new(),
            verify_observer(tmp.path()),
        )
        .await;

        let expected = capture(&cold);
        assert_eq!(capture(&watch), expected);
        assert_eq!(capture(&reconcile), expected);
        assert_eq!(capture(&background), expected);
    }

    #[tokio::test]
    async fn background_verify_cannot_mutate_after_project_retarget() {
        let tmp = TempDir::new().unwrap();
        let new_file = tmp.path().join("src").join("new.rs");
        std::fs::create_dir_all(new_file.parent().unwrap()).unwrap();
        std::fs::write(&new_file, b"fn new_project() {}\n").unwrap();

        let shared = crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(
            vec![("src/old.rs", b"fn old_project() {}\n")],
        ));
        let initial_project_generation = shared.current_project_generation();
        let reset_publication_generation = Arc::new(std::sync::atomic::AtomicU64::new(0));

        background_verify_with_hook(
            shared.clone(),
            tmp.path().to_path_buf(),
            HashMap::new(),
            verify_observer(tmp.path()),
            {
                let shared = shared.clone();
                let reset_publication_generation = reset_publication_generation.clone();
                move || {
                    shared.reset_to_empty();
                    reset_publication_generation.store(
                        shared.published_state().generation,
                        std::sync::atomic::Ordering::SeqCst,
                    );
                }
            },
            || false,
        )
        .await;

        assert_eq!(
            shared.current_project_generation(),
            initial_project_generation + 1
        );
        let published = shared.published_state();
        assert_eq!(
            published.generation,
            reset_publication_generation.load(std::sync::atomic::Ordering::SeqCst),
            "a verifier captured for the prior project must not publish into the replacement"
        );
        assert_eq!(
            published.snapshot_verify_state,
            SnapshotVerifyState::NotNeeded,
            "the replacement project must retain its own verification state"
        );
        assert_eq!(published.file_count, 0);
    }

    /// Restore `index` from a snapshot written under `root`, as a daemon open
    /// does, and return it with the snapshot mtimes the verify compares.
    fn restore_for_verify(
        index: &LiveIndex,
        root: &Path,
    ) -> (crate::live_index::store::SharedIndex, HashMap<String, u64>) {
        serialize_index(index, root).expect("serialize should succeed");
        let snapshot = load_snapshot(root).expect("snapshot should load");
        let snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect::<HashMap<_, _>>();
        let shared =
            crate::live_index::SharedIndexHandle::shared(snapshot_to_live_index(snapshot, root));
        (shared, snapshot_mtimes)
    }

    /// Writers racing the verify must not strand the restored index in
    /// Pending/Running. The contract was deliberately changed from "the
    /// verifier publishes nothing after the watcher", which is what pinned the
    /// abandonment. What holds instead, with bytes that differ from disk so
    /// neither outcome can pass by accident: a row another writer republished
    /// after the verify read it is left to that writer (superseded); a file
    /// whose bytes moved after the verify read them is refused and re-read;
    /// and the state is resolved when background_verify returns.
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn background_verify_racing_watcher_update_rebases_or_aborts() {
        const WATCHER_BYTES: &[u8] = b"fn watcher_newer_than_the_verify_read() {}\n";
        const REWRITTEN_BYTES: &[u8] = b"fn base_rewritten_after_the_verify_read_it() {}\n";
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/base.rs"), b"fn base_on_disk() {}\n").unwrap();
        std::fs::write(tmp.path().join("src/watcher.rs"), b"fn watcher_disk() {}\n").unwrap();
        let (shared, snapshot_mtimes) = restore_for_verify(
            &make_live_index_with_files(vec![("src/base.rs", b"fn base() {}\n")]),
            tmp.path(),
        );
        let base_project_generation = shared.current_project_generation();
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let watcher_publication = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let watcher_content = Arc::new(std::sync::atomic::AtomicU64::new(0));

        background_verify_with_hook(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
            {
                let shared = shared.clone();
                // A freshness-only publication moves the publication
                // generation without touching content.
                move || shared.set_freshness_status(crate::domain::FreshnessStatus::Verifying)
            },
            {
                let shared = shared.clone();
                let root = tmp.path().to_path_buf();
                let polls = polls.clone();
                let watcher_publication = watcher_publication.clone();
                let watcher_content = watcher_content.clone();
                // Poll 3 is the check right before the publication: the stat
                // pass (1) and the one re-read batch (2) have already read and
                // prepared both files.
                move || {
                    if polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 != 3 {
                        return false;
                    }
                    let mut indexed = make_indexed_file("src/watcher.rs", WATCHER_BYTES);
                    indexed.mtime_secs = 1;
                    assert!(shared.update_file_at_generation(
                        "src/watcher.rs",
                        indexed,
                        base_project_generation,
                    ));
                    let watcher = shared.published_generation();
                    watcher_publication.store(
                        watcher.publication_generation,
                        std::sync::atomic::Ordering::SeqCst,
                    );
                    watcher_content.store(
                        watcher.content_generation,
                        std::sync::atomic::Ordering::SeqCst,
                    );
                    std::fs::write(root.join("src/base.rs"), REWRITTEN_BYTES).unwrap();
                    false
                }
            },
        )
        .await;

        let current = shared.published_generation();
        assert_eq!(current.project_generation, base_project_generation);
        match &current.live.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => assert_eq!(
                report.mismatch_count, 0,
                "both racing writes are reconciled: {report:?}"
            ),
            other => panic!("the racing writes stranded the verify in {other:?}"),
        }
        assert!(
            polls.load(std::sync::atomic::Ordering::SeqCst) >= 4,
            "the refused path must have been retried after the publication"
        );
        assert!(
            current.publication_generation
                > watcher_publication.load(std::sync::atomic::Ordering::SeqCst),
            "the verify must still publish after the watcher's publication"
        );
        assert!(
            current.content_generation > watcher_content.load(std::sync::atomic::Ordering::SeqCst),
            "the verify's publication must carry content past the watcher's"
        );
        assert_eq!(
            current.live.files["src/watcher.rs"].content, WATCHER_BYTES,
            "a row republished after the verify read it is superseded, not overwritten \
             with the older disk bytes the verify read"
        );
        assert_eq!(
            current.live.files["src/base.rs"].content, REWRITTEN_BYTES,
            "a file rewritten after the verify read it is refused and re-read from disk"
        );
        assert!(
            !current
                .freshness
                .as_ref()
                .eq(&crate::domain::FreshnessStatus::Verifying),
            "freshness must leave Verifying once the verify returns, observed {:?}",
            current.freshness
        );
    }

    /// A stopped project slot retires the index its verify is reconciling. The
    /// verify must stop at its next boundary and publish nothing more.
    #[tokio::test]
    async fn background_verify_stops_without_publishing_once_its_slot_stops() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/a.rs"), b"fn changed_on_disk() {}\n").unwrap();
        let (shared, snapshot_mtimes) = restore_for_verify(
            &make_live_index_with_files(vec![("src/a.rs", b"fn restored() {}\n")]),
            tmp.path(),
        );
        let running_publication = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        background_verify_with_hook(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
            {
                let shared = shared.clone();
                let running_publication = running_publication.clone();
                move || {
                    running_publication.store(
                        shared.published_generation().publication_generation,
                        std::sync::atomic::Ordering::SeqCst,
                    );
                }
            },
            {
                let polls = polls.clone();
                // The slot stops inside the stat pass, at its second check.
                move || polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1
            },
        )
        .await;

        let current = shared.published_generation();
        assert_eq!(
            current.publication_generation,
            running_publication.load(std::sync::atomic::Ordering::SeqCst),
            "a cancelled verify must not publish after its running mark"
        );
        assert!(matches!(
            current.live.snapshot_verify_state,
            SnapshotVerifyState::Running(_)
        ));
        assert_eq!(
            current.live.files["src/a.rs"].content,
            b"fn restored() {}\n"
        );
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A panic applying one re-read file must cost that path, not the pass:
    /// the rest of the batch publishes and the path is retried alone.
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn background_verify_contains_a_panicking_admission_to_its_path() {
        const BOOM: &str = "src/snapshot_verify_injected_panic.rs";
        struct ClearInjection;
        impl Drop for ClearInjection {
            fn drop(&mut self) {
                *crate::live_index::store::snapshot_verify_test_panic_path().lock() = None;
            }
        }
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/ok.rs"), b"fn ok_on_disk() {}\n").unwrap();
        std::fs::write(tmp.path().join(BOOM), b"fn boom_on_disk() {}\n").unwrap();
        let (shared, snapshot_mtimes) = restore_for_verify(
            &make_live_index_with_files(vec![
                ("src/ok.rs", b"fn ok() {}\n"),
                (BOOM, b"fn boom() {}\n"),
            ]),
            tmp.path(),
        );
        let _clear = ClearInjection;
        *crate::live_index::store::snapshot_verify_test_panic_path().lock() =
            Some(BOOM.to_string());

        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        let live = shared.read();
        match &live.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => assert_eq!(
                report.mismatch_count, 0,
                "the panicking path was retried alone and reconciled: {report:?}"
            ),
            other => panic!("one panicking admission must not end the pass: {other:?}"),
        }
        assert_eq!(live.files["src/ok.rs"].content, b"fn ok_on_disk() {}\n");
        assert_eq!(live.files[BOOM].content, b"fn boom_on_disk() {}\n");
        // The restored row referenced `other_func`; the panic interrupted its
        // replacement before that entry was cleaned, so only the rebuild
        // removes it.
        assert!(
            live.reverse_index
                .get("other_func")
                .is_none_or(|locations| locations
                    .iter()
                    .all(|location| location.file_path != BOOM)),
            "a half-applied row must not leave stale reverse-index entries"
        );
    }

    /// A verify that dies proved nothing: the restored rows stay hidden, the
    /// index reports degraded with a way out, and it never reads Ready.
    #[tokio::test]
    async fn background_verify_that_dies_keeps_the_seed_hidden_and_degraded() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/a.rs"), b"fn a() {}\n").unwrap();
        let (shared, snapshot_mtimes) = restore_for_verify(
            &make_live_index_with_files(vec![("src/a.rs", b"fn a() {}\n")]),
            tmp.path(),
        );

        background_verify_with_hook(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
            || panic!("injected: the snapshot verify task dies"),
            || false,
        )
        .await;

        let live = shared.read();
        match &live.snapshot_verify_state {
            SnapshotVerifyState::Failed(report) => assert_eq!(
                report.reason.as_deref(),
                Some("the snapshot verify task failed before it finished")
            ),
            other => panic!("a dead verify must resolve to Failed, got {other:?}"),
        }
        assert!(
            live.get_file("src/a.rs").is_none(),
            "an unverified restored row must stay hidden"
        );
        match live.index_state() {
            crate::live_index::IndexState::CircuitBreakerTripped { summary } => assert!(
                summary.contains("snapshot verify failed") && summary.contains("index_folder"),
                "the degraded summary must name the failure and the way out: {summary}"
            ),
            other => panic!("a dead verify must degrade the index, got {other:?}"),
        }
        drop(live);
        assert_eq!(
            shared.published_state().status,
            crate::live_index::store::PublishedIndexStatus::Degraded
        );
        assert!(matches!(
            shared.freshness_status().as_ref(),
            crate::domain::FreshnessStatus::Degraded { reason_codes, .. }
                if reason_codes.contains(&crate::domain::FreshnessReason::SnapshotVerificationFailed)
        ));
    }

    /// The canonical seam evicting a path that is out of scope is a correct
    /// reconciliation, not a mismatch that pins the session Degraded.
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn background_verify_counts_a_canonical_eviction_as_reconciled() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        std::fs::write(tmp.path().join("src/a.rs"), b"fn a() {}\n").unwrap();
        // Changed offline, so the stat pass hands it to the re-read.
        std::fs::write(tmp.path().join(".git/leak.rs"), b"fn leak_changed() {}\n").unwrap();
        let (shared, snapshot_mtimes) = restore_for_verify(
            &make_live_index_with_files(vec![
                ("src/a.rs", b"fn a() {}\n"),
                (".git/leak.rs", b"fn leak() {}\n"),
            ]),
            tmp.path(),
        );

        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        let live = shared.read();
        match &live.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => assert_eq!(
                report.mismatch_count, 0,
                "an eviction the seam completed is reconciled: {report:?}"
            ),
            other => panic!("expected a completed verify, got {other:?}"),
        }
        assert!(!live.files.contains_key(".git/leak.rs"));
    }

    /// A sampled file the spot check cannot read is not verified; it must not
    /// resolve the pass clean.
    #[tokio::test]
    async fn background_verify_reports_a_spot_check_read_failure() {
        let tmp = TempDir::new().unwrap();
        // A directory where the restored row expects a file: metadata agrees
        // with the row, so the stat pass clears it, but it cannot be read.
        let dir = tmp.path().join("src").join("dir.rs");
        std::fs::create_dir_all(&dir).unwrap();
        let meta = std::fs::metadata(&dir).unwrap();
        let content = vec![b' '; meta.len() as usize];
        let (shared, mut snapshot_mtimes) = restore_for_verify(
            &make_live_index_with_files(vec![("src/dir.rs", content.as_slice())]),
            tmp.path(),
        );
        let dir_mtime = meta
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        snapshot_mtimes.insert("src/dir.rs".to_string(), dir_mtime);

        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        let live = shared.read();
        match &live.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => {
                assert_eq!(report.mismatched_paths, vec!["src/dir.rs".to_string()]);
                #[cfg(any(feature = "server", feature = "embed"))]
                {
                    // Re-read, and the failed re-read withholds it.
                    assert!(
                        report.unverified.contains_key("src/dir.rs")
                            && !live.files.contains_key("src/dir.rs"),
                        "{report:?}"
                    );
                }
                #[cfg(not(any(feature = "server", feature = "embed")))]
                assert!(
                    report.reason.as_deref().is_some_and(
                        |reason| reason.contains("could not be read for the spot check")
                    ),
                    "{report:?}"
                );
            }
            other => panic!("expected a completed verify, got {other:?}"),
        }
    }

    /// A loaded index checkpointed and restored, as a daemon open does, with
    /// `edited` of its `files` rewritten on disk afterwards.
    fn restored_with_offline_edits(
        root: &Path,
        files: usize,
        edited: usize,
    ) -> (crate::live_index::store::SharedIndex, HashMap<String, u64>) {
        for i in 0..files {
            std::fs::write(
                root.join(format!("f{i}.rs")),
                format!("pub fn f{i}() {{}}\n"),
            )
            .unwrap();
        }
        let loaded = LiveIndex::load(root).unwrap();
        checkpoint_shared_index(&loaded, root, &project_local_placement(root)).unwrap();
        let snapshot = load_snapshot(root).expect("snapshot should load");
        let snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect::<HashMap<_, _>>();
        let restored =
            crate::live_index::SharedIndexHandle::shared(snapshot_to_live_index(snapshot, root));
        for i in 0..edited {
            std::fs::write(
                root.join(format!("f{i}.rs")),
                format!("pub fn f{i}() {{ let _ = {i}; }}\n"),
            )
            .unwrap();
        }
        (restored, snapshot_mtimes)
    }

    /// While the verify is pending the sweep leaves every restored row to it,
    /// without waiting on it, instead of admitting the changed rows itself
    /// one whole-index publication each.
    #[cfg(feature = "server")]
    #[tokio::test(flavor = "multi_thread")]
    async fn fresh_instance_sweep_leaves_restored_rows_to_a_pending_verify_without_waiting() {
        let tmp = TempDir::new().unwrap();
        let (restored, snapshot_mtimes) = restored_with_offline_edits(tmp.path(), 5, 3);
        let generation = restored.current_project_generation();

        let started = Instant::now();
        let repaired = crate::watcher::reconcile_stale_files_with_stop(
            tmp.path(),
            &restored,
            || false,
            generation,
            verify_observer(tmp.path()),
        );
        let waited = started.elapsed();

        assert_eq!(repaired, 0, "the changed rows belong to the pending verify");
        assert!(
            waited < Duration::from_secs(2),
            "the sweep must not wait on the verify, it took {waited:?}"
        );
        assert_eq!(restored.read().files["f0.rs"].content, b"pub fn f0() {}\n");

        background_verify(
            restored.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;
        for i in 0..3 {
            assert_eq!(
                restored.read().files[&format!("f{i}.rs")].content,
                format!("pub fn f{i}() {{ let _ = {i}; }}\n").into_bytes()
            );
        }
    }

    /// After the verify failed its restored rows stay withheld until
    /// index_folder; the sweep must not re-admit them one publication each.
    #[cfg(feature = "server")]
    #[test]
    fn fresh_instance_sweep_stands_down_for_a_failed_verify() {
        let tmp = TempDir::new().unwrap();
        let (restored, _) = restored_with_offline_edits(tmp.path(), 5, 1);
        let generation = restored.current_project_generation();
        assert!(restored.mark_snapshot_verify_started_at_generation(
            generation,
            SnapshotVerifyProgress::started(SystemTime::now(), 5),
        ));
        assert!(restored.mark_snapshot_verify_failed_at_generation(
            generation,
            SnapshotVerifyReport::from_mismatched_paths(vec!["f0.rs".to_string()]),
        ));

        let repaired = crate::watcher::reconcile_stale_files_with_stop(
            tmp.path(),
            &restored,
            || false,
            generation,
            verify_observer(tmp.path()),
        );

        assert_eq!(
            repaired, 0,
            "a failed verify's restored rows wait for index_folder"
        );
        assert_eq!(restored.read().files["f0.rs"].content, b"pub fn f0() {}\n");
        assert!(matches!(
            restored.read().snapshot_verify_state,
            SnapshotVerifyState::Failed(_)
        ));
    }

    /// A restored path whose scout fails is not reconciled. After the verify
    /// resolves Ready, its row is withheld from every query lane, its catalog
    /// entry stays, a direct request is refused with the reason and
    /// index_folder rather than "not found", health lists it, and a later
    /// successful re-read through the canonical seam releases it.
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn background_verify_withholds_a_scout_error_path_and_refuses_it_honestly() {
        const BROKEN: &str = "f1.rs";
        struct ClearInjection;
        impl Drop for ClearInjection {
            fn drop(&mut self) {
                *crate::live_index::single_file::test_scout_failure_path().lock() = None;
            }
        }
        let tmp = TempDir::new().unwrap();
        let (shared, snapshot_mtimes) = restored_with_offline_edits(tmp.path(), 3, 2);
        let _clear = ClearInjection;
        *crate::live_index::single_file::test_scout_failure_path().lock() =
            Some(BROKEN.to_string());

        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        {
            let live = shared.read();
            assert_eq!(live.index_state(), crate::live_index::IndexState::Ready);
            let reason = live
                .unverified_since_restore(BROKEN)
                .expect("the unreconciled path is recorded")
                .to_string();
            assert!(reason.contains("injected scout failure"), "{reason}");
            assert!(
                !live.files.contains_key(BROKEN),
                "its restored row must not be served as current by any lane"
            );
            assert!(live.get_file(BROKEN).is_none());
            assert!(
                live.manifest_entries
                    .iter()
                    .any(|entry| entry.path.normalized_utf8.as_deref() == Some(BROKEN)),
                "the file exists; its catalog entry stays"
            );
            assert_eq!(live.files["f0.rs"].content, b"pub fn f0() { let _ = 0; }\n");
            let refusal = crate::protocol::read_gate::refuse_by_policy(&live, BROKEN)
                .expect("a direct request is refused, not answered as absent");
            assert!(
                refusal.starts_with("Unverified since restore")
                    && refusal.contains("injected scout failure")
                    && refusal.contains("index_folder"),
                "{refusal}"
            );
            let health = crate::protocol::format::snapshot_verify_status_line(
                IndexLoadSource::SnapshotRestore,
                &live.snapshot_verify_state,
            )
            .expect("a restore reports its verify");
            assert!(
                health.contains("unverified_since_restore=1")
                    && health.contains(&format!("{BROKEN}: ")),
                "{health}"
            );
        }

        // The file is fixed; the watcher's next re-read releases it.
        *crate::live_index::single_file::test_scout_failure_path().lock() = None;
        let outcome = crate::live_index::single_file::maybe_reindex(
            BROKEN,
            &tmp.path().join(BROKEN),
            &shared,
            None::<LanguageId>,
            shared.current_project_generation(),
        );
        assert_eq!(outcome, crate::watcher::ReindexResult::Reindexed);
        let live = shared.read();
        assert_eq!(live.files[BROKEN].content, b"pub fn f1() { let _ = 1; }\n");
        assert!(live.unverified_since_restore(BROKEN).is_none());
        assert!(crate::protocol::read_gate::refuse_by_policy(&live, BROKEN).is_none());
        let status = crate::protocol::format::snapshot_verify_status_line(
            IndexLoadSource::SnapshotRestore,
            &live.snapshot_verify_state,
        )
        .expect("a restore reports its verify");
        assert!(
            !status.contains("withheld") && !status.contains("unverified_since_restore"),
            "status must not report a released path as withheld: {status}"
        );
    }

    /// A file gone between the stat pass and its re-read is removed inside the
    /// single publication, not by a canonical re-read publishing on its own.
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn background_verify_removes_a_file_gone_before_its_reread_in_the_one_publication() {
        const GONE: &str = "src/gone_before_reread.rs";
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/kept.rs"), b"fn kept_on_disk() {}\n").unwrap();
        std::fs::write(tmp.path().join(GONE), b"fn gone_on_disk() {}\n").unwrap();
        let (shared, snapshot_mtimes) = restore_for_verify(
            &make_live_index_with_files(vec![
                ("src/kept.rs", b"fn kept() {}\n"),
                (GONE, b"fn gone() {}\n"),
            ]),
            tmp.path(),
        );
        let running_publication = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let deleted = Arc::new(std::sync::atomic::AtomicBool::new(false));

        background_verify_with_hook(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
            {
                let shared = shared.clone();
                let running_publication = running_publication.clone();
                move || {
                    running_publication.store(
                        shared.published_generation().publication_generation,
                        std::sync::atomic::Ordering::SeqCst,
                    );
                }
            },
            {
                let shared = shared.clone();
                let gone = tmp.path().join(GONE);
                let deleted = deleted.clone();
                // Delete the file at the first check after the stat pass
                // claimed it, right before the re-read batch reads it.
                move || {
                    let reverify = matches!(
                        &shared.read().snapshot_verify_state,
                        SnapshotVerifyState::Running(progress)
                            if progress.describe().starts_with("phase=reverify")
                    );
                    if reverify && !deleted.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        std::fs::remove_file(&gone).unwrap();
                    }
                    false
                }
            },
        )
        .await;

        assert!(deleted.load(std::sync::atomic::Ordering::SeqCst));
        let current = shared.published_generation();
        assert_eq!(
            current.publication_generation
                - running_publication.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one publication after the running mark, carrying the removal"
        );
        match &current.live.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => assert_eq!(report.mismatch_count, 0),
            other => panic!("expected a completed verify, got {other:?}"),
        }
        assert!(!current.live.files.contains_key(GONE));
        assert_eq!(
            current.live.files["src/kept.rs"].content,
            b"fn kept_on_disk() {}\n"
        );
    }

    /// A restored seed whose verify has not resolved is not persisted: its
    /// rows would be stamped with current disk mtimes and trusted by the next
    /// restore's stat pass.
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn checkpoint_refuses_an_unverified_restored_seed() {
        let tmp = TempDir::new().unwrap();
        let (restored, snapshot_mtimes) = restored_with_offline_edits(tmp.path(), 3, 1);
        let placement = project_local_placement(tmp.path());
        let refused = |state: &str| {
            let error = checkpoint_shared_index(&restored, tmp.path(), &placement)
                .expect_err("an unverified seed must not be persisted")
                .to_string();
            assert!(
                error.contains(&format!("verify is {state}")) && error.contains("index_folder"),
                "{error}"
            );
        };
        refused("pending");
        let generation = restored.current_project_generation();
        assert!(restored.mark_snapshot_verify_started_at_generation(
            generation,
            SnapshotVerifyProgress::started(SystemTime::now(), 3),
        ));
        refused("running");

        let failed = crate::live_index::SharedIndexHandle::shared(snapshot_to_live_index(
            load_snapshot(tmp.path()).expect("snapshot should load"),
            tmp.path(),
        ));
        let failed_generation = failed.current_project_generation();
        assert!(failed.mark_snapshot_verify_started_at_generation(
            failed_generation,
            SnapshotVerifyProgress::started(SystemTime::now(), 3),
        ));
        assert!(failed.mark_snapshot_verify_failed_at_generation(
            failed_generation,
            SnapshotVerifyReport::empty(),
        ));
        let error = checkpoint_shared_index(&failed, tmp.path(), &placement)
            .expect_err("a failed verify's seed must not be persisted")
            .to_string();
        assert!(error.contains("verify is failed"), "{error}");

        let resolved = crate::live_index::SharedIndexHandle::shared(snapshot_to_live_index(
            load_snapshot(tmp.path()).expect("snapshot should load"),
            tmp.path(),
        ));
        background_verify(
            resolved.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;
        checkpoint_shared_index(&resolved, tmp.path(), &placement)
            .expect("a resolved verify's index checkpoints");
    }

    /// The canonical seam's hash compare reads the resident row: a restored
    /// row hidden during the verify still proves identical bytes are held.
    #[cfg(feature = "server")]
    #[test]
    fn canonical_seam_hash_skips_a_hidden_restored_row() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/a.rs"), b"fn a() {}\n").unwrap();
        let (shared, _) = restore_for_verify(
            &make_live_index_with_files(vec![("src/a.rs", b"fn a() {}\n")]),
            tmp.path(),
        );
        let generation = shared.current_project_generation();
        assert!(shared.mark_snapshot_verify_started_at_generation(
            generation,
            SnapshotVerifyProgress::started(SystemTime::now(), 1),
        ));
        assert!(shared.read().get_file("src/a.rs").is_none());

        let outcome = crate::live_index::single_file::maybe_reindex(
            "src/a.rs",
            &tmp.path().join("src").join("a.rs"),
            &shared,
            None::<LanguageId>,
            generation,
        );

        assert_eq!(outcome, crate::watcher::ReindexResult::HashSkip);
    }

    fn serial_reference_unproven(snapshot: &IndexSnapshot, root: &Path) -> usize {
        snapshot
            .files
            .iter()
            .filter(|(path, file)| {
                !std::fs::read(root.join(path))
                    .is_ok_and(|bytes| crate::hash::digest_hex(&bytes) == file.content_hash)
            })
            .count()
    }

    fn restore_fixture(root: &Path, count: usize) -> IndexSnapshot {
        let names: Vec<String> = (0..count).map(|i| format!("src/f{i}.rs")).collect();
        std::fs::create_dir_all(root.join("src")).unwrap();
        for name in &names {
            std::fs::write(root.join(name), b"fn f() {}\n").unwrap();
        }
        let index = make_live_index_with_files(
            names
                .iter()
                .map(|name| (name.as_str(), b"fn f() {}\n".as_slice()))
                .collect(),
        );
        serialize_index(&index, root).unwrap();
        load_snapshot(root).unwrap()
    }

    #[test]
    fn parallel_restore_proof_equals_serial_reference_for_later_changed_or_missing_file() {
        use crate::index_lifecycle::snapshot::RestoreOutcome;

        for missing in [false, true] {
            let tmp = TempDir::new().unwrap();
            let snapshot = restore_fixture(tmp.path(), 600);
            let target = tmp.path().join("src/f437.rs");
            if missing {
                std::fs::remove_file(&target).unwrap();
            } else {
                std::fs::write(&target, b"fn g() {}\n").unwrap();
            }

            let parallel = snapshot_store_restore_proof_for_test(&snapshot, tmp.path(), None);
            let serial = crate::live_index::store::with_serial_oracle(|| {
                snapshot_store_restore_proof_for_test(&snapshot, tmp.path(), None)
            });
            assert_eq!(parallel, serial);
            assert_eq!(serial_reference_unproven(&snapshot, tmp.path()), 1);
            assert_eq!(
                parallel.outcome,
                Ok(RestoreOutcome::SeedRejected { unproven: 1 })
            );
            assert!(parallel.rebuild_required);
        }
    }

    #[test]
    fn parallel_bound_restore_proof_equals_serial_reference() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("source");
        let snapshot = restore_fixture(&root, 600);
        let authority =
            crate::live_index::index_lifecycle::activation::project_source_authority(&root);
        let bound = || run_snapshot_store_restore_proof_bound(&snapshot, &root, &authority);
        let unchanged = bound().expect("unchanged source proves");
        assert!(!unchanged.rebuild_required);

        std::fs::write(root.join("src/f437.rs"), b"fn g() {}\n").unwrap();
        let changed = bound().expect("changed content is not a read refusal");
        assert_eq!(
            changed,
            crate::live_index::store::with_serial_oracle(bound).unwrap()
        );
        assert_eq!(
            changed.outcome,
            Ok(crate::index_lifecycle::snapshot::RestoreOutcome::SeedRejected { unproven: 1 })
        );

        std::fs::remove_file(root.join("src/f437.rs")).unwrap();
        let missing = bound().expect("a missing source is not a read refusal");
        assert_eq!(
            missing.outcome,
            Ok(crate::index_lifecycle::snapshot::RestoreOutcome::SeedRejected { unproven: 1 })
        );

        std::fs::create_dir(root.join("src/f437.rs")).unwrap();
        assert_eq!(bound(), Err(BoundRestoreRefusal::SourceReadRefused));
        assert_eq!(
            crate::live_index::store::with_serial_oracle(bound),
            Err(BoundRestoreRefusal::SourceReadRefused)
        );
    }

    #[test]
    fn batched_stat_pass_keeps_index_order_and_first_observation_error() {
        let names: Vec<String> = (0..2 * SNAPSHOT_VERIFY_STOP_EVERY + 7)
            .map(|i| format!("f{i:05}.rs"))
            .collect();
        let index = make_live_index_with_files(
            names
                .iter()
                .map(|name| (name.as_str(), b"fn f() {}\n".as_slice()))
                .collect(),
        );
        let view = capture_verify_view(&index);
        let verdict = |position: usize| -> Result<Option<(u64, u64)>, String> {
            match position % 7 {
                0 => Ok(None),
                3 => Err(format!("error at {position}")),
                5 => Ok(Some((u64::MAX, 0))),
                _ => Ok(Some((view.files[position].byte_len, 0))),
            }
        };
        let positions: HashMap<&str, usize> = view
            .files
            .iter()
            .enumerate()
            .map(|(position, file)| (file.relative_path.as_str(), position))
            .collect();
        let mut expected_changed = Vec::new();
        let mut expected_deleted = Vec::new();
        let mut expected_error = None;
        for (position, file) in view.files.iter().enumerate() {
            match verdict(position) {
                Ok(None) => expected_deleted.push(file.relative_path.clone()),
                Err(error) => {
                    expected_changed.push(file.relative_path.clone());
                    expected_error.get_or_insert(error);
                }
                Ok(Some((len, _))) if len != file.byte_len => {
                    expected_changed.push(file.relative_path.clone())
                }
                Ok(Some(_)) => {}
            }
        }
        let batches = std::cell::Cell::new(0usize);
        let result = stat_check_files_from_view_with(
            &view,
            &HashMap::new(),
            &|| false,
            |paths| {
                assert!(paths.len() <= SNAPSHOT_VERIFY_STOP_EVERY);
                batches.set(batches.get() + 1);
                crate::live_index::store::ordered_parallel_map(paths, |path| {
                    verdict(positions[path])
                })
            },
            || Ok(DiscoveredSource::default()),
        )
        .expect("not stopped");
        assert_eq!(batches.get(), 3);
        assert_eq!(result.changed, expected_changed);
        assert_eq!(result.deleted, expected_deleted);
        assert_eq!(result.discovery_error, expected_error);
        assert_eq!(expected_error.as_deref(), Some("error at 3"));

        let observed = std::cell::Cell::new(false);
        assert!(
            stat_check_files_from_view_with(
                &view,
                &HashMap::new(),
                &|| true,
                |paths| {
                    observed.set(true);
                    paths.iter().map(|_| Ok(None)).collect()
                },
                || Ok(DiscoveredSource::default()),
            )
            .is_none()
        );
        assert!(!observed.get(), "a stopped pass observes nothing");
    }

    #[test]
    fn stat_pass_never_infers_deletion_from_a_discovery_omission() {
        let index = make_live_index_with_files(vec![("saved.rs", b"fn saved() {}\n".as_slice())]);
        let view = capture_verify_view(&index);
        let mtimes = HashMap::from([("saved.rs".to_string(), 100)]);
        for complete in [false, true] {
            let result = stat_check_files_from_view_with(
                &view,
                &mtimes,
                &|| false,
                |paths| {
                    paths
                        .iter()
                        .map(|_| Ok(Some((view.files[0].byte_len, 100))))
                        .collect()
                },
                || {
                    Ok(DiscoveredSource {
                        discovery_error: (!complete).then(|| "incomplete rules".to_string()),
                        ..Default::default()
                    })
                },
            )
            .unwrap();
            assert!(result.deleted.is_empty());
            assert!(result.changed.is_empty());
        }
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn text_and_tracked_build_rows_are_not_false_restore_removals() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("target-specs")).unwrap();
        std::fs::write(
            root.join("notes.unknown"),
            "Project context for local development.\n",
        )
        .unwrap();
        std::fs::write(root.join("target-specs/x.rs"), "fn tracked_source() {}\n").unwrap();
        for args in [vec!["init", "-q"], vec!["add", "target-specs/x.rs"]] {
            assert!(
                crate::process_util::hidden_command("git")
                    .args(args)
                    .current_dir(root)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
        let cold = LiveIndex::load(root).unwrap();
        assert_eq!(
            cold.read().files["notes.unknown"].language,
            crate::domain::LanguageId::Text
        );
        assert!(cold.read().files.contains_key("target-specs/x.rs"));
        let (restored, mtimes) = restore_for_verify(&cold.read(), root);
        let authority = crate::index_lifecycle::activation::ProjectSourceAuthority::for_root(root);
        let view = capture_verify_view(&restored.read());
        let mut rules = AnchoredIgnoreRules::new(root, &authority).unwrap();
        let mut individually_observed = Vec::new();
        let result = stat_check_files_from_view_with(
            &view,
            &mtimes,
            &|| false,
            |paths| {
                individually_observed.extend(paths.iter().map(|path| path.to_string()));
                paths
                    .iter()
                    .map(|relative| {
                        if rules.is_ignored(relative)? {
                            return Ok(None);
                        }
                        authority
                            .with_source_anchor_read(|lease| {
                                crate::index_lifecycle::physical_root::entry_metadata_beneath(
                                    lease,
                                    Path::new(relative),
                                )
                            })
                            .map(|entry| entry.map(|entry| (entry.len, entry.modified_secs)))
                            .map_err(|_| "unreadable source".to_string())
                    })
                    .collect()
            },
            || discover_files_from_source_anchor(root, &restored, &authority, &|| false),
        )
        .unwrap();
        assert!(result.deleted.is_empty(), "{:?}", result.deleted);
        assert!(result.changed.is_empty(), "{:?}", result.changed);
        assert!(
            !individually_observed
                .iter()
                .any(|path| path == "notes.unknown")
        );
        assert!(
            individually_observed
                .iter()
                .any(|path| path == "target-specs/x.rs")
        );
        let removals: Vec<_> = result
            .deleted
            .into_iter()
            .map(|path| (path.clone(), root.join(path)))
            .collect();
        let receipt = publish_snapshot_verify_from_source_anchor(
            &restored,
            root,
            restored.current_project_generation(),
            &removals,
            Vec::new(),
            None,
            &authority,
        )
        .unwrap();
        assert!(receipt.removed.is_empty());
        assert!(receipt.refused.is_empty());
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn preparation_reuses_sibling_rules_but_publication_refuses_new_exclusion() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        let old = b"fn saved_old() {}\n";
        std::fs::write(root.join("saved.rs"), old).unwrap();
        let cold = LiveIndex::load(root).unwrap();
        let (restored, _) = restore_for_verify(&cold.read(), root);
        let authority = crate::index_lifecycle::activation::project_source_authority(root);
        std::fs::write(root.join("saved.rs"), "fn newly_ignored_content() {}\n").unwrap();
        let mut rules = AnchoredIgnoreRules::new(root, &authority).unwrap();
        assert_eq!(rules.is_ignored("saved.rs"), Ok(false));
        let root_rules = Arc::clone(&rules.directories[Path::new("")]);
        assert_eq!(rules.is_ignored("sibling.rs"), Ok(false));
        assert!(Arc::ptr_eq(&root_rules, &rules.directories[Path::new("")]));
        let base = restored.read().files["saved.rs"].clone();
        let prepared =
            prepare_snapshot_verify_from_source_anchor("saved.rs", root, &authority, Some(&base))
                .unwrap();
        std::fs::write(root.join(".gitignore"), "saved.rs\n").unwrap();
        assert_eq!(rules.is_ignored("saved.rs"), Ok(false));
        let generation = restored.current_project_generation();
        let receipt = publish_snapshot_verify_from_source_anchor(
            &restored,
            root,
            generation,
            &[],
            vec![prepared],
            None,
            &authority,
        )
        .unwrap();
        assert_eq!(receipt.refused, ["saved.rs"]);
        assert!(receipt.indexed.is_empty());
        assert_eq!(restored.read().files["saved.rs"].content, old);
        reverify_through_canonical_seam(
            &restored,
            root,
            "saved.rs",
            generation,
            &authority,
            authority.active_observer(),
            &|| false,
        )
        .unwrap();
        assert!(!restored.read().files.contains_key("saved.rs"));
    }

    #[cfg(all(any(unix, windows), any(feature = "server", feature = "embed")))]
    #[test]
    fn linked_git_metadata_remains_authoritative_for_restore_and_fresh_publication() {
        let link = |target: &Path, path: &Path, directory: bool| {
            #[cfg(unix)]
            {
                let _ = directory;
                std::os::unix::fs::symlink(target, path).unwrap();
            }
            #[cfg(windows)]
            if directory {
                std::os::windows::fs::symlink_dir(target, path).unwrap();
            } else {
                std::os::windows::fs::symlink_file(target, path).unwrap();
            }
        };
        for mode in ["exclude", "directory", "gitfile"] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().join("work");
            std::fs::create_dir(&root).unwrap();
            assert!(
                crate::process_util::hidden_command("git")
                    .args(["init", "-q"])
                    .current_dir(&root)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
            let admin = tmp.path().join("admin");
            if mode != "exclude" {
                std::fs::rename(root.join(".git"), &admin).unwrap();
                if mode == "directory" {
                    link(&admin, &root.join(".git"), true);
                } else {
                    let pointer = tmp.path().join("pointer");
                    std::fs::write(&pointer, "gitdir: ../admin\n").unwrap();
                    link(&pointer, &root.join(".git"), false);
                }
            }
            let exclude = if mode == "exclude" {
                root.join(".git/info/exclude")
            } else {
                admin.join("info/exclude")
            };
            std::fs::remove_file(&exclude).unwrap();
            let target = tmp.path().join("owned-exclude");
            std::fs::write(&target, "").unwrap();
            link(&target, &exclude, false);
            std::fs::write(root.join("blocked.rs"), "fn old_blocked() {}\n").unwrap();
            std::fs::write(root.join("healthy.rs"), "fn old_healthy() {}\n").unwrap();
            let cold = LiveIndex::load(&root).unwrap();
            assert!(cold.read().files.contains_key("blocked.rs"), "{mode}");
            let (restored, _) = restore_for_verify(&cold.read(), &root);
            let authority = crate::index_lifecycle::activation::project_source_authority(&root);
            std::fs::write(&target, "/blocked.rs\n").unwrap();
            assert!(
                crate::process_util::hidden_command("git")
                    .args(["check-ignore", "-q", "blocked.rs"])
                    .current_dir(&root)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
            assert!(
                !LiveIndex::load(&root)
                    .unwrap()
                    .read()
                    .files
                    .contains_key("blocked.rs"),
                "{mode}"
            );
            let discovered =
                discover_files_from_source_anchor(&root, &restored, &authority, &|| false).unwrap();
            assert!(
                discovered.discovery_error.is_none(),
                "{mode}: {:?}",
                discovered.discovery_error
            );
            assert!(!discovered.files.iter().any(|path| path == "blocked.rs"));
            assert!(discovered.files.iter().any(|path| path == "healthy.rs"));
            assert_eq!(
                path_ignored_from_source_anchor(&root, "blocked.rs", &authority),
                Ok(true),
                "{mode}"
            );
            let generation = restored.current_project_generation();
            reverify_through_canonical_seam(
                &restored,
                &root,
                "blocked.rs",
                generation,
                &authority,
                authority.active_observer(),
                &|| false,
            )
            .unwrap();
            assert!(!restored.read().files.contains_key("blocked.rs"));
            let updated = b"fn updated_healthy() {}\n";
            std::fs::write(root.join("healthy.rs"), updated).unwrap();
            reverify_through_canonical_seam(
                &restored,
                &root,
                "healthy.rs",
                generation,
                &authority,
                authority.active_observer(),
                &|| false,
            )
            .unwrap();
            assert_eq!(restored.read().files["healthy.rs"].content, updated);
        }
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn partial_local_rules_keep_unaffected_discovery_and_reject_uncertain_eviction() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::create_dir(root.join("uncertain")).unwrap();
        std::fs::create_dir_all(root.join("uncertain/nested/.git")).unwrap();
        std::fs::create_dir(root.join("healthy")).unwrap();
        std::fs::write(root.join("uncertain/.gitignore"), "saved.rs\n{unclosed\n").unwrap();
        std::fs::write(root.join("uncertain/saved.rs"), "fn saved() {}\n").unwrap();
        std::fs::write(root.join("healthy/new.rs"), "fn healthy() {}\n").unwrap();
        let index =
            crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(Vec::new()));
        let authority = crate::index_lifecycle::activation::ProjectSourceAuthority::for_root(root);
        let discovered =
            discover_files_from_source_anchor(root, &index, &authority, &|| false).unwrap();
        assert!(discovered.discovery_error.is_some());
        assert!(discovered.files.iter().any(|path| path == "healthy/new.rs"));
        assert!(path_ignored_from_source_anchor(root, "uncertain/saved.rs", &authority).is_err());
        assert!(
            path_ignored_from_source_anchor(root, "uncertain/nested/new.rs", &authority).is_err()
        );
        assert_eq!(
            path_ignored_from_source_anchor(root, "healthy/new.rs", &authority),
            Ok(false)
        );
        let mut rules = AnchoredIgnoreRules::new(root, &authority).unwrap();
        assert_eq!(rules.is_ignored("healthy/new.rs"), Ok(false));
        let contexts = rules.directories.len();
        assert_eq!(rules.is_ignored("healthy/another.rs"), Ok(false));
        assert_eq!(rules.directories.len(), contexts);
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn a_nonregular_rule_does_not_abort_other_discovery() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("bad")).unwrap();
        std::fs::create_dir(root.join("bad/.ignore")).unwrap();
        std::fs::write(root.join("healthy.rs"), "fn healthy() {}\n").unwrap();
        let index =
            crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(Vec::new()));
        let authority = crate::index_lifecycle::activation::ProjectSourceAuthority::for_root(root);
        let discovered =
            discover_files_from_source_anchor(root, &index, &authority, &|| false).unwrap();
        assert!(discovered.discovery_error.is_some());
        assert!(discovered.files.iter().any(|path| path == "healthy.rs"));
        assert!(path_ignored_from_source_anchor(root, "bad/saved.rs", &authority).is_err());
    }

    #[cfg(all(unix, any(feature = "server", feature = "embed")))]
    #[test]
    fn linked_rule_content_is_not_followed_during_restore_discovery() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(root.join("bad")).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        let target = tmp.path().join("outside-ignore");
        std::fs::write(&target, "../healthy.rs\n").unwrap();
        std::os::unix::fs::symlink(&target, root.join("bad/.gitignore")).unwrap();
        std::fs::write(root.join("healthy.rs"), "fn healthy() {}\n").unwrap();
        let index =
            crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(Vec::new()));
        let authority = crate::index_lifecycle::activation::ProjectSourceAuthority::for_root(&root);
        let discovered =
            discover_files_from_source_anchor(&root, &index, &authority, &|| false).unwrap();
        assert!(discovered.discovery_error.is_some());
        assert!(discovered.files.iter().any(|path| path == "healthy.rs"));
        assert!(path_ignored_from_source_anchor(&root, "bad/saved.rs", &authority).is_err());
    }

    #[cfg(feature = "server")]
    #[test]
    fn malformed_global_rules_preserve_old_content_and_partial_discovery() {
        const CHILD: &str = "SYMFORGE_TEST_PARTIAL_GLOBAL_RESTORE";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let global = root.parent().unwrap().join("global-ignore");
            let cold = LiveIndex::load(&root).unwrap();
            let (restored, mtimes) = restore_for_verify(&cold.read(), &root);
            std::fs::write(&global, "saved.rs\n{unclosed\n").unwrap();
            std::fs::write(root.join("saved.rs"), "fn newly_ignored_content() {}\n").unwrap();
            std::fs::write(root.join("new.rs"), "fn discovered_new() {}\n").unwrap();
            let authority = crate::index_lifecycle::activation::project_source_authority(&root);
            let discovered =
                discover_files_from_source_anchor(&root, &restored, &authority, &|| false).unwrap();
            assert!(discovered.discovery_error.is_some());
            assert!(discovered.files.iter().any(|path| path == "new.rs"));
            assert!(path_ignored_from_source_anchor(&root, "saved.rs", &authority).is_err());
            block_on_background_verify_for_test(restored.clone(), &root, mtimes);
            let live = restored.read();
            assert!(
                live.files
                    .get("saved.rs")
                    .is_none_or(|file| file.content.as_slice() == b"fn saved_old() {}\n")
            );
            assert!(
                !live.files.contains_key("new.rs"),
                "uncertain global policy must not publish fresh content"
            );
            let SnapshotVerifyState::Completed(report) = &live.snapshot_verify_state else {
                panic!("{:?}", live.snapshot_verify_state);
            };
            assert!(report.discovery_error.is_some());
            assert!(report.has_mismatches());
            return;
        }
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("saved.rs"), "fn saved_old() {}\n").unwrap();
        let global = tmp.path().join("global-ignore");
        std::fs::write(&global, "").unwrap();
        let config = tmp.path().join("gitconfig");
        std::fs::write(
            &config,
            format!(
                "[core]\n excludesFile = \"{}\"\n",
                global.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        let output = crate::process_util::hidden_command(std::env::current_exe().unwrap())
            .args(["live_index::persist::tests::malformed_global_rules_preserve_old_content_and_partial_discovery", "--nocapture"])
            .env(CHILD, &root).env("GIT_CONFIG_GLOBAL", &config).current_dir(tmp.path()).output().unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn stat_pass_takes_walk_observations_and_observes_only_the_rest() {
        let names: Vec<String> = (0..SNAPSHOT_VERIFY_STOP_EVERY + 11)
            .map(|i| format!("f{i:05}.rs"))
            .collect();
        let index = make_live_index_with_files(
            names
                .iter()
                .map(|name| (name.as_str(), b"fn f() {}\n".as_slice()))
                .collect(),
        );
        let view = capture_verify_view(&index);
        let snapshot_mtimes: HashMap<String, u64> = view
            .files
            .iter()
            .map(|file| (file.relative_path.clone(), 100))
            .collect();
        let positions: HashMap<&str, usize> = view
            .files
            .iter()
            .enumerate()
            .map(|(position, file)| (file.relative_path.as_str(), position))
            .collect();
        let disk = |position: usize| -> Option<(u64, u64)> {
            let len = view.files[position].byte_len;
            match position % 6 {
                1 => Some((len + 1, 100)),
                2 => Some((len, 101)),
                3 => None,
                _ => Some((len, 100)),
            }
        };
        let walked_files: Vec<String> = view
            .files
            .iter()
            .enumerate()
            .filter(|(position, _)| disk(*position).is_some())
            .map(|(_, file)| file.relative_path.clone())
            .chain(["new/one.rs".to_string(), "new/two.rs".to_string()])
            .collect();
        let walked_metadata: HashMap<String, (u64, u64)> = view
            .files
            .iter()
            .enumerate()
            .filter(|(position, _)| position % 4 != 1)
            .filter_map(|(position, file)| {
                disk(position).map(|observed| (file.relative_path.clone(), observed))
            })
            .collect();

        let all_observed = stat_check_files_from_view_with(
            &view,
            &snapshot_mtimes,
            &|| false,
            |paths| paths.iter().map(|path| Ok(disk(positions[path]))).collect(),
            || {
                Ok(DiscoveredSource {
                    files: walked_files.clone(),
                    observed: HashMap::new(),
                    discovery_error: None,
                })
            },
        )
        .expect("not stopped");

        let individually = std::cell::RefCell::new(Vec::new());
        let reused = stat_check_files_from_view_with(
            &view,
            &snapshot_mtimes,
            &|| false,
            |paths| {
                individually
                    .borrow_mut()
                    .extend(paths.iter().map(|path| path.to_string()));
                paths.iter().map(|path| Ok(disk(positions[path]))).collect()
            },
            || {
                Ok(DiscoveredSource {
                    files: walked_files.clone(),
                    observed: walked_metadata.clone(),
                    discovery_error: None,
                })
            },
        )
        .expect("not stopped");

        let expected_individual: Vec<String> = view
            .files
            .iter()
            .filter(|file| !walked_metadata.contains_key(&file.relative_path))
            .map(|file| file.relative_path.clone())
            .collect();
        assert!(!expected_individual.is_empty());
        assert!(expected_individual.len() < view.files.len());
        assert_eq!(individually.into_inner(), expected_individual);
        assert_eq!(reused.changed, all_observed.changed);
        assert_eq!(reused.deleted, all_observed.deleted);
        assert_eq!(reused.new_files, all_observed.new_files);
        assert_eq!(reused.discovery_error, all_observed.discovery_error);
        assert!(!reused.deleted.is_empty());
        assert!(
            reused
                .changed
                .iter()
                .any(|path| positions[path.as_str()] % 6 == 1)
        );
        assert!(
            reused
                .changed
                .iter()
                .any(|path| positions[path.as_str()] % 6 == 2)
        );
        assert_eq!(reused.new_files, vec!["new/one.rs", "new/two.rs"]);
        assert_eq!(reused.discovery_error, None);
    }

    #[test]
    fn stat_pass_observes_every_file_when_discovery_fails() {
        let names: Vec<String> = (0..SNAPSHOT_VERIFY_STOP_EVERY + 5)
            .map(|i| format!("f{i:05}.rs"))
            .collect();
        let index = make_live_index_with_files(
            names
                .iter()
                .map(|name| (name.as_str(), b"fn f() {}\n".as_slice()))
                .collect(),
        );
        let view = capture_verify_view(&index);
        let observed = std::cell::Cell::new(0usize);
        let result = stat_check_files_from_view_with(
            &view,
            &HashMap::new(),
            &|| false,
            |paths| {
                observed.set(observed.get() + paths.len());
                paths.iter().map(|_| Ok(None)).collect()
            },
            || {
                Err(AnchoredDiscoveryError::Failed(
                    "the walk failed".to_string(),
                ))
            },
        )
        .expect("not stopped");
        assert_eq!(observed.get(), view.files.len());
        assert_eq!(result.deleted.len(), view.files.len());
        assert!(result.new_files.is_empty());
        assert_eq!(result.discovery_error.as_deref(), Some("the walk failed"));
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn directory_grouped_restore_reads_match_per_file_reads() {
        use crate::index_lifecycle::physical_root::PhysicalRootLease;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        for relative in [
            "top.rs",
            "src/a.rs",
            "src/b.rs",
            "src/deep/c.rs",
            "src/deep/deeper/d.rs",
            "other/e.rs",
        ] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("// {relative}\n")).unwrap();
        }
        #[cfg(unix)]
        let (file_link, dir_link) = (
            std::os::unix::fs::symlink(root.join("src/a.rs"), root.join("src/link.rs")),
            std::os::unix::fs::symlink(root.join("src"), root.join("linked")),
        );
        #[cfg(windows)]
        let (file_link, dir_link) = (
            std::os::windows::fs::symlink_file(root.join("src/a.rs"), root.join("src/link.rs")),
            std::os::windows::fs::symlink_dir(root.join("src"), root.join("linked")),
        );
        let entries: Vec<(String, usize)> = [
            "top.rs",
            "src/a.rs",
            "src/b.rs",
            "src/missing.rs",
            "src/deep/c.rs",
            "src/deep/deeper/d.rs",
            "other/e.rs",
            "absent/x.rs",
            "absent/deeper/y.rs",
            "top.rs/inside.rs",
            "src/link.rs",
            "linked/a.rs",
            "linked/deep/c.rs",
            "../escape.rs",
            "src/deep/../a.rs",
            "./src/a.rs",
        ]
        .iter()
        .map(|relative| {
            let len = std::fs::metadata(root.join(relative)).map_or(0, |m| m.len() as usize);
            ((*relative).to_owned(), len)
        })
        .collect();
        let lease = PhysicalRootLease::take(root);
        let per_file: Vec<_> = entries
            .iter()
            .map(|(path, len)| read_restore_candidate(&lease, Path::new(path), *len))
            .collect();
        let grouped = || {
            ordered_parallel_map_by_directory(
                &lease,
                &entries,
                |(path, _)| Path::new(path),
                |lease, relative, (_, len)| read_restore_candidate(lease, relative, *len),
            )
        };
        assert_eq!(grouped(), per_file);
        assert_eq!(
            crate::live_index::store::with_serial_oracle(grouped),
            per_file
        );

        assert!(matches!(per_file[0], Ok(Some(_))));
        assert!(matches!(per_file[5], Ok(Some(_))));
        assert!(matches!(per_file[3], Ok(None)));
        assert!(matches!(per_file[7], Ok(None)));
        assert!(per_file[13].is_err());
        if file_link.is_ok() {
            assert!(per_file[10].is_err());
        }
        if dir_link.is_ok() {
            assert!(per_file[11].is_err());
            assert!(per_file[12].is_err());
        }
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn directory_grouped_restore_reads_bound_each_group_and_keep_order() {
        use crate::index_lifecycle::physical_root::PhysicalRootLease;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let wide: Vec<String> = (0..70).map(|i| format!("wide/f{i:02}.rs")).collect();
        let mut relatives: Vec<String> = wide.clone();
        relatives.extend(
            [
                "src/a.rs",
                "wide/late.rs",
                "top.rs",
                "src/b.rs",
                "wide/missing.rs",
            ]
            .map(str::to_owned),
        );
        for relative in relatives
            .iter()
            .filter(|relative| !relative.contains("missing"))
        {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("// {relative}\n")).unwrap();
        }
        let entries: Vec<(String, usize)> = relatives
            .iter()
            .map(|relative| {
                let len = std::fs::metadata(root.join(relative)).map_or(0, |m| m.len() as usize);
                (relative.clone(), len)
            })
            .collect();

        let groups = restore_directory_groups(&entries, |(path, _)| Path::new(path));
        let wide_dir = Some(Path::new("wide"));
        let src_dir = Some(Path::new("src"));
        assert_eq!(
            groups,
            vec![
                (wide_dir, 0..32),
                (wide_dir, 32..64),
                (wide_dir, 64..70),
                (src_dir, 70..71),
                (wide_dir, 71..72),
                (None, 72..73),
                (src_dir, 73..74),
                (wide_dir, 74..75),
            ]
        );

        let lease = PhysicalRootLease::take(root);
        let per_file: Vec<_> = entries
            .iter()
            .map(|(path, len)| read_restore_candidate(&lease, Path::new(path), *len))
            .collect();
        let grouped = || {
            ordered_parallel_map_by_directory(
                &lease,
                &entries,
                |(path, _)| Path::new(path),
                |lease, relative, (_, len)| read_restore_candidate(lease, relative, *len),
            )
        };
        assert_eq!(grouped(), per_file);
        assert_eq!(
            crate::live_index::store::with_serial_oracle(grouped),
            per_file
        );
        assert!(
            per_file[..74]
                .iter()
                .all(|read| matches!(read, Ok(Some(_))))
        );
        assert!(matches!(per_file[74], Ok(None)));
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn level_parallel_discovery_matches_the_serial_walk() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        let wide: Vec<String> = (0..SOURCE_ANCHOR_READ_BATCH + 3)
            .map(|i| format!("wide/d{i:03}/x.rs"))
            .collect();
        let fixed = [
            "a.rs",
            "src/b.rs",
            "src/deep/c.rs",
            "src/deep/deeper/d.rs",
            "ignored/e.rs",
            "notes.txt",
        ];
        for relative in fixed.iter().copied().chain(wide.iter().map(String::as_str)) {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("// {relative}\n")).unwrap();
        }
        std::fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(root.join("src"), root.join("linked"));
        #[cfg(windows)]
        let _ = std::os::windows::fs::symlink_dir(root.join("src"), root.join("linked"));

        let index =
            crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(Vec::new()));
        let authority = crate::index_lifecycle::activation::ProjectSourceAuthority::for_root(root);
        let walk = || match discover_files_from_source_anchor(root, &index, &authority, &|| false) {
            Ok(discovered) => discovered,
            Err(_) => panic!("the walk must succeed"),
        };
        let parallel = walk();
        let serial = crate::live_index::store::with_serial_oracle(walk);
        assert_eq!(parallel.files, serial.files);
        assert_eq!(parallel.observed, serial.observed);

        let mut expected: Vec<String> = [
            ".gitignore",
            "a.rs",
            "notes.txt",
            "src/b.rs",
            "src/deep/c.rs",
            "src/deep/deeper/d.rs",
        ]
        .iter()
        .map(|path| path.to_string())
        .chain(wide.iter().cloned())
        .collect();
        expected.sort();
        assert_eq!(parallel.files, expected);
        assert!(!parallel.observed.contains_key("ignored/e.rs"));
        for relative in &parallel.files {
            let metadata = std::fs::metadata(root.join(relative)).unwrap();
            let modified = metadata
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            assert_eq!(parallel.observed[relative], (metadata.len(), modified));
        }

        let stops = std::cell::Cell::new(0usize);
        let cancelled = discover_files_from_source_anchor(root, &index, &authority, &|| {
            stops.set(stops.get() + 1);
            stops.get() > 2
        });
        assert!(matches!(cancelled, Err(AnchoredDiscoveryError::Cancelled)));
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn discovery_honours_the_repository_exclude_file_like_the_cold_walk() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        for relative in ["src/a.rs", "hidden/b.rs", "src/gen/g.rs", "src/keep/k.rs"] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "fn f() {}\n").unwrap();
        }
        let init = crate::process_util::hidden_command("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .expect("git init");
        assert!(init.status.success(), "git init failed");
        std::fs::write(root.join(".git/info/exclude"), "hidden/\n").unwrap();
        std::fs::write(root.join("src/.gitignore"), "gen/\n").unwrap();
        let index =
            crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(Vec::new()));
        let authority = crate::index_lifecycle::activation::ProjectSourceAuthority::for_root(root);
        let Ok(discovered) = discover_files_from_source_anchor(root, &index, &authority, &|| false)
        else {
            panic!("the walk must succeed");
        };
        let cold: Vec<String> = crate::discovery::discover_files(root)
            .unwrap()
            .into_iter()
            .map(|file| file.relative_path)
            .filter(|path| path.ends_with(".rs"))
            .collect();
        let mut cold = cold;
        cold.sort();
        let anchored: Vec<String> = discovered
            .files
            .iter()
            .filter(|path| path.ends_with(".rs"))
            .cloned()
            .collect();
        assert_eq!(anchored, ["src/a.rs", "src/keep/k.rs"]);
        assert_eq!(anchored, cold);
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn discovery_does_not_list_ignored_directories_and_honours_nested_reinclusion() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        for relative in [
            "a.rs",
            "build/y.rs",
            "src/b.rs",
            "src/gen/g.rs",
            "src/gen/inner/h.rs",
            "src/build/x.rs",
        ] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("// {relative}\n")).unwrap();
        }
        std::fs::write(root.join(".gitignore"), "build/\n").unwrap();
        std::fs::write(root.join("src/.gitignore"), "gen/\n!build/\n").unwrap();
        std::fs::write(root.join("src/gen/.gitignore"), "!inner/\n").unwrap();

        let index =
            crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(Vec::new()));
        let authority = crate::index_lifecycle::activation::ProjectSourceAuthority::for_root(root);
        let walk = || match discover_files_from_source_anchor(root, &index, &authority, &|| false) {
            Ok(discovered) => discovered,
            Err(_) => panic!("the walk must succeed"),
        };
        let parallel = walk();
        let serial = crate::live_index::store::with_serial_oracle(walk);
        assert_eq!(parallel.files, serial.files);
        assert_eq!(parallel.observed, serial.observed);

        assert_eq!(
            parallel.files,
            vec![
                ".gitignore",
                "a.rs",
                "src/.gitignore",
                "src/b.rs",
                "src/build/x.rs"
            ]
        );
        let mut observed: Vec<&str> = parallel.observed.keys().map(String::as_str).collect();
        observed.sort();
        assert_eq!(observed, parallel.files);
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[test]
    fn discovery_stops_listing_once_the_entry_bound_is_crossed() {
        use std::sync::atomic::Ordering;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        for directory in 0..200 {
            for file in 0..3 {
                let path = root.join(format!("wide/d{directory:03}/f{file}.rs"));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "// f\n").unwrap();
            }
        }
        let index =
            crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(Vec::new()));
        let authority = crate::index_lifecycle::activation::ProjectSourceAuthority::for_root(root);
        let walk = || {
            test_anchor_listings().store(0, Ordering::SeqCst);
            let outcome = match discover_files_from_source_anchor_within(
                root,
                &index,
                &authority,
                &|| false,
                250,
            ) {
                Ok(_) => panic!("the walk must cross its bound"),
                Err(AnchoredDiscoveryError::Failed(error)) => error,
                Err(AnchoredDiscoveryError::Cancelled) => panic!("the walk was not stopped"),
            };
            (outcome, test_anchor_listings().load(Ordering::SeqCst))
        };
        let (parallel_error, parallel_listings) = walk();
        let (serial_error, serial_listings) = crate::live_index::store::with_serial_oracle(walk);
        assert_eq!(
            serial_error,
            "admitted source discovery exceeds its file bound"
        );
        assert_eq!(parallel_error, serial_error);
        assert_eq!(serial_listings, 19);
        assert!(
            parallel_listings < 200,
            "listed {parallel_listings} directories past the bound"
        );
    }

    #[test]
    fn batched_spot_check_keeps_sample_order() {
        let names: Vec<String> = (0..SNAPSHOT_VERIFY_STOP_EVERY + 9)
            .map(|i| format!("f{i:05}.rs"))
            .collect();
        let index = make_live_index_with_files(
            names
                .iter()
                .map(|name| (name.as_str(), b"fn f() {}\n".as_slice()))
                .collect(),
        );
        let view = capture_verify_view(&index);
        let hashes: HashMap<&str, (usize, &str)> = view
            .files
            .iter()
            .enumerate()
            .map(|(position, file)| {
                (
                    file.relative_path.as_str(),
                    (position, file.content_hash.as_str()),
                )
            })
            .collect();
        let (mismatches, unreadable) =
            spot_verify_sample_from_view_with(&view, 1.0, None, &|| false, |paths| {
                crate::live_index::store::ordered_parallel_map(paths, |path| {
                    let (position, hash) = hashes[path];
                    match position % 5 {
                        1 => None,
                        2 => Some("different".to_string()),
                        _ => Some(hash.to_string()),
                    }
                })
            })
            .expect("not stopped");
        let pick = |remainder: usize| -> Vec<String> {
            view.files
                .iter()
                .enumerate()
                .filter(|(position, _)| position % 5 == remainder)
                .map(|(_, file)| file.relative_path.clone())
                .collect()
        };
        assert_eq!(unreadable, pick(1));
        assert_eq!(mismatches, pick(2));
    }

    /// The stat pass and the spot check poll their stop check inside their
    /// loops, so a retired or retargeted verify does not finish a pass over a
    /// large repository first.
    #[test]
    fn stat_pass_and_spot_check_stop_at_their_checkpoints() {
        let tmp = TempDir::new().unwrap();
        let names: Vec<String> = (0..=SNAPSHOT_VERIFY_STOP_EVERY)
            .map(|i| format!("f{i}.rs"))
            .collect();
        let index = make_live_index_with_files(
            names
                .iter()
                .map(|name| (name.as_str(), b"fn f() {}\n".as_slice()))
                .collect(),
        );
        let view = capture_verify_view(&index);
        let polls = std::cell::Cell::new(0usize);
        let stop_at_second_check = || {
            polls.set(polls.get() + 1);
            polls.get() >= 2
        };

        assert!(
            stat_check_files_from_view(&view, &HashMap::new(), tmp.path(), &stop_at_second_check)
                .is_none()
        );
        assert_eq!(polls.get(), 2, "the stat pass stops at its in-loop check");
        polls.set(0);
        assert!(
            spot_verify_sample_from_view(&view, tmp.path(), 1.0, None, &stop_at_second_check)
                .is_none()
        );
        assert_eq!(polls.get(), 2, "the spot check stops at its in-loop check");
    }

    /// Each phase reports its own counter: the spot check does not show the
    /// stat pass as done, and the re-read does not inherit the spot count.
    #[test]
    fn snapshot_verify_progress_counts_each_phase_separately() {
        let progress = SnapshotVerifyProgress::started(SystemTime::now(), 100);
        progress.start_spot_check(10);
        progress.add_processed(3);
        assert!(
            progress
                .describe()
                .starts_with("phase=spot_check processed=3/10 restored_files=100"),
            "{}",
            progress.describe()
        );
        progress.start_reverify(5);
        assert!(
            progress
                .describe()
                .starts_with("phase=reverify processed=0/5 restored_files=100"),
            "{}",
            progress.describe()
        );
    }

    /// A snapshot-restored index carries no scout plan, so the watcher's fresh
    /// instance sweep has no prior entry to compare against. It must still
    /// leave rows that already match disk alone instead of re-admitting the
    /// whole restored repository one clone-and-publish at a time.
    #[cfg(feature = "server")]
    #[test]
    fn fresh_instance_sweep_skips_restored_rows_that_match_disk() {
        const FILES: usize = 20;
        let tmp = TempDir::new().unwrap();
        for i in 0..FILES {
            std::fs::write(
                tmp.path().join(format!("f{i}.rs")),
                format!("pub fn f{i}() {{}}\n"),
            )
            .unwrap();
        }
        let loaded = LiveIndex::load(tmp.path()).unwrap();
        checkpoint_shared_index(&loaded, tmp.path(), &project_local_placement(tmp.path())).unwrap();
        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let restored = crate::live_index::SharedIndexHandle::shared(snapshot_to_live_index(
            snapshot,
            tmp.path(),
        ));
        assert!(
            restored.scout_plan().is_none(),
            "precondition: a restored index has no scout plan to diff against"
        );
        // The verify resolved; restored rows are the sweep's again.
        assert!(restored.mark_snapshot_verify_completed_at_generation(
            restored.current_project_generation(),
            SnapshotVerifyReport::empty(),
        ));
        std::fs::write(tmp.path().join("f3.rs"), "pub fn f3() { let _ = 3; }\n").unwrap();

        let observer = verify_observer(tmp.path());
        let before = restored.published_generation().publication_generation;
        let repaired = crate::watcher::reconcile_stale_files_with_stop(
            tmp.path(),
            &restored,
            || false,
            restored.current_project_generation(),
            observer,
        );
        let publications = restored.published_generation().publication_generation - before;

        assert_eq!(repaired, 1, "only the edited file needs re-admission");
        assert!(
            publications <= 2,
            "{FILES} restored rows with one edit cost {publications} publications"
        );
        assert_eq!(
            restored.read().files["f3.rs"].content,
            b"pub fn f3() { let _ = 3; }\n"
        );
    }

    /// While a snapshot verify runs, the sweep defers every path, new files
    /// included: admitting them itself would cost one whole-index publication
    /// each, which the verify's single publication exists to avoid.
    #[cfg(feature = "server")]
    #[test]
    fn sweep_defers_new_files_while_a_verify_runs() {
        let tmp = TempDir::new().unwrap();
        let (restored, _) = restored_with_offline_edits(tmp.path(), 5, 1);
        std::fs::write(tmp.path().join("new.rs"), "pub fn new() {}\n").unwrap();
        let generation = restored.current_project_generation();
        let progress = SnapshotVerifyProgress::started(SystemTime::now(), 5);
        assert!(restored.mark_snapshot_verify_started_at_generation(generation, progress.clone()));
        progress.start_reverify(1);

        let before = restored.published_generation().publication_generation;
        let repaired = crate::watcher::reconcile_stale_files_with_stop(
            tmp.path(),
            &restored,
            || false,
            generation,
            verify_observer(tmp.path()),
        );

        assert_eq!(repaired, 0, "every path belongs to the running verify");
        assert_eq!(
            restored.published_generation().publication_generation,
            before,
            "a deferred sweep publishes nothing"
        );
        assert!(
            !restored.read().files.contains_key("new.rs"),
            "the sweep must not admit a new file while the verify runs"
        );
        assert_eq!(restored.read().files["f0.rs"].content, b"pub fn f0() {}\n");
    }

    /// A path deleted offline and recreated while the verify runs returns
    /// between the stat pass and the publication, which refuses its removal.
    /// When the path cannot be re-read either, the restored seed row is
    /// withheld, not served as current. Every build agrees: whatever the read
    /// gate reports withheld, no lane holds a row for.
    #[tokio::test]
    async fn background_verify_withholds_a_deleted_path_that_returns_unreadable() {
        const BACK: &str = "f2.rs";
        struct ClearInjection;
        impl Drop for ClearInjection {
            fn drop(&mut self) {
                *crate::live_index::single_file::test_scout_failure_path().lock() = None;
            }
        }
        let tmp = TempDir::new().unwrap();
        let (shared, snapshot_mtimes) = restored_with_offline_edits(tmp.path(), 5, 0);
        std::fs::remove_file(tmp.path().join(BACK)).unwrap();
        let _clear = ClearInjection;
        *crate::live_index::single_file::test_scout_failure_path().lock() = Some(BACK.to_string());

        let root = tmp.path().to_path_buf();
        let watched = shared.clone();
        background_verify_cancellable(
            shared.clone(),
            root.clone(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
            move || {
                // Once the stat pass has recorded the path as deleted, bring
                // it back before the publication re-checks its absence.
                let past_stat_pass = matches!(
                    &watched.read().snapshot_verify_state,
                    SnapshotVerifyState::Running(progress)
                        if !progress.describe().starts_with("phase=stat_pass")
                );
                if past_stat_pass && !root.join(BACK).exists() {
                    std::fs::write(root.join(BACK), "pub fn f2() { let _ = 2; }\n").unwrap();
                }
                false
            },
        )
        .await;

        let live = shared.read();
        assert!(tmp.path().join(BACK).exists(), "the path came back");
        assert!(
            live.unverified_since_restore(BACK).is_some(),
            "the path the verify could not reconcile is recorded: {:?}",
            live.snapshot_verify_state
        );
        assert!(
            !live.files.contains_key(BACK),
            "its restored seed row must not be served as current"
        );
        for path in live.withheld_since_restore().keys() {
            assert!(
                !live.files.contains_key(path),
                "{path} is reported withheld but a lane still holds its row"
            );
        }
    }

    /// A discovery failure is reported in its own field, with the project
    /// root elided: no absolute machine path lands in the mismatched paths or
    /// in status, and the verify still reports that it could not vouch.
    #[tokio::test]
    async fn background_verify_reports_a_discovery_failure_without_a_machine_path() {
        struct ClearInjection;
        impl Drop for ClearInjection {
            fn drop(&mut self) {
                *super::test_discovery_failure_root().lock() = None;
            }
        }
        let tmp = TempDir::new().unwrap();
        let (shared, snapshot_mtimes) = restored_with_offline_edits(tmp.path(), 3, 0);
        let _clear = ClearInjection;
        *super::test_discovery_failure_root().lock() = Some(tmp.path().to_path_buf());

        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        let live = shared.read();
        let SnapshotVerifyState::Completed(report) = &live.snapshot_verify_state else {
            panic!(
                "expected a completed verify: {:?}",
                live.snapshot_verify_state
            );
        };
        let root = tmp.path().display().to_string();
        let error = report
            .discovery_error
            .as_deref()
            .expect("the failure is recorded");
        assert!(
            error.contains("injected discovery failure under <project root>"),
            "{error}"
        );
        assert!(
            report.has_mismatches(),
            "the verify could not vouch for new files"
        );
        assert!(
            report
                .mismatched_paths
                .iter()
                .all(|path| !path.contains(&root)),
            "{:?}",
            report.mismatched_paths
        );
        #[cfg(feature = "server")]
        {
            let status = crate::protocol::format::snapshot_verify_status_line(
                IndexLoadSource::SnapshotRestore,
                &live.snapshot_verify_state,
            )
            .expect("a restore reports its verify");
            assert!(!status.contains(&root), "{status}");
            assert!(status.contains("discovery_error="), "{status}");
        }
    }

    /// A new file whose canonical read fails is withheld with no row. The
    /// verify runs with a scout failure injected for it.
    #[cfg(feature = "server")]
    fn withheld_new_file_without_a_row(root: &Path) -> crate::live_index::store::SharedIndex {
        let (shared, snapshot_mtimes) = restored_with_offline_edits(root, 3, 0);
        std::fs::write(root.join("n.rs"), "pub fn n() {}\n").unwrap();
        *crate::live_index::single_file::test_scout_failure_path().lock() =
            Some("n.rs".to_string());
        block_on_background_verify_for_test(shared.clone(), root, snapshot_mtimes);
        *crate::live_index::single_file::test_scout_failure_path().lock() = None;
        {
            let live = shared.read();
            assert!(live.unverified_since_restore("n.rs").is_some());
            assert!(!live.files.contains_key("n.rs"), "it never had a row");
        }
        shared
    }

    /// A withheld path with no row that is then deleted is settled by the
    /// confirmed removal, not withheld forever.
    #[cfg(feature = "server")]
    #[test]
    fn withheld_path_without_a_row_is_released_when_deleted() {
        let tmp = TempDir::new().unwrap();
        let shared = withheld_new_file_without_a_row(tmp.path());
        std::fs::remove_file(tmp.path().join("n.rs")).unwrap();

        crate::live_index::single_file::maybe_reindex(
            "n.rs",
            &tmp.path().join("n.rs"),
            &shared,
            None::<LanguageId>,
            shared.current_project_generation(),
        );

        let live = shared.read();
        assert!(
            live.unverified_since_restore("n.rs").is_none(),
            "a deleted withheld path must be released"
        );
        assert!(crate::protocol::read_gate::refuse_by_policy(&live, "n.rs").is_none());
    }

    /// Releasing a withheld path that holds no row, catalog entry or scout
    /// entry changes no content, so the publication keeps the content
    /// generation and the knowledge bridge.
    #[cfg(feature = "server")]
    #[test]
    fn releasing_a_withheld_path_alone_keeps_the_content_generation() {
        let tmp = TempDir::new().unwrap();
        let shared = withheld_new_file_without_a_row(tmp.path());
        std::fs::remove_file(tmp.path().join("n.rs")).unwrap();
        let before = shared.published_generation();
        assert!(
            before
                .live
                .manifest_entries
                .iter()
                .all(|entry| entry.path.normalized_utf8.as_deref() != Some("n.rs")),
            "the release is the only thing held"
        );
        assert!(shared.scout_plan().is_none_or(|plan| {
            plan.entries
                .iter()
                .all(|entry| entry.path.normalized_utf8.as_deref() != Some("n.rs"))
        }));

        let removal = shared.remove_file_if_absent_at_publication_fence_with_receipt(
            "n.rs",
            &tmp.path().join("n.rs"),
            shared.publication_fence(),
        );

        assert!(matches!(
            removal,
            crate::live_index::store::FencedRemoval::Removed(_)
        ));
        let after = shared.published_generation();
        assert!(after.live.unverified_since_restore("n.rs").is_none());
        assert!(after.publication_generation > before.publication_generation);
        assert_eq!(after.content_generation, before.content_generation);
        assert!(Arc::ptr_eq(&after.bridge, &before.bridge));
    }

    /// A withheld path that still exists but is now excluded by policy (here
    /// an `.ignore` rule) is released by the complete sweep that no longer
    /// sees it, instead of being refused by the absence check forever.
    #[cfg(feature = "server")]
    #[test]
    fn complete_sweep_releases_a_withheld_path_excluded_by_policy() {
        let tmp = TempDir::new().unwrap();
        let shared = withheld_new_file_without_a_row(tmp.path());
        std::fs::write(tmp.path().join(".ignore"), "n.rs\n").unwrap();

        crate::watcher::reconcile_stale_files_with_stop(
            tmp.path(),
            &shared,
            || false,
            shared.current_project_generation(),
            verify_observer(tmp.path()),
        );

        assert!(tmp.path().join("n.rs").exists());
        assert!(shared.read().unverified_since_restore("n.rs").is_none());
    }

    /// A complete sweep that no longer sees a withheld path settles it once
    /// its absence is confirmed, even with no watcher event for the delete.
    #[cfg(feature = "server")]
    #[test]
    fn complete_sweep_releases_a_withheld_path_it_no_longer_sees() {
        let tmp = TempDir::new().unwrap();
        let shared = withheld_new_file_without_a_row(tmp.path());
        std::fs::remove_file(tmp.path().join("n.rs")).unwrap();

        crate::watcher::reconcile_stale_files_with_stop(
            tmp.path(),
            &shared,
            || false,
            shared.current_project_generation(),
            verify_observer(tmp.path()),
        );

        assert!(shared.read().unverified_since_restore("n.rs").is_none());
    }

    /// The fresh-instance sweep defers while the verify runs and claims no
    /// reconcile for it. When the verify completes, one sweep runs at once,
    /// long before the periodic interval, and admits a file created while
    /// the daemon was down.
    #[cfg(feature = "server")]
    #[tokio::test(flavor = "multi_thread")]
    async fn watcher_sweeps_once_when_the_deferred_verify_completes() {
        let tmp = TempDir::new().unwrap();
        let (restored, _) = restored_with_offline_edits(tmp.path(), 3, 0);
        std::fs::write(tmp.path().join("offline.rs"), "pub fn offline() {}\n").unwrap();
        let generation = restored.current_project_generation();
        assert!(restored.mark_snapshot_verify_started_at_generation(
            generation,
            SnapshotVerifyProgress::started(SystemTime::now(), 3),
        ));
        let info = Arc::new(parking_lot::Mutex::new(
            crate::watcher::WatcherInfo::default(),
        ));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = tokio::spawn(crate::watcher::run_watcher_with_stop(
            tmp.path().to_path_buf(),
            restored.clone(),
            Arc::clone(&info),
            Arc::clone(&stop),
        ));
        let wait_for = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(25));
            }
        };
        wait_for("the watcher to go active", &|| {
            info.lock().state == crate::watcher::WatcherState::Active
        });
        assert!(
            info.lock().last_reconcile_at.is_none(),
            "a sweep that deferred observed nothing and must not claim a reconcile"
        );
        assert!(!restored.read().files.contains_key("offline.rs"));

        assert!(restored.mark_snapshot_verify_completed_at_generation(
            generation,
            SnapshotVerifyReport::empty(),
        ));
        wait_for("the post-verify sweep", &|| {
            restored.read().files.contains_key("offline.rs")
        });
        wait_for("the reconcile stamp", &|| {
            info.lock().last_reconcile_at.is_some()
        });

        stop.store(true, std::sync::atomic::Ordering::Release);
        tokio::time::timeout(Duration::from_secs(5), watcher)
            .await
            .expect("the watcher stops")
            .expect("the watcher does not panic");
    }

    /// A verify that completes while the fresh-instance sweep defers to it
    /// still gets its post-verify sweep, well before the periodic interval.
    #[cfg(feature = "server")]
    #[tokio::test(flavor = "multi_thread")]
    async fn watcher_sweeps_after_a_verify_that_completes_during_the_fresh_sweep() {
        let tmp = TempDir::new().unwrap();
        let (restored, _) = restored_with_offline_edits(tmp.path(), 3, 0);
        std::fs::write(tmp.path().join("offline.rs"), "pub fn offline() {}\n").unwrap();
        let generation = restored.current_project_generation();
        assert!(restored.mark_snapshot_verify_started_at_generation(
            generation,
            SnapshotVerifyProgress::started(SystemTime::now(), 3),
        ));
        let completer = restored.clone();
        *crate::watcher::AFTER_FRESH_INSTANCE_SWEEP.lock() = Some(Box::new(move || {
            assert!(completer.mark_snapshot_verify_completed_at_generation(
                generation,
                SnapshotVerifyReport::empty(),
            ));
        }));
        let info = Arc::new(parking_lot::Mutex::new(
            crate::watcher::WatcherInfo::default(),
        ));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = tokio::spawn(crate::watcher::run_watcher_with_stop(
            tmp.path().to_path_buf(),
            restored.clone(),
            Arc::clone(&info),
            Arc::clone(&stop),
        ));

        let deadline = Instant::now() + Duration::from_secs(10);
        while !restored.read().files.contains_key("offline.rs") {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the post-verify sweep"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        stop.store(true, std::sync::atomic::Ordering::Release);
        tokio::time::timeout(Duration::from_secs(5), watcher)
            .await
            .expect("the watcher stops")
            .expect("the watcher does not panic");
    }

    /// A restored file replaced by a symlink while the daemon was down: the
    /// verify's re-read is held to the single-path lane's never-follow rule,
    /// so the link target's bytes are never published under the in-repo name.
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn background_verify_does_not_follow_a_symlink_swapped_in_offline() {
        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret.rs"), "pub fn leaked() {}\n").unwrap();
        let (shared, snapshot_mtimes) = restored_with_offline_edits(tmp.path(), 3, 0);
        std::fs::remove_file(tmp.path().join("f1.rs")).unwrap();
        #[cfg(unix)]
        let linked =
            std::os::unix::fs::symlink(outside.path().join("secret.rs"), tmp.path().join("f1.rs"));
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(
            outside.path().join("secret.rs"),
            tmp.path().join("f1.rs"),
        );
        if let Err(error) = linked {
            eprintln!("cannot create a file symlink here ({error}); skipped");
            return;
        }

        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        let live = shared.read();
        assert!(
            live.files
                .get("f1.rs")
                .is_none_or(|file| !String::from_utf8_lossy(&file.content).contains("leaked")),
            "the verify published a symlink target's bytes under the in-repo name"
        );
    }

    /// An alias spelling of a withheld path is refused before any read, and it
    /// neither releases the withheld entry nor publishes anything. Only the
    /// file's own name releases it.
    #[cfg(feature = "server")]
    #[test]
    fn an_alias_spelling_never_releases_a_withheld_path() {
        const BROKEN: &str = "f1.rs";
        let tmp = TempDir::new().unwrap();
        let (shared, snapshot_mtimes) = restored_with_offline_edits(tmp.path(), 3, 2);
        *crate::live_index::single_file::test_scout_failure_path().lock() =
            Some(BROKEN.to_string());
        block_on_background_verify_for_test(shared.clone(), tmp.path(), snapshot_mtimes);
        *crate::live_index::single_file::test_scout_failure_path().lock() = None;
        assert!(shared.read().unverified_since_restore(BROKEN).is_some());

        let probe = tmp.path().join("case_probe.tmp");
        std::fs::write(&probe, b"").unwrap();
        let case_insensitive = tmp.path().join("CASE_PROBE.TMP").exists();
        std::fs::remove_file(&probe).unwrap();
        let mut aliases = vec!["./f1.rs", "f1.rs."];
        if case_insensitive {
            aliases.push("F1.RS");
        }
        for alias in aliases {
            let before = shared.published_generation().publication_generation;
            crate::live_index::single_file::maybe_reindex(
                alias,
                &tmp.path().join(alias),
                &shared,
                None::<LanguageId>,
                shared.current_project_generation(),
            );
            let live = shared.read();
            assert!(
                live.unverified_since_restore(BROKEN).is_some(),
                "{alias} released the withheld path"
            );
            assert!(!live.files.contains_key(alias), "{alias} was published");
            assert_eq!(
                shared.published_generation().publication_generation,
                before,
                "{alias} published something"
            );
        }

        crate::live_index::single_file::maybe_reindex(
            BROKEN,
            &tmp.path().join(BROKEN),
            &shared,
            None::<LanguageId>,
            shared.current_project_generation(),
        );
        assert!(shared.read().unverified_since_restore(BROKEN).is_none());
    }

    /// A path withheld because its read failed is retried by every sweep, even
    /// after a published scout plan records it as unchanged on disk.
    #[cfg(feature = "server")]
    #[test]
    fn sweep_retries_a_withheld_path_until_it_reads() {
        const BROKEN: &str = "f1.rs";
        struct ClearInjection;
        impl Drop for ClearInjection {
            fn drop(&mut self) {
                *crate::live_index::single_file::test_scout_failure_path().lock() = None;
            }
        }
        let tmp = TempDir::new().unwrap();
        let (shared, snapshot_mtimes) = restored_with_offline_edits(tmp.path(), 3, 2);
        let _clear = ClearInjection;
        *crate::live_index::single_file::test_scout_failure_path().lock() =
            Some(BROKEN.to_string());
        block_on_background_verify_for_test(shared.clone(), tmp.path(), snapshot_mtimes);
        assert!(shared.read().unverified_since_restore(BROKEN).is_some());
        let sweep = || {
            crate::watcher::reconcile_stale_files_with_stop(
                tmp.path(),
                &shared,
                || false,
                shared.current_project_generation(),
                verify_observer(tmp.path()),
            )
        };

        // The read still fails; this sweep publishes the plan that lists the
        // path as seen.
        sweep();
        assert!(shared.read().unverified_since_restore(BROKEN).is_some());
        assert!(
            shared.scout_plan().is_some(),
            "the sweep published its plan"
        );

        // The failure was transient. The next sweep retries and releases it.
        *crate::live_index::single_file::test_scout_failure_path().lock() = None;
        sweep();
        let live = shared.read();
        assert!(live.unverified_since_restore(BROKEN).is_none());
        assert_eq!(live.files[BROKEN].content, b"pub fn f1() { let _ = 1; }\n");
    }

    /// Cost bound: one publication rebuilds the whole index's derived state,
    /// so the verify must not publish per changed file, nor per batch. The
    /// running mark plus one publication for the whole changed set, whatever K.
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn background_verify_publishes_changed_files_in_batches() {
        const CHANGED: usize = 600;
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        let paths: Vec<String> = (0..CHANGED).map(|i| format!("src/f{i}.rs")).collect();
        let original: Vec<Vec<u8>> = (0..CHANGED)
            .map(|i| format!("pub fn f{i}() {{}}\n").into_bytes())
            .collect();
        for (path, content) in paths.iter().zip(&original) {
            std::fs::write(tmp.path().join(path), content).unwrap();
        }
        let index = make_live_index_with_files(
            paths
                .iter()
                .zip(&original)
                .map(|(path, content)| (path.as_str(), content.as_slice()))
                .collect(),
        );
        serialize_index(&index, tmp.path()).expect("serialize should succeed");
        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect::<HashMap<_, _>>();
        // Offline edit of every file: sizes change, so the stat pass flags all.
        for (i, path) in paths.iter().enumerate() {
            std::fs::write(
                tmp.path().join(path),
                format!("pub fn f{i}() {{ let _ = {i}; }}\n"),
            )
            .unwrap();
        }
        let shared = crate::live_index::SharedIndexHandle::shared(snapshot_to_live_index(
            snapshot,
            tmp.path(),
        ));
        let before = shared.published_generation().publication_generation;

        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        let after = shared.published_generation();
        assert_eq!(
            after.live.snapshot_verify_state,
            SnapshotVerifyState::completed_without_mismatches()
        );
        for (i, path) in paths.iter().enumerate() {
            let expected = format!("pub fn f{i}() {{ let _ = {i}; }}\n");
            assert_eq!(
                after
                    .live
                    .files
                    .get(path)
                    .map(|file| file.content.as_slice()),
                Some(expected.as_bytes()),
                "{path} must carry its on-disk bytes after verify"
            );
        }
        let publications = after.publication_generation - before;
        let bound = 2;
        assert!(
            publications <= bound,
            "{CHANGED} changed files cost {publications} publications; bound is {bound}"
        );
    }

    #[tokio::test]
    async fn test_background_verify_deleted_file_changes_published_counts() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("src").join("main.rs");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, b"fn main() {}\n").unwrap();

        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        serialize_index(&index, tmp.path()).expect("serialize should succeed");

        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect::<HashMap<_, _>>();
        let loaded = snapshot_to_live_index(snapshot, tmp.path());
        let shared = crate::live_index::SharedIndexHandle::shared(loaded);

        let before = shared.published_state();
        assert_eq!(before.file_count, 1);
        assert_eq!(before.partial_parse_count, 0);
        assert_eq!(before.failed_count, 0);

        std::fs::remove_file(&file_path).expect("remove indexed file");
        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        let published = shared.published_state();
        assert!(
            published.generation >= 2,
            "expected published generation to advance through verify transitions"
        );
        assert_eq!(
            published.snapshot_verify_state,
            SnapshotVerifyState::completed_without_mismatches()
        );
        assert_eq!(published.file_count, 0);
        assert_eq!(published.parsed_count, 0);
        assert_eq!(published.partial_parse_count, 0);
        assert_eq!(published.failed_count, 0);
    }

    #[test]
    fn background_verify_deleted_file_removal_refuses_disk_recreation() {
        let tmp = TempDir::new().unwrap();
        let relative_path = "src/main.rs";
        let file_path = tmp.path().join(relative_path);
        let shared = crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(
            vec![(relative_path, b"fn before() {}\n")],
        ));

        assert!(
            !file_path.exists(),
            "the verifier's stat observation starts from disk absence"
        );
        let before = shared.publication_fence();

        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, b"fn recreated() {}\n").unwrap();

        let receipt = shared
            .publish_snapshot_verify_at_generation(
                before.project_generation,
                &[(relative_path.to_string(), file_path.clone())],
                Vec::new(),
                None,
            )
            .expect("same project");
        assert_eq!(
            receipt.refused,
            vec![relative_path.to_string()],
            "a disk recreation after stat must reject snapshot cleanup"
        );
        assert!(receipt.removed.is_empty());
        assert_eq!(
            shared.publication_fence(),
            before,
            "a refusal must not publish"
        );
        assert!(
            shared.read().get_file(relative_path).is_some(),
            "the last-valid indexed entry must survive the rejected removal"
        );
    }

    /// T038 round-1 (A-W5): the caller must be able to tell "actually
    /// removed" from "nothing was held" — a path never indexed and never on
    /// disk confirms absence but has no removal to observe or publish.
    #[test]
    fn background_verify_deleted_file_removal_distinguishes_removed_from_nothing_held() {
        let tmp = TempDir::new().unwrap();
        let held_path = "src/main.rs";
        let shared = crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(
            vec![(held_path, b"fn before() {}\n")],
        ));
        let fence = shared.publication_fence();

        let receipt = shared
            .publish_snapshot_verify_at_generation(
                fence.project_generation,
                &[(held_path.to_string(), tmp.path().join(held_path))],
                Vec::new(),
                None,
            )
            .expect("same project");
        assert_eq!(
            receipt.removed,
            vec![held_path.to_string()],
            "a held path confirmed absent must be REMOVED and observed"
        );
        let after_removal = shared.publication_fence();
        assert!(
            after_removal != fence,
            "an actual removal must publish (the fence must move)"
        );

        let receipt = shared
            .publish_snapshot_verify_at_generation(
                fence.project_generation,
                &[(
                    "src/never_held.rs".to_string(),
                    tmp.path().join("src/never_held.rs"),
                )],
                Vec::new(),
                None,
            )
            .expect("same project");
        assert!(
            receipt.removed.is_empty() && receipt.refused.is_empty(),
            "a never-held path has nothing to remove — NothingHeld, not Removed"
        );
        assert_eq!(
            shared.publication_fence(),
            after_removal,
            "a NothingHeld outcome must not publish"
        );
    }

    /// Per-path fence: a row another writer republished after the stat pass
    /// is left as the newer version, never overwritten with the verify's
    /// older read.
    #[test]
    fn snapshot_verify_batch_refuses_a_row_another_writer_moved() {
        let tmp = TempDir::new().unwrap();
        let relative_path = "src/main.rs";
        let file_path = tmp.path().join(relative_path);
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, b"fn on_disk() {}\n").unwrap();
        let shared = crate::live_index::SharedIndexHandle::shared(make_live_index_with_files(
            vec![(relative_path, b"fn before() {}\n")],
        ));
        let generation = shared.current_project_generation();
        let base_hash = shared.read().files[relative_path].content_hash.clone();
        let scouted = crate::discovery::scout_single_path(relative_path, &file_path).unwrap();

        let watcher_row = make_indexed_file(relative_path, b"fn watcher_won() {}\n");
        assert!(shared.update_file_at_generation(relative_path, watcher_row, generation));
        let before = shared.publication_fence();

        let receipt = shared
            .publish_snapshot_verify_at_generation(
                generation,
                &[],
                vec![crate::live_index::store::SnapshotVerifiedFile {
                    path: relative_path.to_string(),
                    scouted,
                    admission: crate::live_index::store::SnapshotVerifiedAdmission::Indexed {
                        file: Box::new(make_indexed_file(relative_path, b"fn on_disk() {}\n")),
                        targets: crate::domain::IndexTargets::Code,
                    },
                    base_hash: Some(base_hash),
                }],
                None,
            )
            .expect("same project");
        assert_eq!(receipt.superseded, vec![relative_path.to_string()]);
        assert!(receipt.indexed.is_empty() && receipt.refused.is_empty());
        assert_eq!(shared.publication_fence(), before);
        assert_eq!(
            shared.read().files[relative_path].content,
            b"fn watcher_won() {}\n"
        );
    }

    #[tokio::test]
    async fn test_background_verify_records_spot_verify_mismatch_paths() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("src").join("main.rs");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, b"fn main() {}\n").unwrap();
        let modified = std::fs::metadata(&file_path).unwrap().modified().unwrap();
        let disk_mtime = modified
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let mut index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        index.files.insert(
            "src/main.rs".to_string(),
            Arc::new(make_indexed_file("src/main.rs", b"fn main() {}\n").with_mtime(disk_mtime)),
        );
        serialize_index(&index, tmp.path()).expect("serialize should succeed");

        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect::<HashMap<_, _>>();
        let loaded = snapshot_to_live_index(snapshot, tmp.path());
        let shared = crate::live_index::SharedIndexHandle::shared(loaded);
        std::fs::write(&file_path, b"fn alt1() {}\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file_path)
            .unwrap()
            .set_modified(modified)
            .unwrap();

        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        let published = shared.published_state();
        match &published.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => {
                assert_eq!(report.mismatch_count, 1);
                assert_eq!(report.mismatched_paths, vec!["src/main.rs".to_string()]);
                assert_eq!(report.omitted_path_count(), 0);
                assert_eq!(
                    report.reason.as_deref(),
                    Some("1 restored files had changed content behind an unchanged size and mtime"),
                    "a verify that leaves mismatches must say why"
                );
            }
            other => panic!("expected completed snapshot verify report, got {other:?}"),
        }
        assert_ne!(
            published.status,
            crate::live_index::store::PublishedIndexStatus::Loading,
            "an unreconciled verify must not hold the index in Loading"
        );
        assert!(
            matches!(
                shared.freshness_status().as_ref(),
                crate::domain::FreshnessStatus::Degraded { reason_codes, .. }
                    if reason_codes.contains(&crate::domain::FreshnessReason::SnapshotVerificationFailed)
            ),
            "an unreconciled verify must degrade freshness, observed {:?}",
            shared.freshness_status()
        );
    }

    #[cfg(any(feature = "server", feature = "embed"))]
    #[tokio::test]
    async fn test_background_verify_rereads_stat_changed_through_the_canonical_seam() {
        // Embed and server share one contract: a file the stat-check flags as
        // changed is re-read through the source-anchor seam, not folded into
        // mismatches unread. Isolate the stat-only path — identical content on
        // disk and in the snapshot (so spot_verify sees no mismatch), but the
        // recorded snapshot mtime is older than the on-disk mtime (so stat_check
        // flags it changed). The re-read then reconciles it.
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("src").join("main.rs");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, b"fn main() {}\n").unwrap();
        let disk_mtime = std::fs::metadata(&file_path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(0);

        let mut index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        index.files.insert(
            "src/main.rs".to_string(),
            Arc::new(make_indexed_file("src/main.rs", b"fn main() {}\n")),
        );
        serialize_index(&index, tmp.path()).expect("serialize should succeed");

        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let mut snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect::<HashMap<_, _>>();
        // `build_snapshot` re-stats the disk mtime, so the recorded mtime currently
        // equals the on-disk mtime. Force it OLDER so `stat_check_files_from_view`
        // reports the file as changed while the byte-identical content keeps the
        // spot sample clean — isolating the stat-changed re-read path.
        snapshot_mtimes.insert("src/main.rs".to_string(), disk_mtime.saturating_sub(1_000));

        let loaded = snapshot_to_live_index(snapshot, tmp.path());
        let shared = crate::live_index::SharedIndexHandle::shared(loaded);

        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        let published = shared.published_state();
        match &published.snapshot_verify_state {
            SnapshotVerifyState::Completed(report) => {
                assert!(
                    report.mismatched_paths.is_empty() && report.unverified.is_empty(),
                    "a stat-changed file the re-read reconciles is not a mismatch: {report:?}"
                );
            }
            other => panic!("expected completed snapshot verify report, got {other:?}"),
        }
        assert_eq!(
            shared
                .read()
                .files
                .get("src/main.rs")
                .map(|file| file.content.as_slice()),
            Some(b"fn main() {}\n".as_slice()),
            "the re-read keeps the reconciled row"
        );
        assert!(
            !matches!(
                &*shared.freshness_status(),
                crate::domain::FreshnessStatus::Degraded { reason_codes, .. }
                    if reason_codes
                        .contains(&crate::domain::FreshnessReason::SnapshotVerificationFailed)
            ),
            "a reconciled verify must not degrade freshness, got {:?}",
            shared.freshness_status()
        );
    }

    #[test]
    fn test_build_snapshot_resolves_mtime_against_project_root() {
        let tmp = TempDir::new().unwrap();
        let project_root = tmp.path().join("project");
        let file_path = project_root.join("src").join("main.rs");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, b"fn main() {}\n").unwrap();

        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);
        let snapshot = build_snapshot(capture_snapshot_build_input(&index), &project_root);

        let expected_mtime = std::fs::metadata(&file_path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        assert_eq!(
            snapshot.files.get("src/main.rs").unwrap().mtime_secs,
            expected_mtime
        );
    }

    #[test]
    fn test_capture_verify_view_sorts_paths() {
        let index = make_live_index_with_files(vec![
            ("src/z.rs", b"fn z() {}\n"),
            ("src/a.rs", b"fn a() {}\n"),
            ("src/m.rs", b"fn m() {}\n"),
        ]);

        let view = capture_verify_view(&index);
        let paths: Vec<&str> = view
            .files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();

        assert_eq!(paths, vec!["src/a.rs", "src/m.rs", "src/z.rs"]);
    }

    #[test]
    fn test_round_trip_multiple_files() {
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![
            ("a.rs", b"fn alpha() {}"),
            ("b.rs", b"fn beta() {}"),
            ("c.py", b"def gamma(): pass"),
        ]);

        serialize_index(&index, tmp.path()).expect("serialize should succeed");

        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let loaded = snapshot_to_live_index(snapshot, tmp.path());

        assert_eq!(loaded.files.len(), 3);
        assert!(loaded.files.contains_key("a.rs"));
        assert!(loaded.files.contains_key("b.rs"));
        assert!(loaded.files.contains_key("c.py"));
    }

    #[test]
    fn test_round_trip_preserves_parse_status_variants() {
        let tmp = TempDir::new().unwrap();
        let mut file_map: HashMap<String, Arc<IndexedFile>> = HashMap::new();

        let partial_diagnostic = crate::domain::ParseDiagnostic {
            parser: "toml_edit".to_string(),
            message: "missing closing quote".to_string(),
            line: Some(4),
            column: Some(17),
            byte_span: Some((43, 56)),
            fallback_used: true,
        };
        let failed_diagnostic = crate::domain::ParseDiagnostic {
            parser: "toml_edit".to_string(),
            message: "invalid table header".to_string(),
            line: Some(1),
            column: Some(2),
            byte_span: Some((0, 8)),
            fallback_used: false,
        };

        file_map.insert(
            "ok.rs".to_string(),
            Arc::new(IndexedFile {
                relative_path: "ok.rs".to_string(),
                language: LanguageId::Rust,
                classification: crate::domain::FileClassification::for_code_path("ok.rs"),
                content: b"fn foo() {}".to_vec(),
                symbols: vec![],
                parse_status: ParseStatus::Parsed,
                parse_diagnostic: None,
                byte_len: 11,
                content_hash: "hash1".to_string(),
                references: vec![],
                alias_map: HashMap::new(),
                mtime_secs: 0,
                secrets: None,
            }),
        );

        file_map.insert(
            "partial.toml".to_string(),
            Arc::new(IndexedFile {
                relative_path: "partial.toml".to_string(),
                language: LanguageId::Toml,
                classification: crate::domain::FileClassification::for_code_path("partial.toml"),
                content: b"[package]\nname = \"symforge\"\ninvalid = \"unterminated\n".to_vec(),
                symbols: vec![],
                parse_status: ParseStatus::PartialParse {
                    warning: partial_diagnostic.summary(),
                },
                parse_diagnostic: Some(partial_diagnostic.clone()),
                byte_len: 52,
                content_hash: "hash2".to_string(),
                references: vec![],
                alias_map: HashMap::new(),
                mtime_secs: 0,
                secrets: None,
            }),
        );

        file_map.insert(
            "fail.toml".to_string(),
            Arc::new(IndexedFile {
                relative_path: "fail.toml".to_string(),
                language: LanguageId::Toml,
                classification: crate::domain::FileClassification::for_code_path("fail.toml"),
                content: b"[invalid\nno closing".to_vec(),
                symbols: vec![],
                parse_status: ParseStatus::Failed {
                    error: failed_diagnostic.summary(),
                },
                parse_diagnostic: Some(failed_diagnostic.clone()),
                byte_len: 19,
                content_hash: "hash3".to_string(),
                references: vec![],
                alias_map: HashMap::new(),
                mtime_secs: 0,
                secrets: None,
            }),
        );

        let trigram_index = crate::live_index::trigram::TrigramIndex::build_from_files(&file_map);
        let mut index = LiveIndex {
            files: file_map,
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

        serialize_index(&index, tmp.path()).expect("serialize should succeed");
        let snapshot = load_snapshot(tmp.path()).expect("load should succeed");
        let loaded = snapshot_to_live_index(snapshot, tmp.path());

        assert_eq!(
            loaded.files.get("ok.rs").unwrap().parse_status,
            ParseStatus::Parsed
        );

        let partial = loaded.files.get("partial.toml").unwrap();
        assert!(matches!(
            partial.parse_status,
            ParseStatus::PartialParse { .. }
        ));
        assert_eq!(partial.parse_diagnostic, Some(partial_diagnostic));

        let failed = loaded.files.get("fail.toml").unwrap();
        assert!(matches!(failed.parse_status, ParseStatus::Failed { .. }));
        assert_eq!(failed.parse_diagnostic, Some(failed_diagnostic));
    }

    // ── Format pin: query equivalence across persist → restore ────────────────

    // Tripwire: bumping the persisted-index format version MUST be a deliberate
    // decision. If this assertion fails, the format is changing — stop and
    // escalate per `.octogent/tentacles/live-index/CONTEXT.md` §No-surprise rule.
    //
    // 7 → 8 (Feature 020 Slice 4 activation cut): the deliberate, frozen
    // decision is 020:T065 ("Bump the snapshot format ... in
    // src/live_index/persist.rs"). Format-7 files are preserved V10 seeds —
    // never restored, never destroyed
    // (`a_v10_format_snapshot_is_a_preserved_seed_never_authority`).
    // 8 → 9 persists the trigram index so warm restore does not rebuild it.
    // Format 8 and earlier stay prior-format seeds (`prior_format_snapshot_is_peeked_and_not_restored`).
    #[test]
    fn test_persist_format_version_is_pinned() {
        assert_eq!(
            CURRENT_VERSION, 14,
            "persist format version changed — a format bump breaks every existing \
             user's .symforge/index.bin and requires orchestrator approval"
        );
    }

    /// Round-trip regression on a non-trivial index spanning 3 languages, a
    /// cross-file reference, and a partial-parse diagnostic. Asserts that a
    /// representative set of public query functions returns identical results
    /// before and after `persist → restore`. This is the contract that protects
    /// existing users from silent format regressions.
    #[test]
    fn test_round_trip_preserves_query_equivalence_multilang_xref_partial() {
        use crate::domain::{ReferenceKind, SymbolKind};

        let tmp = TempDir::new().unwrap();

        // ── Build a non-trivial index ─────────────────────────────────────────
        // Rust file: defines `my_func`, calls `other_func` (xref into Python).
        let rust_content = b"fn my_func() { other_func(); }";
        let rust_symbol = SymbolRecord {
            name: "my_func".to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range: (0, 11),
            item_byte_range: Some((0, 30)),
            line_range: (0, 0),
            doc_byte_range: None,
        };
        let rust_xref = ReferenceRecord {
            name: "other_func".to_string(),
            qualified_name: None,
            kind: ReferenceKind::Call,
            byte_range: (15, 25),
            line_range: (0, 0),
            enclosing_symbol_index: Some(0),
        };

        // Python file: defines `other_func`. Carries a partial-parse diagnostic.
        let python_content = b"def other_func():\n    pass\n";
        let python_symbol = SymbolRecord {
            name: "other_func".to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range: (0, 17),
            item_byte_range: Some((0, 27)),
            line_range: (0, 1),
            doc_byte_range: None,
        };
        let python_diagnostic = crate::domain::ParseDiagnostic {
            parser: "tree_sitter_python".to_string(),
            message: "unterminated decorator".to_string(),
            line: Some(1),
            column: Some(0),
            byte_span: Some((0, 3)),
            fallback_used: true,
        };

        // TypeScript file: defines `render`, no xrefs, parses cleanly.
        let ts_content = b"export function render(): void {}";
        let ts_symbol = SymbolRecord {
            name: "render".to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range: (7, 29),
            item_byte_range: Some((0, 33)),
            line_range: (0, 0),
            doc_byte_range: None,
        };

        let mut alias_map = HashMap::new();
        alias_map.insert("Map".to_string(), "HashMap".to_string());

        let rust_file = IndexedFile {
            relative_path: "src/foo.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path("src/foo.rs"),
            content: rust_content.to_vec(),
            symbols: vec![rust_symbol],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: rust_content.len() as u64,
            content_hash: crate::hash::digest_hex(rust_content),
            references: vec![rust_xref],
            alias_map,
            mtime_secs: 0,
            secrets: None,
        };
        let python_file = IndexedFile {
            relative_path: "src/bar.py".to_string(),
            language: LanguageId::Python,
            classification: crate::domain::FileClassification::for_code_path("src/bar.py"),
            content: python_content.to_vec(),
            symbols: vec![python_symbol],
            parse_status: ParseStatus::PartialParse {
                warning: python_diagnostic.summary(),
            },
            parse_diagnostic: Some(python_diagnostic),
            byte_len: python_content.len() as u64,
            content_hash: crate::hash::digest_hex(python_content),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };
        let ts_file = IndexedFile {
            relative_path: "src/baz.ts".to_string(),
            language: LanguageId::TypeScript,
            classification: crate::domain::FileClassification::for_code_path("src/baz.ts"),
            content: ts_content.to_vec(),
            symbols: vec![ts_symbol],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: ts_content.len() as u64,
            content_hash: crate::hash::digest_hex(ts_content),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        };

        let mut file_map: HashMap<String, Arc<IndexedFile>> = HashMap::new();
        file_map.insert("src/foo.rs".to_string(), Arc::new(rust_file));
        file_map.insert("src/bar.py".to_string(), Arc::new(python_file));
        file_map.insert("src/baz.ts".to_string(), Arc::new(ts_file));

        let trigram_index = crate::live_index::trigram::TrigramIndex::build_from_files(&file_map);
        let mut before = LiveIndex {
            files: file_map,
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
            trigram_index,
            gitignore: None,
            manifest_entries: Vec::new(),
            coupling_store: None,
            local_empty_reason: Arc::new(parking_lot::RwLock::new(None)),
            indexed_root: None,
            restore_unproven_paths: Vec::new(),
        };
        before.rebuild_reverse_index();
        before.rebuild_path_indices();

        // ── Persist, then restore ─────────────────────────────────────────────
        serialize_index(&before, tmp.path()).expect("serialize should succeed");

        // Tripwire on the serialized version field itself.
        let raw = std::fs::read(tmp.path().join(".symforge").join("index.bin")).unwrap();
        let decoded: IndexSnapshot = decode_snapshot(&raw).expect("persisted snapshot decodes");
        assert_eq!(
            decoded.version, CURRENT_VERSION,
            "serialized snapshot must carry CURRENT_VERSION"
        );

        let snapshot = load_snapshot(tmp.path()).expect("snapshot should load");
        let mut after = snapshot_to_live_index(snapshot, tmp.path());
        // Query equivalence covers post-verify semantics; the Pending gate is
        // exercised separately in `verifying_snapshot_is_not_query_ready`.
        after.mark_snapshot_verify_completed(Vec::new());

        // ── Query equivalence ────────────────────────────────────────────────

        // Scalars
        assert_eq!(before.file_count(), after.file_count(), "file_count");
        assert_eq!(before.symbol_count(), after.symbol_count(), "symbol_count");

        // all_files() — sorted equivalence
        let mut before_all: Vec<(String, IndexedFile)> = before
            .all_files()
            .map(|(p, f)| (p.clone(), f.clone()))
            .collect();
        let mut after_all: Vec<(String, IndexedFile)> = after
            .all_files()
            .map(|(p, f)| (p.clone(), f.clone()))
            .collect();
        before_all.sort_by(|a, b| a.0.cmp(&b.0));
        after_all.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(before_all.len(), after_all.len(), "all_files len");
        for ((bp, bf), (ap, af)) in before_all.iter().zip(after_all.iter()) {
            assert_eq!(bp, ap, "all_files path");
            assert_eq!(bf.content, af.content, "content for {bp}");
            assert_eq!(bf.content_hash, af.content_hash, "hash for {bp}");
            assert_eq!(bf.language, af.language, "language for {bp}");
            assert_eq!(bf.symbols, af.symbols, "symbols for {bp}");
            assert_eq!(bf.references, af.references, "references for {bp}");
            assert_eq!(bf.parse_status, af.parse_status, "parse_status for {bp}");
            assert_eq!(
                bf.parse_diagnostic, af.parse_diagnostic,
                "parse_diagnostic for {bp}"
            );
            assert_eq!(bf.alias_map, af.alias_map, "alias_map for {bp}");
            assert_eq!(
                bf.classification, af.classification,
                "classification for {bp}"
            );
        }

        // Per-file: get_file + symbols_for_file
        for path in ["src/foo.rs", "src/bar.py", "src/baz.ts"] {
            let b = before.get_file(path).expect("before file present");
            let a = after.get_file(path).expect("after file present");
            assert_eq!(b.content, a.content, "get_file content {path}");
            assert_eq!(
                before.symbols_for_file(path),
                after.symbols_for_file(path),
                "symbols_for_file {path}"
            );
        }

        // Path indices rebuilt identically
        for basename in ["foo.rs", "bar.py", "baz.ts"] {
            assert_eq!(
                before.find_files_by_basename(basename),
                after.find_files_by_basename(basename),
                "find_files_by_basename {basename}"
            );
        }
        assert_eq!(
            before.find_files_by_dir_component("src"),
            after.find_files_by_dir_component("src"),
            "find_files_by_dir_component src"
        );

        // Cross-reference survives the round-trip (reverse index rebuilt from
        // persisted references).
        let before_refs: Vec<(String, ReferenceRecord)> = before
            .find_references_for_name("other_func", None, true)
            .into_iter()
            .map(|(p, r)| (p.to_string(), r.clone()))
            .collect();
        let after_refs: Vec<(String, ReferenceRecord)> = after
            .find_references_for_name("other_func", None, true)
            .into_iter()
            .map(|(p, r)| (p.to_string(), r.clone()))
            .collect();
        assert_eq!(before_refs.len(), 1, "one xref before round-trip");
        assert_eq!(before_refs, after_refs, "find_references_for_name xref");

        // Health stats: partial/failed breakdown and file/symbol counts.
        let bh = before.health_stats();
        let ah = after.health_stats();
        assert_eq!(bh.file_count, ah.file_count, "health file_count");
        assert_eq!(bh.symbol_count, ah.symbol_count, "health symbol_count");
        assert_eq!(bh.parsed_count, ah.parsed_count, "health parsed_count");
        assert_eq!(
            bh.partial_parse_count, ah.partial_parse_count,
            "health partial_parse_count"
        );
        assert_eq!(bh.failed_count, ah.failed_count, "health failed_count");
        assert_eq!(
            bh.partial_parse_files, ah.partial_parse_files,
            "health partial_parse_files"
        );
        assert_eq!(bh.failed_files, ah.failed_files, "health failed_files");
        assert_eq!(
            bh.partial_parse_count, 1,
            "test setup must include one partial-parse file"
        );

        // Repo outline: same files, languages, symbol counts.
        let bo = before.capture_repo_outline_view();
        let ao = after.capture_repo_outline_view();
        assert_eq!(bo.total_files, ao.total_files, "outline total_files");
        assert_eq!(bo.total_symbols, ao.total_symbols, "outline total_symbols");
        assert_eq!(bo.files, ao.files, "outline files");
    }

    // ── Version mismatch / corrupt data tests ─────────────────────────────────

    fn quarantine_files_with_extension(root: &Path, extension: &str) -> Vec<PathBuf> {
        let dir = paths::resolve_index_snapshot_quarantine_dir(root);
        let mut files = match std::fs::read_dir(&dir) {
            Ok(entries) => entries
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some(extension))
                .collect::<Vec<_>>(),
            Err(_) => Vec::new(),
        };
        files.sort();
        files
    }

    #[test]
    fn warm_restore_uses_persisted_trigrams_instead_of_rebuilding() {
        let tmp = TempDir::new().unwrap();
        let content = b"fn unique_token_xyzzy() {}\n";
        std::fs::write(tmp.path().join("a.rs"), content).unwrap();
        let index = make_live_index_with_files(vec![("a.rs", content)]);
        serialize_index(&index, tmp.path()).expect("serialize");

        let snapshot = load_snapshot(tmp.path()).expect("load");
        assert_eq!(
            snapshot.trigrams,
            index.trigram_index.to_persisted(),
            "snapshot must carry the in-memory trigram index"
        );
        assert_eq!(
            super::peek_snapshot_version(
                &std::fs::read(tmp.path().join(".symforge").join("index.bin")).unwrap()
            ),
            Some(CURRENT_VERSION)
        );
        let loaded = snapshot_to_live_index(snapshot, tmp.path());
        let mut found = loaded
            .trigram_index
            .search(b"unique_token_xyzzy", &loaded.files);
        found.sort();
        assert_eq!(found, vec!["a.rs".to_string()]);

        // A posting list that cannot come from these bytes. If warm restore
        // rebuilt from file content, the query would hit.
        let mut poisoned = load_snapshot(tmp.path()).expect("reload snapshot");
        let id = poisoned.trigrams.paths[0].0;
        poisoned.trigrams.postings = vec![(0, vec![id])];
        let poisoned_index = snapshot_to_live_index(poisoned, tmp.path());
        assert!(
            poisoned_index
                .trigram_index
                .search(b"unique_token_xyzzy", &poisoned_index.files)
                .is_empty(),
            "warm restore must serve persisted trigrams, not rebuild them from file bytes"
        );
    }

    /// Format 8 is the last schema that rebuilt trigrams on load. Its body is
    /// not a format-9 snapshot; the leading varint alone must refuse it and
    /// preserve the original, the same way a decodable older version is a seed.
    #[test]
    fn prior_format_snapshot_is_peeked_and_not_restored() {
        let tmp = TempDir::new().unwrap();
        let bytes = vec![8u8];
        let dir = tmp.path().join(".symforge");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.bin"), &bytes).unwrap();

        assert!(
            load_snapshot(tmp.path()).is_none(),
            "a format-8 payload must not restore as format 9"
        );
        assert_eq!(
            std::fs::read(dir.join("index.bin")).unwrap(),
            bytes,
            "prior-format original must be preserved, not quarantined as corrupt"
        );
        let v11_quarantine = dir.join("v11").join("quarantine").join("index-snapshots");
        let metadata: Vec<PathBuf> = std::fs::read_dir(&v11_quarantine)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect();
        assert_eq!(metadata.len(), 1);
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&metadata[0]).unwrap()).unwrap();
        assert_eq!(metadata["reason"], "v10-format-seed");
        assert!(
            metadata["detail"].as_str().unwrap().contains("format 8"),
            "detail should name the peeked version: {}",
            metadata["detail"]
        );
    }

    /// A bare varint above the current format is not a snapshot. The same
    /// encoding is how arbitrary bytes begin (`b"not valid..."` peeks as 110),
    /// so an undecodable higher varint quarantines as corrupt. A coherent
    /// higher version still decodes and is `version-mismatch`
    /// (`test_version_mismatch_quarantines_snapshot_and_returns_none`).
    #[test]
    fn future_truncated_varint_is_corrupt_not_a_version_mismatch() {
        let tmp = TempDir::new().unwrap();
        // postcard varint 999: 999 = 0x3E7 → 0xE7, 0x07
        let bytes = vec![0xE7, 0x07];
        let dir = tmp.path().join(".symforge");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.bin"), &bytes).unwrap();

        assert!(load_snapshot(tmp.path()).is_none());
        assert!(
            !dir.join("index.bin").exists(),
            "undecodable bytes are quarantined and removed"
        );
        let quarantine_metadata = quarantine_files_with_extension(tmp.path(), "json");
        assert_eq!(quarantine_metadata.len(), 1);
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&quarantine_metadata[0]).unwrap()).unwrap();
        assert_eq!(metadata["reason"], "deserialize-error");
    }

    #[test]
    fn test_version_mismatch_quarantines_snapshot_and_returns_none() {
        let tmp = TempDir::new().unwrap();

        // Build a snapshot with a wrong version and serialize it manually
        let mut snapshot = build_snapshot(
            super::capture_snapshot_build_input(&make_live_index_with_files(Vec::new())),
            tmp.path(),
        );
        snapshot.version = 999;
        let bytes = encode_snapshot(&snapshot).unwrap();
        let dir = tmp.path().join(".symforge");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.bin"), &bytes).unwrap();

        // load_snapshot must return None, not panic
        let result = load_snapshot(tmp.path());
        assert!(result.is_none(), "version mismatch must return None");

        let quarantine_bins = quarantine_files_with_extension(tmp.path(), "bin");
        assert_eq!(
            quarantine_bins.len(),
            1,
            "version mismatch should preserve the snapshot in quarantine"
        );
        assert_eq!(
            std::fs::read(&quarantine_bins[0]).unwrap(),
            bytes,
            "quarantine must preserve original version-mismatched bytes"
        );
        assert!(
            !dir.join("index.bin").exists(),
            "version-mismatched active snapshot should be removed after quarantine"
        );
        let quarantine_metadata = quarantine_files_with_extension(tmp.path(), "json");
        assert_eq!(quarantine_metadata.len(), 1);
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&quarantine_metadata[0]).unwrap()).unwrap();
        assert_eq!(metadata["reason"], "version-mismatch");
        assert_eq!(metadata["sha256"], crate::hash::digest_hex(&bytes));
    }

    /// Feature 020 Slice 4 (frozen 020:T065, the live wiring): a snapshot
    /// carrying the RETIRED V10 on-disk format is an untrusted seed, never
    /// authority. V11 must refuse to restore it, quarantine a COPY under the
    /// `.symforge/v11/` migration namespace, and PRESERVE the original file —
    /// the legacy store is the rollback artifact and an 11.x process never
    /// destroys it. The rebuild fallback proceeds (load returns `None`), and
    /// repeated starts do not accumulate duplicate quarantine copies.
    #[test]
    fn a_v10_format_snapshot_is_a_preserved_seed_never_authority() {
        let tmp = TempDir::new().unwrap();
        let mut snapshot = build_snapshot(
            super::capture_snapshot_build_input(&make_live_index_with_files(Vec::new())),
            tmp.path(),
        );
        // The V10 wire format id. The payload is byte-compatible by
        // construction here; the FORMAT is what retires the seed.
        snapshot.version = 7;
        let bytes = postcard::to_stdvec(&snapshot).unwrap();
        let dir = tmp.path().join(".symforge");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.bin"), &bytes).unwrap();

        let result = load_snapshot(tmp.path());
        assert!(
            result.is_none(),
            "a V10-format snapshot must not restore under V11"
        );

        assert_eq!(
            std::fs::read(dir.join("index.bin")).ok().as_deref(),
            Some(bytes.as_slice()),
            "the V10 original must be PRESERVED for rollback, not destroyed"
        );

        let v11_quarantine = dir.join("v11").join("quarantine").join("index-snapshots");
        let quarantined: Vec<PathBuf> = std::fs::read_dir(&v11_quarantine)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("bin"))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            quarantined.len(),
            1,
            "the seed must be quarantined (as a copy) under the v11 migration namespace"
        );
        assert_eq!(
            std::fs::read(&quarantined[0]).unwrap(),
            bytes,
            "the quarantined copy must hold the original seed bytes"
        );

        // A second start observes the same seed: no restore, no duplicate
        // quarantine copy, original still intact.
        assert!(load_snapshot(tmp.path()).is_none());
        let after_second: usize = std::fs::read_dir(&v11_quarantine)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("bin"))
                    .count()
            })
            .unwrap_or_default();
        assert_eq!(
            after_second, 1,
            "repeated starts must not accumulate duplicate seed quarantine copies"
        );
        assert_eq!(
            std::fs::read(dir.join("index.bin")).ok().as_deref(),
            Some(bytes.as_slice()),
            "the original must survive repeated starts"
        );

        // Positive control: a CURRENT-format snapshot restores.
        let current = build_snapshot(
            super::capture_snapshot_build_input(&make_live_index_with_files(Vec::new())),
            tmp.path(),
        );
        let current_bytes = encode_snapshot(&current).unwrap();
        std::fs::write(dir.join("index.bin"), &current_bytes).unwrap();
        assert!(
            load_snapshot(tmp.path()).is_some(),
            "control: a current-format snapshot must restore"
        );
    }

    #[test]
    fn secret_policy_mismatch_forces_rescout_before_snapshot_ready() {
        let tmp = TempDir::new().unwrap();
        let mut snapshot = build_snapshot(
            super::capture_snapshot_build_input(&make_live_index_with_files(Vec::new())),
            tmp.path(),
        );
        let mismatched_manifest = RepositoryManifest::new(
            snapshot.manifest.schema_version,
            snapshot.manifest.policy_version,
            crate::knowledge::SECRET_POLICY_VERSION + 1,
            snapshot.manifest.source.clone(),
            snapshot.manifest.source_version.clone(),
            snapshot.manifest.coverage,
            snapshot.manifest.entries.clone(),
            snapshot.manifest.issues.clone(),
            snapshot.manifest.usage,
        )
        .unwrap();
        snapshot.manifest = mismatched_manifest;
        snapshot.source_identity = super::capture_snapshot_source_identity(
            tmp.path(),
            snapshot.project_id.clone(),
            snapshot.manifest.digest.clone(),
            snapshot.source_identity.indexed_content_digest.clone(),
        )
        .unwrap();

        let bytes = encode_snapshot(&snapshot).unwrap();
        let dir = tmp.path().join(".symforge");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.bin"), &bytes).unwrap();

        assert!(
            load_snapshot(tmp.path()).is_none(),
            "a changed detector policy must force a cold re-scout"
        );
        let quarantine_metadata = quarantine_files_with_extension(tmp.path(), "json");
        assert_eq!(quarantine_metadata.len(), 1);
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&quarantine_metadata[0]).unwrap()).unwrap();
        assert_eq!(metadata["reason"], "secret-policy-mismatch");
    }

    /// Guards the v1 → v2 BUMP itself, which the sibling test above cannot:
    /// it builds its mismatch symbolically as `SECRET_POLICY_VERSION + 1`, so
    /// it passes at every constant value and says nothing about which values
    /// are stale. This one names the LITERAL version shipped detectors wrote.
    ///
    /// Reverting the bump makes a v1 snapshot match the current policy again,
    /// and manifests carrying verdicts from before the bounded right-hand-side
    /// walk, the embedded-literal tightening and whole-buffer encoding
    /// validation would be trusted — a stale `Indexed` disposition authorizing
    /// bytes the current detector calls sensitive.
    #[test]
    fn snapshots_written_under_the_previous_secret_policy_are_refused() {
        // Deliberately a LITERAL, not `SECRET_POLICY_VERSION - 1`: the guard is
        // that THIS value is stale. Revert the bump and this snapshot matches
        // the current policy, loads, and the assertion below fails.
        const SUPERSEDED_SECRET_POLICY_VERSION: u32 = 1;

        let tmp = TempDir::new().unwrap();
        let mut snapshot = build_snapshot(
            super::capture_snapshot_build_input(&make_live_index_with_files(Vec::new())),
            tmp.path(),
        );
        snapshot.manifest = RepositoryManifest::new(
            snapshot.manifest.schema_version,
            snapshot.manifest.policy_version,
            SUPERSEDED_SECRET_POLICY_VERSION,
            snapshot.manifest.source.clone(),
            snapshot.manifest.source_version.clone(),
            snapshot.manifest.coverage,
            snapshot.manifest.entries.clone(),
            snapshot.manifest.issues.clone(),
            snapshot.manifest.usage,
        )
        .unwrap();
        snapshot.source_identity = super::capture_snapshot_source_identity(
            tmp.path(),
            snapshot.project_id.clone(),
            snapshot.manifest.digest.clone(),
            snapshot.source_identity.indexed_content_digest.clone(),
        )
        .unwrap();

        let bytes = encode_snapshot(&snapshot).unwrap();
        let dir = tmp.path().join(".symforge");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.bin"), &bytes).unwrap();

        assert!(
            load_snapshot(tmp.path()).is_none(),
            "a snapshot carrying the superseded detector policy must force a \
             cold re-scout rather than be trusted"
        );
    }

    #[test]
    fn team_artifact_holds_no_value_and_local_snapshot_restores_masks() {
        let tmp = TempDir::new().unwrap();
        let canary = ["runtime", "-", "canary", "-", "snapshot"].concat();
        let payload = format!("{}={}\n", ["to", "ken"].concat(), canary);
        std::fs::write(tmp.path().join("notes.txt"), payload.as_bytes()).unwrap();
        let holds = |bytes: &[u8]| {
            bytes
                .windows(canary.len())
                .any(|window| window == canary.as_bytes())
        };

        let shared = LiveIndex::load(tmp.path()).unwrap();
        {
            let index = shared.read();
            assert!(!index.get_file("notes.txt").unwrap().masks().is_empty());
            serialize_index(&index, tmp.path()).unwrap();
            let artifact =
                decompress_artifact_bytes(&compress_snapshot(&index, tmp.path()).unwrap()).unwrap();
            assert!(
                !holds(&artifact),
                "the team artifact must carry masked bytes only"
            );
            assert_eq!(
                decode_snapshot(&artifact).unwrap().files["notes.txt"]
                    .content
                    .len(),
                payload.len()
            );
        }

        let snapshot = load_snapshot(tmp.path()).expect("local snapshot must remain loadable");
        assert!(!snapshot.files["notes.txt"].masks.is_empty());
        let restored = snapshot_to_live_index(snapshot, tmp.path());
        let file = restored.files.get("notes.txt").unwrap();
        assert!(!holds(&file.content));
        assert_eq!(file.real_bytes(), payload.as_bytes());
    }

    fn masked_note_fixture(root: &Path, seed: &str) -> (String, String) {
        let value = ["Qz7Xk", "R2vTm", "9WbN4", seed, "pLs8H", "dJ3cY"].concat();
        let payload = format!("{} = \"{}\"\nplain = 1\n", ["API", "_KEY"].concat(), value);
        std::fs::write(root.join("app.py"), payload.as_bytes()).unwrap();
        (value, payload)
    }

    #[test]
    fn team_artifact_and_restore_mask_a_value_repeated_in_another_file() {
        let tmp = TempDir::new().unwrap();
        let (value, _) = masked_note_fixture(tmp.path(), "twin");
        let other = format!("EXPECTED = \"{value}\"\n");
        std::fs::write(tmp.path().join("other.py"), other.as_bytes()).unwrap();
        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        serialize_index(&index, tmp.path()).unwrap();
        let raw =
            decompress_artifact_bytes(&compress_snapshot(&index, tmp.path()).unwrap()).unwrap();
        for window in value.as_bytes().windows(4) {
            assert!(
                !raw.windows(4).any(|candidate| candidate == window),
                "the team artifact holds a 4-byte window of the value"
            );
        }
        let snapshot = load_snapshot(tmp.path()).expect("local snapshot must remain loadable");
        let restored = snapshot_to_live_index(snapshot, tmp.path());
        let file = restored.files.get("other.py").unwrap();
        assert_eq!(file.real_bytes(), other.as_bytes());
        assert!(
            !file
                .content
                .windows(value.len())
                .any(|window| window == value.as_bytes())
        );
    }

    #[test]
    fn team_artifact_holds_no_value_in_content_symbols_or_trigrams() {
        let tmp = TempDir::new().unwrap();
        let (value, payload) = masked_note_fixture(tmp.path(), "trig");
        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        assert!(!index.get_file("app.py").unwrap().masks().is_empty());
        let raw =
            decompress_artifact_bytes(&compress_snapshot(&index, tmp.path()).unwrap()).unwrap();
        for window in value.as_bytes().windows(4) {
            assert!(
                !raw.windows(4).any(|candidate| candidate == window),
                "the team artifact holds a 4-byte window of the value"
            );
        }
        let snapshot = decode_snapshot(&raw).unwrap();
        let file = &snapshot.files["app.py"];
        assert_eq!(file.content.len(), payload.len());
        assert!(file.masks.is_empty());
        let keys: std::collections::HashSet<u32> = snapshot
            .trigrams
            .postings
            .iter()
            .map(|(key, _)| *key)
            .collect();
        for gram in value.to_ascii_lowercase().as_bytes().windows(3) {
            let key = u32::from(gram[0]) | (u32::from(gram[1]) << 8) | (u32::from(gram[2]) << 16);
            assert!(
                !keys.contains(&key),
                "the team artifact trigram set holds a trigram of the value"
            );
        }
    }

    #[test]
    fn team_artifact_omits_original_digest_of_a_masked_file() {
        let tmp = TempDir::new().unwrap();
        let (_, payload) = masked_note_fixture(tmp.path(), "hash");
        let shared = LiveIndex::load(tmp.path()).unwrap();
        let index = shared.read();
        let live = index.get_file("app.py").unwrap();
        assert!(!live.masks().is_empty());
        let raw =
            decompress_artifact_bytes(&compress_snapshot(&index, tmp.path()).unwrap()).unwrap();
        let digest = crate::hash::digest(payload.as_bytes());
        let hex_digest = crate::hash::digest_hex(payload.as_bytes());
        assert!(
            !raw.windows(digest.len()).any(|window| window == digest)
                && !raw
                    .windows(hex_digest.len())
                    .any(|window| window == hex_digest.as_bytes()),
            "team artifact contains the original digest of a masked file"
        );
        let snapshot = decode_snapshot(&raw).unwrap();
        let catalog = snapshot
            .manifest
            .entries
            .iter()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some("app.py"))
            .unwrap();
        assert_eq!(
            catalog.content_hash.as_deref(),
            Some(crate::hash::digest_hex(&live.content).as_str())
        );
    }

    #[test]
    fn team_artifact_keeps_the_masked_catalog_and_callable_facts_consistent() {
        let tmp = TempDir::new().unwrap();
        let (_, payload) = masked_note_fixture(tmp.path(), "catalog");
        let payload = format!("{payload}\ndef kept():\n    pass\n");
        std::fs::write(tmp.path().join("app.py"), &payload).unwrap();
        let shared = LiveIndex::load(tmp.path()).unwrap();
        let mut input = capture_snapshot_build_input(&shared.read());
        let catalog = input
            .manifest_entries
            .iter_mut()
            .find(|entry| entry.path.normalized_utf8.as_deref() == Some("app.py"))
            .unwrap();
        catalog.path.public_id = catalog.path.normalized_utf8.take().unwrap();

        let mut stale = input.files["app.py"].as_ref().clone();
        stale.content = b"def stale():\n    pass\n".to_vec();
        let stale_facts = super::super::callable_values::file_facts(&stale).unwrap();
        input.callable_values.insert("app.py".into(), stale_facts);

        let masked = masked_artifact_input(input);
        let files = masked.files.clone();
        let snapshot = build_snapshot(masked, tmp.path());
        let decoded = decode_snapshot(&encode_snapshot(&snapshot).unwrap()).unwrap();
        let catalog = decoded
            .manifest
            .entries
            .iter()
            .find(|entry| entry.path.public_id == "app.py")
            .unwrap();
        let file = &decoded.files["app.py"];
        assert_ne!(file.content, payload.as_bytes());
        assert_eq!(
            catalog.content_hash.as_deref(),
            Some(file.content_hash.as_str())
        );
        let facts = decoded.callable_values.unwrap().adopt(&files).unwrap();
        assert_eq!(
            facts.get("app.py"),
            super::super::callable_values::file_facts(&files["app.py"]).as_ref()
        );
    }

    #[test]
    fn artifact_restored_masked_file_is_reread_before_any_edit() {
        let tmp = TempDir::new().unwrap();
        let (value, payload) = masked_note_fixture(tmp.path(), "seed");
        for i in 0..30 {
            std::fs::write(
                tmp.path().join(format!("a{i:02}.py")),
                format!("def a{i}():\n    return {i}\n"),
            )
            .unwrap();
        }
        {
            let fresh = LiveIndex::load(tmp.path()).unwrap();
            export_artifact_legacy(&fresh.read(), tmp.path()).unwrap();
        }
        let _ = std::fs::remove_file(tmp.path().join(".symforge").join("index.bin"));
        let snapshot = load_snapshot(tmp.path()).expect("import team artifact");
        let mtimes: HashMap<String, u64> = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect();
        let shared = crate::live_index::SharedIndexHandle::shared(snapshot_to_live_index(
            snapshot,
            tmp.path(),
        ));
        block_on_background_verify_for_test(shared.clone(), tmp.path(), mtimes);
        let served = {
            let index = shared.read();
            let file = index
                .get_file("app.py")
                .expect("the masked file is served after verify");
            assert!(
                file.real_bytes() == payload.as_bytes(),
                "a file restored masked from the team artifact must be re-read from disk"
            );
            assert!(!file.masks().is_empty());
            assert!(
                !value
                    .as_bytes()
                    .windows(4)
                    .any(|w| file.content.windows(4).any(|c| c == w))
            );
            file.content.clone()
        };
        let mut edited = served;
        edited.extend_from_slice(b"plain = 2\n");
        crate::edit_safety::atomic_write::atomic_write_file(
            tmp.path(),
            None,
            &tmp.path().join("app.py"),
            &edited,
        )
        .expect("an edit on the served image keeps the masked run");
        let disk = std::fs::read(tmp.path().join("app.py")).unwrap();
        assert!(disk.starts_with(payload.as_bytes()));
        assert!(!disk.contains(&b'*'));
    }

    #[test]
    fn local_snapshot_keeps_real_content_and_masks_and_is_git_ignored() {
        let tmp = TempDir::new().unwrap();
        init_repo_with_root_commit(tmp.path());
        let (_value, payload) = masked_note_fixture(tmp.path(), "local");
        {
            let shared = LiveIndex::load(tmp.path()).unwrap();
            serialize_index(&shared.read(), tmp.path()).unwrap();
        }
        let snapshot = load_snapshot(tmp.path()).expect("local snapshot");
        let file = &snapshot.files["app.py"];
        assert_eq!(file.content, payload.as_bytes());
        assert!(!file.masks.is_empty());
        let repository = git2::Repository::open(tmp.path()).unwrap();
        let ignored = |relative: &str| {
            repository
                .status_should_ignore(Path::new(relative))
                .unwrap()
        };
        assert!(ignored(".symforge/index.bin"));
        assert!(ignored(".symforge/index.bin.tmp"));
        assert!(ignored(".symforge/quarantine/index-snapshots/old.bin"));
        assert!(!ignored(".symforge/.gitignore"));
        assert!(!ignored(".symforge/index.bin.zst"));
        assert!(!ignored(".symforge/artifact.json"));
        assert!(!ignored(".symforge/secret-dismissals.json"));
    }

    #[test]
    fn local_snapshot_keeps_an_existing_state_dir_gitignore() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join(".symforge");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".gitignore"), b"own rules\n").unwrap();
        masked_note_fixture(tmp.path(), "keep");
        let shared = LiveIndex::load(tmp.path()).unwrap();
        serialize_index(&shared.read(), tmp.path()).unwrap();
        assert_eq!(
            std::fs::read(dir.join(".gitignore")).unwrap(),
            b"own rules\n"
        );
    }

    #[test]
    fn snapshot_format_and_secret_policy_include_masking_and_provider_context() {
        assert_eq!(CURRENT_VERSION, 14);
        assert_eq!(crate::knowledge::SECRET_POLICY_VERSION, 14);
    }

    #[test]
    fn same_path_repository_replacement_never_inherits_snapshot_or_temporal_state() {
        let tmp = TempDir::new().unwrap();
        let original_root = init_repo_with_root_commit(tmp.path());
        let index = make_live_index_with_files(vec![("src/lib.rs", b"pub fn original() {}\n")]);
        serialize_index(&index, tmp.path()).unwrap();

        std::fs::remove_dir_all(tmp.path().join(".git")).unwrap();
        let replacement = git2::Repository::init(tmp.path()).expect("replacement init");
        let sig = git2::Signature::now("t", "t@x").expect("replacement signature");
        let tree_id = {
            let mut git_index = replacement.index().expect("replacement index");
            git_index.write_tree().expect("replacement tree")
        };
        let tree = replacement
            .find_tree(tree_id)
            .expect("replacement root tree");
        let replacement_root = git_test_helpers::commit_head_with_retry(
            &replacement,
            &sig,
            &sig,
            "replacement-root",
            &tree,
            &[],
        )
        .to_string();
        assert_ne!(
            original_root, replacement_root,
            "the fixture must replace repository lineage while retaining the same canonical path"
        );

        assert!(
            load_snapshot(tmp.path()).is_none(),
            "same-path repository replacement must reject the prior snapshot and its temporal state"
        );
    }

    #[test]
    fn same_path_repository_replacement_cannot_overwrite_foreign_snapshot() {
        let tmp = TempDir::new().unwrap();
        init_repo_with_root_commit(tmp.path());
        let original = make_live_index_with_files(vec![("src/original.rs", b"fn original() {}\n")]);
        serialize_index(&original, tmp.path()).unwrap();

        std::fs::remove_dir_all(tmp.path().join(".git")).unwrap();
        let replacement = git2::Repository::init(tmp.path()).expect("replacement init");
        let sig = git2::Signature::now("t", "t@x").expect("replacement signature");
        let tree_id = {
            let mut git_index = replacement.index().expect("replacement index");
            git_index.write_tree().expect("replacement tree")
        };
        let tree = replacement.find_tree(tree_id).expect("replacement tree");
        git_test_helpers::commit_head_with_retry(
            &replacement,
            &sig,
            &sig,
            "foreign-root",
            &tree,
            &[],
        );

        let foreign = make_live_index_with_files(vec![("src/foreign.rs", b"fn foreign() {}\n")]);
        let result = serialize_index(&foreign, tmp.path());
        assert!(
            result.is_err(),
            "a replacement repository must not overwrite state owned by the prior lineage"
        );
        assert_eq!(quarantine_files_with_extension(tmp.path(), "bin").len(), 1);
        assert!(
            !tmp.path().join(".symforge/index.bin").exists(),
            "foreign state must be quarantined before a replacement snapshot may be written"
        );
    }

    #[test]
    fn same_path_repository_replacement_cannot_reset_foreign_snapshot() {
        let tmp = TempDir::new().unwrap();
        init_repo_with_root_commit(tmp.path());
        let original = make_live_index_with_files(vec![("src/original.rs", b"fn original() {}\n")]);
        serialize_index(&original, tmp.path()).unwrap();

        std::fs::remove_dir_all(tmp.path().join(".git")).unwrap();
        let replacement = git2::Repository::init(tmp.path()).expect("replacement init");
        let sig = git2::Signature::now("t", "t@x").expect("replacement signature");
        let tree_id = {
            let mut git_index = replacement.index().expect("replacement index");
            git_index.write_tree().expect("replacement tree")
        };
        let tree = replacement.find_tree(tree_id).expect("replacement tree");
        git_test_helpers::commit_head_with_retry(
            &replacement,
            &sig,
            &sig,
            "foreign-root",
            &tree,
            &[],
        );

        let result = reset_snapshot_state(tmp.path());
        assert!(
            result.is_err(),
            "a replacement repository must not delete state owned by the prior lineage"
        );
        assert_eq!(quarantine_files_with_extension(tmp.path(), "bin").len(), 1);
        assert!(
            !tmp.path().join(".symforge/index.bin").exists(),
            "foreign state must be quarantined instead of reset in place"
        );
    }

    fn commit_source_tree(root: &Path, message: &str) -> String {
        let repo = git2::Repository::open(root).expect("open fixture repository");
        let mut git_index = repo.index().expect("fixture index");
        git_index
            .add_all(["src"], git2::IndexAddOption::DEFAULT, None)
            .expect("stage fixture sources");
        git_index.write().expect("write fixture index");
        let tree = repo
            .find_tree(git_index.write_tree().expect("fixture tree"))
            .expect("find fixture tree");
        let sig = git2::Signature::now("t", "t@x").expect("fixture signature");
        let parent = repo
            .head()
            .expect("fixture head")
            .peel_to_commit()
            .expect("fixture parent");
        git_test_helpers::commit_head_with_retry(&repo, &sig, &sig, message, &tree, &[&parent])
            .to_string()
    }

    fn committed_two_file_snapshot(root: &Path) {
        init_repo_with_root_commit(root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/kept.rs"), b"pub fn kept() {}\n").unwrap();
        std::fs::write(root.join("src/moved.rs"), b"pub fn before() {}\n").unwrap();
        commit_source_tree(root, "sources");
        let index = make_live_index_with_files(vec![
            ("src/kept.rs", b"pub fn kept() {}\n"),
            ("src/moved.rs", b"pub fn before() {}\n"),
        ]);
        serialize_index(&index, root).expect("serialize");
    }

    fn snapshot_quarantine_reasons(root: &Path) -> Vec<String> {
        quarantine_files_with_extension(root, "json")
            .iter()
            .map(|path| {
                let metadata: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                metadata["reason"].as_str().unwrap_or_default().to_string()
            })
            .collect()
    }

    #[test]
    fn a_new_commit_in_the_same_checkout_rebinds_the_snapshot_and_reproves_each_file() {
        use crate::index_lifecycle::snapshot::RestoreOutcome;

        let tmp = TempDir::new().unwrap();
        committed_two_file_snapshot(tmp.path());
        std::fs::write(tmp.path().join("src/moved.rs"), b"pub fn after() {}\n").unwrap();
        let moved_commit = commit_source_tree(tmp.path(), "move");

        let snapshot = load_snapshot(tmp.path())
            .expect("a new commit in the same checkout keeps the snapshot");

        assert!(
            snapshot_quarantine_reasons(tmp.path()).is_empty(),
            "a rebound snapshot is not set aside"
        );
        assert_eq!(
            snapshot.source_identity.source_version.commit.as_deref(),
            Some(moved_commit.as_str())
        );
        assert_eq!(
            snapshot.source_identity.source_version.working_tree,
            WorkingTreeState::Clean
        );
        let proof = snapshot_store_restore_proof_for_test(&snapshot, tmp.path(), None);
        assert_eq!(
            proof.outcome,
            Ok(RestoreOutcome::SeedRejected { unproven: 1 }),
            "the unchanged file is proven against disk and only the changed file is not"
        );
        assert!(proof.rebuild_required);
    }

    #[test]
    fn a_clean_tree_turning_dirty_keeps_the_snapshot() {
        use crate::index_lifecycle::snapshot::RestoreOutcome;

        let tmp = TempDir::new().unwrap();
        committed_two_file_snapshot(tmp.path());
        std::fs::write(tmp.path().join("notes.txt"), b"untracked\n").unwrap();

        let snapshot = load_snapshot(tmp.path()).expect("a clean-to-dirty tree keeps the snapshot");

        assert!(snapshot_quarantine_reasons(tmp.path()).is_empty());
        assert_eq!(
            snapshot.source_identity.source_version.working_tree,
            WorkingTreeState::Dirty
        );
        let proof = snapshot_store_restore_proof_for_test(&snapshot, tmp.path(), None);
        assert_eq!(proof.outcome, Ok(RestoreOutcome::Promoted { sources: 2 }));
        assert!(!proof.rebuild_required);
    }

    #[test]
    fn a_replaced_repository_or_another_checkout_is_still_refused() {
        let tmp = TempDir::new().unwrap();
        committed_two_file_snapshot(tmp.path());
        let other_checkout = TempDir::new().unwrap();
        copy_tree(tmp.path(), other_checkout.path());

        std::fs::remove_dir_all(tmp.path().join(".git")).unwrap();
        init_repo_with_root_commit(tmp.path());

        assert!(
            load_snapshot(tmp.path()).is_none(),
            "a stored tip absent from the object database is not the same lineage"
        );
        assert_eq!(
            snapshot_quarantine_reasons(tmp.path()),
            vec!["source-identity-mismatch".to_string()]
        );
        assert!(
            load_snapshot(other_checkout.path()).is_none(),
            "a snapshot from another checkout path is never loaded"
        );
        assert_eq!(
            snapshot_quarantine_reasons(other_checkout.path()),
            vec!["project-id-mismatch".to_string()]
        );
    }

    #[test]
    fn a_new_commit_hands_back_restored_history_signals_as_pending() {
        use crate::live_index::git_temporal::{GitTemporalIndex, GitTemporalState};

        let tmp = TempDir::new().unwrap();
        committed_two_file_snapshot(tmp.path());
        let mut snapshot = load_snapshot(tmp.path()).expect("snapshot at the recorded commit");
        snapshot.code_signals.temporal = GitTemporalIndex {
            state: GitTemporalState::Ready,
            ..GitTemporalIndex::pending()
        };
        std::fs::write(tmp.path().join("src/moved.rs"), b"pub fn after() {}\n").unwrap();
        commit_source_tree(tmp.path(), "move");

        bind_snapshot_to_current_source(&mut snapshot, tmp.path()).expect("same checkout rebinds");

        assert_eq!(
            snapshot.code_signals.temporal.state,
            GitTemporalState::Pending,
            "history taken at the recorded commit is not served as ready at another commit"
        );
    }

    #[test]
    fn a_tree_turning_dirty_keeps_ready_history_signals() {
        use crate::live_index::git_temporal::{GitTemporalIndex, GitTemporalState};

        let tmp = TempDir::new().unwrap();
        committed_two_file_snapshot(tmp.path());
        let mut snapshot = load_snapshot(tmp.path()).expect("snapshot at the recorded commit");
        snapshot.code_signals.temporal = GitTemporalIndex {
            state: GitTemporalState::Ready,
            ..GitTemporalIndex::pending()
        };
        std::fs::write(tmp.path().join("notes.txt"), b"untracked\n").unwrap();

        bind_snapshot_to_current_source(&mut snapshot, tmp.path()).expect("same checkout rebinds");

        assert_eq!(
            snapshot.source_identity.source_version.working_tree,
            WorkingTreeState::Dirty
        );
        assert_eq!(
            snapshot.code_signals.temporal.state,
            GitTemporalState::Ready
        );
    }

    #[test]
    fn the_written_snapshot_keeps_the_version_it_was_written_with_after_a_new_commit() {
        let tmp = TempDir::new().unwrap();
        committed_two_file_snapshot(tmp.path());
        let written_commit = load_snapshot(tmp.path())
            .expect("snapshot at the recorded commit")
            .source_identity
            .source_version
            .commit;
        std::fs::write(tmp.path().join("src/moved.rs"), b"pub fn after() {}\n").unwrap();
        commit_source_tree(tmp.path(), "move");

        let written = read_written_snapshot(tmp.path(), &project_local_placement(tmp.path()))
            .expect("the written snapshot decodes");

        assert_eq!(
            written.source_identity.source_version.commit,
            written_commit
        );
        assert_ne!(
            load_snapshot(tmp.path())
                .expect("rebound snapshot")
                .source_identity
                .source_version
                .commit,
            written_commit,
            "loading rebinds to the checkout, so it cannot vouch for what was written"
        );
    }

    #[tokio::test]
    async fn background_verify_rereads_a_file_the_restore_hash_pass_found_changed() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        let bodies: Vec<(String, String)> = (0..20)
            .map(|n| {
                (
                    format!("src/f{n:02}.rs"),
                    format!("pub fn f{n:02}a() {{}}\n"),
                )
            })
            .collect();
        for (path, body) in &bodies {
            std::fs::write(tmp.path().join(path), body).unwrap();
        }
        let index = make_live_index_with_files(
            bodies
                .iter()
                .map(|(path, body)| (path.as_str(), body.as_bytes()))
                .collect(),
        );
        serialize_index(&index, tmp.path()).expect("serialize");
        let changed = tmp.path().join("src/f05.rs");
        let modified = std::fs::metadata(&changed).unwrap().modified().unwrap();
        std::fs::write(&changed, b"pub fn f05b() {}\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&changed)
            .unwrap()
            .set_modified(modified)
            .unwrap();

        let snapshot = load_snapshot(tmp.path()).expect("snapshot");
        let snapshot_mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect::<HashMap<_, _>>();
        let shared = crate::live_index::SharedIndexHandle::shared(snapshot_to_live_index(
            snapshot,
            tmp.path(),
        ));
        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            snapshot_mtimes,
            verify_observer(tmp.path()),
        )
        .await;

        assert_eq!(
            shared.read().files.get("src/f05.rs").unwrap().content,
            b"pub fn f05b() {}\n".to_vec(),
            "a row the restore hash pass proved stale is re-read even when size and mtime agree"
        );
    }

    #[test]
    fn manifest_publication_snapshot_and_response_envelope_preserve_source_version() {
        let tmp = TempDir::new().unwrap();
        init_repo_with_root_commit(tmp.path());
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(
            tmp.path().join("src/lib.rs"),
            b"pub fn dirty_worktree() {}\n",
        )
        .unwrap();

        let shared = LiveIndex::load(tmp.path()).unwrap();
        let published = shared.published_generation();
        let manifest = published
            .manifest
            .as_ref()
            .expect("a bound published generation must carry its canonical manifest");
        let captured_version = manifest.source_version.clone();
        assert_eq!(
            captured_version.working_tree,
            WorkingTreeState::Dirty,
            "the fixture must exercise the closed dirty working-tree state"
        );

        let envelope = published
            .source_response_envelope()
            .expect("a bound generation must format one source envelope");
        checkpoint_shared_index(&shared, tmp.path(), &project_local_placement(tmp.path())).unwrap();
        let snapshot = load_snapshot(tmp.path()).expect("snapshot remains bound to this source");

        assert_eq!(manifest.source_version, captured_version);
        assert_eq!(snapshot.source_identity.source_version, captured_version);
        assert_eq!(envelope.source_version, captured_version);
        assert_eq!(snapshot.source_identity.manifest_digest, manifest.digest);
        assert_eq!(envelope.manifest_digest, manifest.digest);
    }

    #[test]
    fn all_working_tree_states_round_trip_without_digest_substitution() {
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![("src/lib.rs", b"pub fn source() {}\n")]);

        for working_tree in [
            WorkingTreeState::Clean,
            WorkingTreeState::Dirty,
            WorkingTreeState::NotApplicable,
            WorkingTreeState::Unknown,
        ] {
            let mut snapshot = build_snapshot(capture_snapshot_build_input(&index), tmp.path());
            let version = SourceVersion {
                branch: Some("fixture-branch".to_string()),
                commit: Some("fixture-commit".to_string()),
                working_tree,
            };
            snapshot.manifest.source_version = version.clone();
            snapshot.source_identity.source_version = version.clone();
            snapshot.code_signals.computed_for_source_version = version.clone();
            let manifest_digest = snapshot.manifest.digest.clone();
            let header_manifest_digest = snapshot.source_identity.manifest_digest.clone();
            let resident_content_digest = snapshot.source_identity.indexed_content_digest.clone();

            let bytes = encode_snapshot(&snapshot).unwrap();
            let restored = decode_snapshot(&bytes).unwrap();

            assert_eq!(restored.manifest.source_version, version);
            assert_eq!(restored.source_identity.source_version, version);
            assert_eq!(restored.code_signals.computed_for_source_version, version);
            assert_eq!(restored.manifest.digest, manifest_digest);
            assert_eq!(
                restored.source_identity.manifest_digest,
                header_manifest_digest
            );
            assert_eq!(
                restored.source_identity.indexed_content_digest,
                resident_content_digest
            );
        }
    }

    #[test]
    fn snapshot_round_trip_restores_code_signals_into_published_generation() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/lib.rs"), b"pub fn temporal() {}\n").unwrap();
        let shared = crate::live_index::LiveIndex::load(tmp.path()).expect("rooted load");
        assert!(
            shared.published_generation().manifest.is_some(),
            "rooted load must publish a vouched manifest before mutation"
        );
        shared.remove_file("src/lib.rs");
        shared.update_git_temporal(
            crate::live_index::git_temporal::GitTemporalIndex::unavailable(
                "fixture-history-unavailable".to_string(),
            ),
        );
        assert!(
            shared.published_generation().manifest.is_some(),
            "rooted mutations must recapture a vouched manifest before checkpoint"
        );
        let expected = shared.published_generation().code_signals.clone();
        assert!(
            expected.computed_for_content_generation > 0,
            "the fixture must prove provenance survives rather than coincidentally restoring generation zero"
        );
        checkpoint_shared_index(&shared, tmp.path(), &project_local_placement(tmp.path())).unwrap();

        let snapshot = load_snapshot(tmp.path()).expect("snapshot");
        let (live, code_signals) = snapshot_to_live_index_with_code_signals(snapshot, tmp.path());
        let restored =
            crate::live_index::SharedIndexHandle::shared_with_code_signals(live, code_signals);

        assert_eq!(
            restored.published_generation().code_signals.state,
            crate::live_index::git_temporal::GitTemporalState::Unavailable(
                "fixture-history-unavailable".to_string()
            )
        );
        let restored = restored.published_generation();
        assert_eq!(
            restored.code_signals.computed_for_content_generation,
            expected.computed_for_content_generation
        );
        assert_eq!(
            restored.code_signals.computed_for_source_version,
            expected.computed_for_source_version
        );
        assert_eq!(restored.code_signals.coverage, expected.coverage);
    }

    #[test]
    fn test_corrupt_bytes_quarantined_and_returns_none_no_panic() {
        let tmp = TempDir::new().unwrap();

        // Write random garbage. The leading byte is `n` (postcard varint 110),
        // which must not be read as a future snapshot format.
        let dir = tmp.path().join(".symforge");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.bin"),
            b"not valid postcard data xyzzy 12345",
        )
        .unwrap();

        let result = load_snapshot(tmp.path());
        assert!(
            result.is_none(),
            "corrupt bytes must return None, not panic"
        );

        let quarantine_bins = quarantine_files_with_extension(tmp.path(), "bin");
        assert_eq!(
            quarantine_bins.len(),
            1,
            "corrupt bytes should be preserved in quarantine"
        );
        assert_eq!(
            std::fs::read(&quarantine_bins[0]).unwrap(),
            b"not valid postcard data xyzzy 12345",
            "quarantine must preserve original corrupt bytes"
        );
        assert!(
            !dir.join("index.bin").exists(),
            "corrupt active snapshot should be removed after quarantine"
        );
        let quarantine_metadata = quarantine_files_with_extension(tmp.path(), "json");
        assert_eq!(quarantine_metadata.len(), 1);
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&quarantine_metadata[0]).unwrap()).unwrap();
        assert_eq!(metadata["reason"], "deserialize-error");
    }

    #[test]
    fn single_bit_symbol_metadata_corruption_is_quarantined() {
        let tmp = TempDir::new().unwrap();
        let content = b"fn my_func() { other_func(); }";
        std::fs::write(tmp.path().join("main.rs"), content).unwrap();
        let index = make_live_index_with_files(vec![("main.rs", content)]);
        serialize_index(&index, tmp.path()).unwrap();

        let path = tmp.path().join(".symforge").join(INDEX_FILENAME);
        let original = std::fs::read(&path).unwrap();
        let mut snapshot = load_snapshot(tmp.path()).expect("control: intact snapshot restores");
        assert_eq!(snapshot.files["main.rs"].symbols[0].name, "my_func");
        snapshot.files.get_mut("main.rs").unwrap().symbols[0].name = "ly_func".to_string();
        let mut corrupt = postcard::to_stdvec(&snapshot).unwrap();
        let payload_len = corrupt.len();
        // Keep the checksum written before the metadata corruption.
        corrupt.extend_from_slice(&original[payload_len..]);
        assert_eq!(original.len(), corrupt.len());
        let changed_bits: Vec<u8> = original
            .iter()
            .zip(&corrupt)
            .filter_map(|(before, after)| (before != after).then_some(before ^ after))
            .collect();
        assert_eq!(changed_bits, vec![1], "fixture changes exactly one bit");
        std::fs::write(&path, &corrupt).unwrap();

        assert!(
            load_snapshot(tmp.path()).is_none(),
            "a one-bit symbol metadata corruption must never restore"
        );
        let quarantined = quarantine_files_with_extension(tmp.path(), "bin");
        assert_eq!(quarantined.len(), 1);
        assert_eq!(std::fs::read(&quarantined[0]).unwrap(), corrupt);
        assert!(!path.exists());
        assert_eq!(std::fs::read(tmp.path().join("main.rs")).unwrap(), content);
    }

    #[test]
    fn snapshot_wire_corruption_is_quarantined_before_restore() {
        for corruption in ["content", "checksum", "truncated", "missing-checksum"] {
            let tmp = TempDir::new().unwrap();
            let content = b"fn my_func() { other_func(); }";
            let index = make_live_index_with_files(vec![("main.rs", content)]);
            serialize_index(&index, tmp.path()).unwrap();
            let path = tmp.path().join(".symforge").join(INDEX_FILENAME);
            let original = std::fs::read(&path).unwrap();
            assert!(load_snapshot(tmp.path()).is_some());
            let mut corrupt = original.clone();
            match corruption {
                "content" => {
                    let offset = corrupt
                        .windows(content.len())
                        .position(|bytes| bytes == content)
                        .unwrap();
                    corrupt[offset] ^= 1;
                }
                "checksum" => *corrupt.last_mut().unwrap() ^= 1,
                "truncated" => {
                    corrupt.pop();
                }
                "missing-checksum" => corrupt.truncate(corrupt.len() - 32),
                _ => unreachable!(),
            }
            std::fs::write(&path, &corrupt).unwrap();
            assert!(
                load_snapshot(tmp.path()).is_none(),
                "{corruption} must refuse restore"
            );
            let quarantined = quarantine_files_with_extension(tmp.path(), "bin");
            assert_eq!(quarantined.len(), 1, "{corruption}");
            assert_eq!(
                std::fs::read(&quarantined[0]).unwrap(),
                corrupt,
                "{corruption}"
            );
            assert!(!path.exists());
        }
    }

    #[test]
    fn corrupt_existing_snapshot_is_preserved_before_write_or_reset() {
        for reset in [false, true] {
            let tmp = TempDir::new().unwrap();
            let index = make_live_index_with_files(vec![("main.rs", b"fn my_func() {}")]);
            serialize_index(&index, tmp.path()).unwrap();
            let path = tmp.path().join(".symforge").join(INDEX_FILENAME);
            let mut corrupt = std::fs::read(&path).unwrap();
            *corrupt.last_mut().unwrap() ^= 1;
            std::fs::write(&path, &corrupt).unwrap();
            let result = if reset {
                reset_snapshot_state(tmp.path()).map(|_| ())
            } else {
                serialize_index(&index, tmp.path())
            };
            assert!(
                result.is_err(),
                "invalid existing snapshot must refuse mutation"
            );
            let quarantined = quarantine_files_with_extension(tmp.path(), "bin");
            assert_eq!(quarantined.len(), 1);
            assert_eq!(std::fs::read(&quarantined[0]).unwrap(), corrupt);
            assert!(!path.exists());
        }
    }

    #[test]
    fn format_ten_snapshot_is_preserved_without_checksum() {
        let tmp = TempDir::new().unwrap();
        let mut snapshot = build_snapshot(
            super::capture_snapshot_build_input(&make_live_index_with_files(Vec::new())),
            tmp.path(),
        );
        snapshot.version = 10;
        let original = postcard::to_stdvec(&snapshot).unwrap();
        let dir = tmp.path().join(".symforge");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(INDEX_FILENAME), &original).unwrap();
        assert!(load_snapshot(tmp.path()).is_none());
        assert_eq!(std::fs::read(dir.join(INDEX_FILENAME)).unwrap(), original);
        let quarantine = dir.join("v11").join("quarantine").join("index-snapshots");
        let copies: Vec<_> = std::fs::read_dir(quarantine)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("bin"))
            .collect();
        assert_eq!(copies.len(), 1);
        assert_eq!(std::fs::read(&copies[0]).unwrap(), original);
    }

    #[test]
    fn test_truncated_bytes_quarantined_and_returns_none_no_panic() {
        let tmp = TempDir::new().unwrap();

        // Serialize a real snapshot, then truncate it to half
        let index = make_live_index_with_files(vec![("a.rs", b"fn foo() {}")]);
        serialize_index(&index, tmp.path()).expect("serialize should succeed");

        let bin_path = tmp.path().join(".symforge").join("index.bin");
        let full_bytes = std::fs::read(&bin_path).unwrap();
        let truncated = &full_bytes[..full_bytes.len() / 2];
        std::fs::write(&bin_path, truncated).unwrap();

        let result = load_snapshot(tmp.path());
        assert!(
            result.is_none(),
            "truncated bytes must return None, not panic"
        );

        let quarantine_bins = quarantine_files_with_extension(tmp.path(), "bin");
        assert_eq!(
            quarantine_bins.len(),
            1,
            "truncated bytes should be preserved in quarantine"
        );
        assert_eq!(std::fs::read(&quarantine_bins[0]).unwrap(), truncated);
    }

    #[test]
    fn test_missing_file_returns_none() {
        let tmp = TempDir::new().unwrap();
        // No .symforge/index.bin exists
        let result = load_snapshot(tmp.path());
        assert!(result.is_none(), "missing file must return None");
        assert!(
            quarantine_files_with_extension(tmp.path(), "bin").is_empty(),
            "missing first-run snapshot should not create quarantine artifacts"
        );
    }

    // ── stat_check_files_from_view tests ──────────────────────────────────────

    #[test]
    fn test_stat_check_identifies_changed_file_by_size() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("a.rs");
        std::fs::write(&file_path, b"fn foo() {}").unwrap();

        // Build index with wrong byte_len to simulate a changed file
        let mut file_map: HashMap<String, Arc<IndexedFile>> = HashMap::new();
        file_map.insert(
            "a.rs".to_string(),
            Arc::new(IndexedFile {
                relative_path: "a.rs".to_string(),
                language: LanguageId::Rust,
                classification: crate::domain::FileClassification::for_code_path("a.rs"),
                content: b"fn foo() {}".to_vec(),
                symbols: vec![],
                parse_status: ParseStatus::Parsed,
                parse_diagnostic: None,
                byte_len: 999, // wrong size — simulates change
                content_hash: "old_hash".to_string(),
                references: vec![],
                alias_map: HashMap::new(),
                mtime_secs: 0,
                secrets: None,
            }),
        );
        let trigram_index = crate::live_index::trigram::TrigramIndex::build_from_files(&file_map);
        let mut index = LiveIndex {
            files: file_map,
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

        // mtime from disk
        let mtime = std::fs::metadata(&file_path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut mtimes: HashMap<String, u64> = HashMap::new();
        mtimes.insert("a.rs".to_string(), mtime);

        let result =
            stat_check_files_from_view(&capture_verify_view(&index), &mtimes, tmp.path(), &|| {
                false
            })
            .unwrap();
        assert!(
            result.changed.contains(&"a.rs".to_string()),
            "changed by size mismatch"
        );
        assert!(result.deleted.is_empty());
    }

    #[test]
    fn test_stat_check_identifies_deleted_file() {
        let tmp = TempDir::new().unwrap();

        // Index has a file that doesn't exist on disk
        let mut file_map: HashMap<String, Arc<IndexedFile>> = HashMap::new();
        file_map.insert(
            "ghost.rs".to_string(),
            Arc::new(IndexedFile {
                relative_path: "ghost.rs".to_string(),
                language: LanguageId::Rust,
                classification: crate::domain::FileClassification::for_code_path("ghost.rs"),
                content: b"fn ghost() {}".to_vec(),
                symbols: vec![],
                parse_status: ParseStatus::Parsed,
                parse_diagnostic: None,
                byte_len: 13,
                content_hash: "hash".to_string(),
                references: vec![],
                alias_map: HashMap::new(),
                mtime_secs: 0,
                secrets: None,
            }),
        );
        let trigram_index = crate::live_index::trigram::TrigramIndex::build_from_files(&file_map);
        let mut index = LiveIndex {
            files: file_map,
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

        let result = stat_check_files_from_view(
            &capture_verify_view(&index),
            &HashMap::new(),
            tmp.path(),
            &|| false,
        )
        .unwrap();
        assert!(
            result.deleted.contains(&"ghost.rs".to_string()),
            "missing file should be in deleted"
        );
    }

    #[test]
    fn test_stat_check_identifies_new_file() {
        let tmp = TempDir::new().unwrap();
        // Write a file on disk that's not in the index
        std::fs::write(tmp.path().join("new.rs"), b"fn new_func() {}").unwrap();

        // Empty index
        let index = make_live_index_with_files(vec![]);

        let result = stat_check_files_from_view(
            &capture_verify_view(&index),
            &HashMap::new(),
            tmp.path(),
            &|| false,
        )
        .unwrap();
        assert!(
            result.new_files.contains(&"new.rs".to_string()),
            "new file should be detected"
        );
    }

    #[test]
    fn stat_check_reports_changed_and_deleted_terminal_catalog_entries() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("kept.bin"), vec![0u8; 16]).unwrap();
        std::fs::write(tmp.path().join("grown.bin"), vec![0u8; 48]).unwrap();
        let mut index = make_live_index_with_files(vec![]);
        index.manifest_entries = ["gone.bin", "grown.bin", "kept.bin"]
            .into_iter()
            .map(|path| CatalogEntry {
                path: CatalogPath {
                    public_id: path.to_string(),
                    normalized_utf8: Some(path.to_string()),
                },
                size: 16,
                language: None,
                classification: crate::domain::FileClassification::for_code_path(path),
                disposition: FileDisposition::HardSkip {
                    reason: HardSkipReason::PerFileCeiling,
                },
                content_hash: None,
            })
            .collect();

        let result = stat_check_files_from_view(
            &capture_verify_view(&index),
            &HashMap::new(),
            tmp.path(),
            &|| false,
        )
        .unwrap();

        assert_eq!(result.changed, vec!["grown.bin".to_string()]);
        assert_eq!(result.deleted, vec!["gone.bin".to_string()]);
        assert!(result.new_files.is_empty(), "{:?}", result.new_files);
    }

    /// Terminal catalog rows (metadata-only / hard-skip) hold no resident file
    /// row. Verify must still treat them as known so an unchanged restore does
    /// not rediscover and re-admit them as "new".
    #[test]
    fn stat_check_does_not_report_unchanged_terminal_catalog_entries_as_new() {
        let tmp = TempDir::new().unwrap();
        let meta_bytes = b"not-utf8-\xff-bytes";
        let hard_bytes = vec![0u8; 64];
        std::fs::write(tmp.path().join("legacy.txt"), meta_bytes).unwrap();
        std::fs::write(tmp.path().join("oversized.bin"), &hard_bytes).unwrap();
        // A genuinely new file must still be reported.
        std::fs::write(tmp.path().join("brand_new.rs"), b"fn fresh() {}").unwrap();

        let mut index = make_live_index_with_files(vec![]);
        index.manifest_entries = vec![
            CatalogEntry {
                path: CatalogPath {
                    public_id: "legacy.txt".to_string(),
                    normalized_utf8: Some("legacy.txt".to_string()),
                },
                size: meta_bytes.len() as u64,
                language: None,
                classification: crate::domain::FileClassification::for_code_path("legacy.txt"),
                disposition: FileDisposition::MetadataOnly {
                    reason: MetadataOnlyReason::UnsupportedTextEncoding,
                },
                content_hash: None,
            },
            CatalogEntry {
                path: CatalogPath {
                    public_id: "oversized.bin".to_string(),
                    normalized_utf8: Some("oversized.bin".to_string()),
                },
                size: hard_bytes.len() as u64,
                language: None,
                classification: crate::domain::FileClassification::for_code_path("oversized.bin"),
                disposition: FileDisposition::HardSkip {
                    reason: HardSkipReason::PerFileCeiling,
                },
                content_hash: None,
            },
        ];

        let result = stat_check_files_from_view(
            &capture_verify_view(&index),
            &HashMap::new(),
            tmp.path(),
            &|| false,
        )
        .unwrap();
        assert!(
            !result
                .new_files
                .iter()
                .any(|p| p == "legacy.txt" || p == "oversized.bin"),
            "unchanged terminal catalog paths must not be rediscovered as new: {:?}",
            result.new_files
        );
        assert!(
            result.new_files.contains(&"brand_new.rs".to_string()),
            "a path absent from both resident rows and the terminal catalog must still be new"
        );
        assert!(
            result.changed.is_empty(),
            "unchanged terminals are not changed"
        );
        assert!(
            result.deleted.is_empty(),
            "present terminals are not deleted"
        );
    }

    /// Snapshot round-trip must keep terminal catalog entries, and a second
    /// verify pass over an unchanged tree must report zero new files for them.
    #[test]
    fn restore_with_terminal_catalog_reports_zero_new_when_unchanged() {
        let tmp = TempDir::new().unwrap();
        let content = b"fn main() {}\n";
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), content).unwrap();
        let meta_bytes = b"latin1-\xe9-text";
        let hard_bytes = vec![0u8; 32];
        std::fs::write(tmp.path().join("encoding.txt"), meta_bytes).unwrap();
        std::fs::write(tmp.path().join("blob.bin"), &hard_bytes).unwrap();

        let mut index = make_live_index_with_files(vec![("src/main.rs", content)]);
        // Stamp the resident row with the on-disk mtime so the stat pass is quiet.
        let mtime_secs = std::fs::metadata(tmp.path().join("src/main.rs"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        {
            let file = Arc::make_mut(index.files.get_mut("src/main.rs").unwrap());
            file.mtime_secs = mtime_secs;
        }
        index.manifest_entries = vec![
            CatalogEntry {
                path: CatalogPath {
                    public_id: "blob.bin".to_string(),
                    normalized_utf8: Some("blob.bin".to_string()),
                },
                size: hard_bytes.len() as u64,
                language: None,
                classification: crate::domain::FileClassification::for_code_path("blob.bin"),
                disposition: FileDisposition::HardSkip {
                    reason: HardSkipReason::PerFileCeiling,
                },
                content_hash: None,
            },
            CatalogEntry {
                path: CatalogPath {
                    public_id: "encoding.txt".to_string(),
                    normalized_utf8: Some("encoding.txt".to_string()),
                },
                size: meta_bytes.len() as u64,
                language: None,
                classification: crate::domain::FileClassification::for_code_path("encoding.txt"),
                disposition: FileDisposition::MetadataOnly {
                    reason: MetadataOnlyReason::UnsupportedTextEncoding,
                },
                content_hash: None,
            },
            CatalogEntry {
                path: CatalogPath {
                    public_id: "src/main.rs".to_string(),
                    normalized_utf8: Some("src/main.rs".to_string()),
                },
                size: content.len() as u64,
                language: LanguageId::from_extension("rs"),
                classification: crate::domain::FileClassification::for_code_path("src/main.rs"),
                disposition: FileDisposition::Indexed {
                    targets: IndexTargets::CodeAndKnowledge,
                    parse_status: crate::domain::index::ParseStatus::Parsed,
                },
                content_hash: Some(crate::hash::digest_hex(content)),
            },
        ];
        let expected_terminals = index.manifest_entries.clone();

        serialize_index(&index, tmp.path()).expect("serialize");
        let snapshot = load_snapshot(tmp.path()).expect("load snapshot");
        let loaded = snapshot_to_live_index(snapshot, tmp.path());
        assert_eq!(
            loaded.manifest_entries, expected_terminals,
            "terminal catalog entries must survive the snapshot round-trip"
        );

        let snapshot_mtimes: HashMap<String, u64> = loaded
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect();
        let result = stat_check_files_from_view(
            &capture_verify_view(&loaded),
            &snapshot_mtimes,
            tmp.path(),
            &|| false,
        )
        .unwrap();
        assert_eq!(
            result.new_files,
            Vec::<String>::new(),
            "second restore over an unchanged tree must report 0 new; got {:?}",
            result.new_files
        );
        assert!(
            result.changed.is_empty(),
            "unchanged restore must report 0 changed"
        );
        assert!(
            result.deleted.is_empty(),
            "unchanged restore must report 0 deleted"
        );
    }

    // ── spot_verify_sample tests ──────────────────────────────────────────────

    #[test]
    fn test_spot_verify_catches_content_hash_mismatch() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("a.rs");
        // On-disk content is different from what's in the index
        std::fs::write(&file_path, b"fn modified() {}").unwrap();

        let mut file_map: HashMap<String, Arc<IndexedFile>> = HashMap::new();
        file_map.insert(
            "a.rs".to_string(),
            Arc::new(IndexedFile {
                relative_path: "a.rs".to_string(),
                language: LanguageId::Rust,
                classification: crate::domain::FileClassification::for_code_path("a.rs"),
                content: b"fn original() {}".to_vec(), // old content
                symbols: vec![],
                parse_status: ParseStatus::Parsed,
                parse_diagnostic: None,
                byte_len: 16,
                content_hash: crate::hash::digest_hex(b"fn original() {}"), // stale hash
                references: vec![],
                alias_map: HashMap::new(),
                mtime_secs: 0,
                secrets: None,
            }),
        );
        let trigram_index = crate::live_index::trigram::TrigramIndex::build_from_files(&file_map);
        let mut index = LiveIndex {
            files: file_map,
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

        // Sample 100% to ensure the file is included
        let (mismatches, _) = spot_verify_sample_from_view(
            &capture_verify_view(&index),
            tmp.path(),
            1.0,
            None,
            &|| false,
        )
        .unwrap();
        assert!(
            mismatches.contains(&"a.rs".to_string()),
            "hash mismatch should be detected"
        );
    }

    #[test]
    fn test_spot_verify_no_mismatch_when_hashes_match() {
        let tmp = TempDir::new().unwrap();
        let content = b"fn current() {}";
        let file_path = tmp.path().join("a.rs");
        std::fs::write(&file_path, content).unwrap();

        let hash = crate::hash::digest_hex(content);
        let mut file_map: HashMap<String, Arc<IndexedFile>> = HashMap::new();
        file_map.insert(
            "a.rs".to_string(),
            Arc::new(IndexedFile {
                relative_path: "a.rs".to_string(),
                language: LanguageId::Rust,
                classification: crate::domain::FileClassification::for_code_path("a.rs"),
                content: content.to_vec(),
                symbols: vec![],
                parse_status: ParseStatus::Parsed,
                parse_diagnostic: None,
                byte_len: content.len() as u64,
                content_hash: hash,
                references: vec![],
                alias_map: HashMap::new(),
                mtime_secs: 0,
                secrets: None,
            }),
        );
        let trigram_index = crate::live_index::trigram::TrigramIndex::build_from_files(&file_map);
        let mut index = LiveIndex {
            files: file_map,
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

        let (mismatches, _) = spot_verify_sample_from_view(
            &capture_verify_view(&index),
            tmp.path(),
            1.0,
            None,
            &|| false,
        )
        .unwrap();
        assert!(mismatches.is_empty(), "no mismatch when hash is current");
    }

    #[test]
    fn test_spot_verify_empty_index_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![]);
        let (mismatches, _) = spot_verify_sample_from_view(
            &capture_verify_view(&index),
            tmp.path(),
            0.10,
            None,
            &|| false,
        )
        .unwrap();
        assert!(mismatches.is_empty(), "empty index returns empty vec");
    }

    // ── Snapshot atomicity test ───────────────────────────────────────────────

    #[test]
    fn test_snapshot_path_locks_isolate_distinct_projects() {
        let first = TempDir::new().expect("create first project");
        let second = TempDir::new().expect("create second project");

        let (_, first_lock) =
            snapshot_path_and_lock(first.path()).expect("resolve first snapshot lock");
        let (_, same_lock) = snapshot_path_and_lock(&first.path().join("."))
            .expect("resolve canonical-equivalent snapshot lock");
        let (_, second_lock) =
            snapshot_path_and_lock(second.path()).expect("resolve second snapshot lock");

        assert!(
            Arc::ptr_eq(&first_lock, &same_lock),
            "canonical-equivalent snapshot paths must share one lock"
        );
        assert!(
            !Arc::ptr_eq(&first_lock, &second_lock),
            "different snapshot paths must not share a lock"
        );

        let first_guard = first_lock.write.lock().expect("lock first snapshot path");
        assert!(
            same_lock.write.try_lock().is_err(),
            "same-path writes must serialize"
        );
        assert!(
            second_lock.write.try_lock().is_ok(),
            "different snapshot paths must not block each other"
        );
        drop(first_guard);
    }

    #[test]
    fn test_reset_snapshot_state_waits_for_snapshot_path_lock() {
        let tmp = TempDir::new().expect("create project");
        let symforge_dir = tmp.path().join(".symforge");
        std::fs::create_dir_all(&symforge_dir).expect("create .symforge");
        let snapshot_path = symforge_dir.join(INDEX_FILENAME);
        serialize_index(
            &make_live_index_with_files(vec![("src/lib.rs", b"fn source_file() {}\n")]),
            tmp.path(),
        )
        .expect("write valid owned snapshot");

        let (_, snapshot_lock) = snapshot_path_and_lock(tmp.path()).expect("resolve snapshot lock");
        let write_guard = snapshot_lock
            .write
            .lock()
            .expect("hold snapshot write lock");
        let project_root = tmp.path().to_path_buf();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reset_thread = std::thread::spawn(move || {
            started_tx.send(()).expect("signal reset start");
            let report = reset_snapshot_state(&project_root);
            done_tx.send(report).expect("send reset result");
        });

        started_rx.recv().expect("reset thread started");
        let early_result = done_rx.recv_timeout(Duration::from_millis(200)).ok();
        let snapshot_survived_while_locked = snapshot_path.exists();
        drop(write_guard);

        let completed_early = early_result.is_some();
        let report = match early_result {
            Some(report) => report,
            None => done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("reset should finish after releasing lock"),
        }
        .expect("reset snapshot state");
        reset_thread.join().expect("join reset thread");

        assert!(
            !completed_early,
            "reset must block while a snapshot write owns the path lock"
        );
        assert!(
            snapshot_survived_while_locked,
            "reset must not delete the published snapshot during a write"
        );
        assert_eq!(report.removed_count(), 1);
        assert!(!snapshot_path.exists());
    }

    /// Recovered finding #10: quarantine removes the ACTIVE snapshot, so it must
    /// serialize on the same per-path lock as `write_snapshot` /
    /// `reset_snapshot_state` — otherwise it can delete `index.bin` in the
    /// middle of an atomic publish.
    #[test]
    fn test_quarantine_waits_for_snapshot_path_lock() {
        let tmp = TempDir::new().expect("create project");
        let symforge_dir = tmp.path().join(".symforge");
        std::fs::create_dir_all(&symforge_dir).expect("create .symforge");
        let snapshot_path = symforge_dir.join(INDEX_FILENAME);
        std::fs::write(&snapshot_path, b"corrupt snapshot bytes").expect("write snapshot");

        let (_, snapshot_lock) = snapshot_path_and_lock(tmp.path()).expect("resolve snapshot lock");
        let write_guard = snapshot_lock
            .write
            .lock()
            .expect("hold snapshot write lock");
        let project_root = tmp.path().to_path_buf();
        let thread_snapshot_path = snapshot_path.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let quarantine_thread = std::thread::spawn(move || {
            started_tx.send(()).expect("signal quarantine start");
            let result = quarantine_bad_snapshot(
                &project_root,
                &thread_snapshot_path,
                b"corrupt snapshot bytes",
                "test-reason",
                "test detail".to_string(),
            );
            done_tx.send(result).expect("send quarantine result");
        });

        started_rx.recv().expect("quarantine thread started");
        let early_result = done_rx.recv_timeout(Duration::from_millis(200)).ok();
        let snapshot_survived_while_locked = snapshot_path.exists();
        drop(write_guard);

        let completed_early = early_result.is_some();
        let result = match early_result {
            Some(result) => result,
            None => done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("quarantine should finish after releasing lock"),
        }
        .expect("quarantine bad snapshot");
        quarantine_thread.join().expect("join quarantine thread");

        assert!(
            !completed_early,
            "quarantine must block while a snapshot write owns the path lock"
        );
        assert!(
            snapshot_survived_while_locked,
            "quarantine must not delete the published snapshot during a write"
        );
        assert!(result.exists(), "quarantine artifact written");
        assert!(!snapshot_path.exists(), "bad snapshot removed after lock");
    }

    fn plant_quarantined_snapshot_pairs(root: &Path, count: u64) -> PathBuf {
        let dir = paths::resolve_index_snapshot_quarantine_dir(root);
        std::fs::create_dir_all(&dir).expect("create snapshot quarantine");
        for offset in 0..count {
            let stem = format!(
                "{}-000000007-{offset:016x}-version-mismatch",
                1_000 + offset
            );
            std::fs::write(dir.join(format!("{stem}.bin")), b"old snapshot").unwrap();
            std::fs::write(dir.join(format!("{stem}.json")), b"{}").unwrap();
        }
        dir
    }

    fn quarantined_snapshot_stems(dir: &Path) -> Vec<String> {
        let mut stems: Vec<String> = std::fs::read_dir(dir)
            .expect("read snapshot quarantine")
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                matches!(
                    path.extension().and_then(|extension| extension.to_str()),
                    Some("bin" | "json")
                )
            })
            .map(|path| path.file_stem().unwrap().to_string_lossy().into_owned())
            .collect();
        stems.sort();
        stems.dedup();
        stems
    }

    #[test]
    fn quarantining_a_snapshot_keeps_only_the_two_newest_pairs_of_each_reason() {
        let tmp = TempDir::new().expect("create project");
        let dir = plant_quarantined_snapshot_pairs(tmp.path(), 5);
        std::fs::write(dir.join("notes.bin"), b"operator note").unwrap();
        let migration = tmp
            .path()
            .join(".symforge")
            .join("v11")
            .join("quarantine")
            .join("index-snapshots");
        std::fs::create_dir_all(&migration).unwrap();
        let migration_seed = migration.join("1000-000000007-0000000000000000-version-mismatch.bin");
        std::fs::write(&migration_seed, b"seed").unwrap();
        let active = tmp.path().join(".symforge").join(INDEX_FILENAME);
        std::fs::write(&active, b"corrupt snapshot bytes").unwrap();

        let preserved = quarantine_bad_snapshot(
            tmp.path(),
            &active,
            b"corrupt snapshot bytes",
            "deserialize-error",
            "test detail".to_string(),
        )
        .expect("quarantine bad snapshot");

        let newest = preserved
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            quarantined_snapshot_stems(&dir),
            vec![
                "1003-000000007-0000000000000003-version-mismatch".to_string(),
                "1004-000000007-0000000000000004-version-mismatch".to_string(),
                newest,
                "notes".to_string(),
            ],
            "only the two newest quarantined pairs of each reason remain and unrelated files are untouched"
        );
        assert!(preserved.exists());
        assert!(preserved.with_extension("json").exists());
        assert!(
            migration_seed.exists(),
            "the migration quarantine is never pruned"
        );
    }

    #[test]
    fn a_successful_snapshot_write_prunes_the_quarantine_to_two_pairs() {
        let tmp = TempDir::new().expect("create project");
        let dir = plant_quarantined_snapshot_pairs(tmp.path(), 5);
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}\n")]);

        serialize_index(&index, tmp.path()).expect("serialize");

        assert_eq!(
            quarantined_snapshot_stems(&dir),
            vec![
                "1003-000000007-0000000000000003-version-mismatch".to_string(),
                "1004-000000007-0000000000000004-version-mismatch".to_string(),
            ]
        );
    }

    fn quarantine_snapshot_bytes(root: &Path, bytes: &[u8], reason: &str) -> PathBuf {
        let active = root.join(".symforge").join(INDEX_FILENAME);
        std::fs::create_dir_all(active.parent().unwrap()).unwrap();
        std::fs::write(&active, bytes).unwrap();
        quarantine_bad_snapshot(root, &active, bytes, reason, "test detail".to_string())
            .expect("quarantine bad snapshot")
    }

    #[test]
    fn three_real_quarantines_of_one_reason_leave_the_two_newest() {
        let tmp = TempDir::new().expect("create project");
        let oldest = quarantine_snapshot_bytes(tmp.path(), b"corrupt 0", "deserialize-error");
        let middle = quarantine_snapshot_bytes(tmp.path(), b"corrupt 1", "deserialize-error");
        let newest = quarantine_snapshot_bytes(tmp.path(), b"corrupt 2", "deserialize-error");

        assert!(!oldest.exists() && !oldest.with_extension("json").exists());
        assert!(middle.exists() && newest.exists());
        assert_eq!(
            quarantined_snapshot_stems(newest.parent().unwrap()).len(),
            2
        );
    }

    #[test]
    fn a_foreign_snapshot_stays_quarantined_through_later_quarantines_of_another_reason() {
        let tmp = TempDir::new().expect("create project");
        let foreign = quarantine_snapshot_bytes(tmp.path(), b"foreign", "project-id-mismatch");
        for n in 0..3 {
            quarantine_snapshot_bytes(
                tmp.path(),
                format!("corrupt {n}").as_bytes(),
                "deserialize-error",
            );
        }

        assert!(foreign.exists() && foreign.with_extension("json").exists());
        assert_eq!(
            quarantined_snapshot_stems(foreign.parent().unwrap()).len(),
            3,
            "the foreign pair and the two newest of the other reason remain"
        );
    }

    #[test]
    fn test_snapshot_temp_paths_are_unique_and_process_scoped() {
        let tmp = TempDir::new().expect("create project");
        let symforge_dir = paths::ensure_symforge_dir(tmp.path()).expect("create .symforge");

        let first = next_snapshot_temp_path(&symforge_dir);
        let second = next_snapshot_temp_path(&symforge_dir);
        let process_prefix = format!("{INDEX_TMP_FILENAME}.{}.", std::process::id());

        assert_ne!(
            first, second,
            "each snapshot write needs a unique temp path"
        );
        for path in [first, second] {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("temp path has a UTF-8 file name");
            assert!(
                name.starts_with(&process_prefix),
                "temp name must include the writer PID and counter: {name}"
            );
        }
    }

    #[test]
    fn test_snapshot_write_error_removes_owned_temp_file() {
        let tmp = TempDir::new().expect("create project");
        let symforge_dir = paths::ensure_symforge_dir(tmp.path()).expect("create .symforge");
        let blocking_final_path = symforge_dir.join(INDEX_FILENAME);
        std::fs::create_dir(&blocking_final_path).expect("block snapshot rename with directory");
        std::fs::write(
            blocking_final_path.join("sentinel"),
            b"keep directory non-empty",
        )
        .expect("write blocking sentinel");
        let index = make_live_index_with_files(vec![("src/lib.rs", b"fn lib() {}")]);

        serialize_index(&index, tmp.path()).expect_err("snapshot rename should fail");

        let leftover_temps: Vec<_> = std::fs::read_dir(&symforge_dir)
            .expect("list .symforge")
            .map(|entry| entry.expect("read .symforge entry"))
            .filter(|entry| is_unique_snapshot_temp_name(&entry.file_name()))
            .map(|entry| entry.path())
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "failed writes must remove their own temp file: {leftover_temps:?}"
        );
    }

    fn capture_named_tmp_persist_stages<R>(op: impl FnOnce() -> R) -> (R, Vec<&'static str>) {
        super::SNAPSHOT_PERSIST_STAGES.with(|cell| {
            *cell.borrow_mut() = Some(Vec::new());
        });
        let result = op();
        let stages = super::SNAPSHOT_PERSIST_STAGES
            .with(|cell| cell.borrow_mut().take())
            .unwrap_or_default();
        (result, stages)
    }

    fn assert_sync_all_before_rename(stages: &[&'static str]) {
        let sync_all = stages
            .iter()
            .position(|stage| *stage == "sync_all")
            .expect("persist wrapper must observe File::sync_all");
        let rename = stages
            .iter()
            .position(|stage| *stage == "rename")
            .expect("persist wrapper must observe rename");
        assert!(
            sync_all < rename,
            "sync_all must be recorded before rename, got {stages:?}"
        );
    }

    #[test]
    fn snapshot_sync_all_is_observed_before_rename() {
        let tmp = TempDir::new().expect("create project");
        let dest = tmp.path().join("index.bin");
        let named_tmp = tmp.path().join("index.bin.tmp.1.0");
        std::fs::write(&dest, b"old-bytes").expect("seed previous dest");

        let ((), helper_stages) = capture_named_tmp_persist_stages(|| {
            super::persist_named_tmp(&named_tmp, &dest, b"new-bytes", false, || Ok(()))
                .expect("helper persist");
        });
        assert_sync_all_before_rename(&helper_stages);
        assert_eq!(
            std::fs::read(&dest).expect("read helper dest"),
            b"new-bytes",
            "completed persist leaves the new bytes"
        );

        let index = make_live_index_with_files(vec![("src/lib.rs", b"fn lib() {}")]);
        let ((), snapshot_stages) = capture_named_tmp_persist_stages(|| {
            serialize_index(&index, tmp.path()).expect("write_snapshot persist");
        });
        assert_sync_all_before_rename(&snapshot_stages);
        let snapshot_path = tmp.path().join(".symforge").join(INDEX_FILENAME);
        let snapshot_bytes = std::fs::read(&snapshot_path).expect("read snapshot");
        let restored = decode_snapshot(&snapshot_bytes)
            .expect("completed write_snapshot leaves decodable new bytes");
        assert_eq!(restored.files.len(), 1);

        let (report, artifact_stages) = capture_named_tmp_persist_stages(|| {
            export_artifact_legacy(&index, tmp.path()).expect("export_artifact persist")
        });
        assert_sync_all_before_rename(&artifact_stages);
        let zst = std::fs::read(&report.path).expect("read zst");
        assert!(
            !zst.is_empty(),
            "completed artifact persist leaves zst bytes"
        );
        let metadata = std::fs::read(&report.metadata_path).expect("read artifact.json");
        assert!(
            !metadata.is_empty(),
            "artifact.json persist leaves the new bytes"
        );
    }

    struct FailNamedTmpSyncAll;

    impl Drop for FailNamedTmpSyncAll {
        fn drop(&mut self) {
            super::FAIL_NAMED_TMP_SYNC_ALL.with(|cell| cell.set(false));
        }
    }

    #[test]
    fn snapshot_sync_all_failure_does_not_rename_or_report_success() {
        let tmp = TempDir::new().expect("create project");
        let dest = tmp.path().join("index.bin");
        let named_tmp = tmp.path().join("index.bin.tmp.1.0");
        std::fs::write(&dest, b"old-bytes").expect("seed previous dest");
        let _fail = FailNamedTmpSyncAll;
        super::FAIL_NAMED_TMP_SYNC_ALL.with(|cell| cell.set(true));

        let (result, stages) = capture_named_tmp_persist_stages(|| {
            super::persist_named_tmp(&named_tmp, &dest, b"new-bytes", false, || Ok(()))
        });
        assert!(
            result.is_err(),
            "simulated sync_all failure must not report success"
        );
        assert!(
            !stages.contains(&"rename"),
            "sync_all failure must not rename, got {stages:?}"
        );
        assert_eq!(
            std::fs::read(&dest).expect("read dest after failed persist"),
            b"old-bytes",
            "previous dest bytes stay in place"
        );
        assert!(
            !named_tmp.exists(),
            "failed write must remove its tmp: {}",
            named_tmp.display()
        );
    }

    #[test]
    fn test_serialize_creates_symforge_dir() {
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![("src/lib.rs", b"fn lib() {}")]);

        serialize_index(&index, tmp.path()).expect("serialize should succeed");

        assert!(
            tmp.path().join(".symforge").join("index.bin").exists(),
            ".symforge/index.bin should be created"
        );
    }

    #[test]
    fn test_reset_snapshot_state_deletes_only_snapshot_scope() {
        let tmp = TempDir::new().unwrap();
        let symforge_dir = tmp.path().join(".symforge");
        let source_dir = tmp.path().join("src");
        std::fs::create_dir_all(&symforge_dir).expect("create .symforge");
        std::fs::create_dir_all(&source_dir).expect("create source dir");
        std::fs::write(source_dir.join("lib.rs"), "fn source_file() {}\n").expect("write source");
        serialize_index(
            &make_live_index_with_files(vec![("src/lib.rs", b"fn source_file() {}\n")]),
            tmp.path(),
        )
        .expect("write valid owned snapshot");
        std::fs::write(symforge_dir.join("index.bin.tmp"), b"stale tmp").expect("write tmp");
        let stale_unique_tmp = symforge_dir.join("index.bin.tmp.4242.7");
        let unrelated_similar_name = symforge_dir.join("index.bin.tmp.not-owned");
        std::fs::write(&stale_unique_tmp, b"stale unique tmp").expect("write unique tmp");
        std::fs::write(&unrelated_similar_name, b"unrelated").expect("write similar sentinel");
        std::fs::write(symforge_dir.join("frecency.db"), b"unrelated").expect("write sentinel");

        let report = reset_snapshot_state(tmp.path()).expect("reset snapshot state");

        assert_eq!(report.removed_count(), 3);
        assert!(!symforge_dir.join("index.bin").exists());
        assert!(!symforge_dir.join("index.bin.tmp").exists());
        assert!(!stale_unique_tmp.exists());
        assert!(
            unrelated_similar_name.exists(),
            "reset must only remove PID-and-counter temp names"
        );
        assert!(
            symforge_dir.join("frecency.db").exists(),
            "reset must preserve unrelated .symforge state"
        );
        assert!(
            source_dir.join("lib.rs").exists(),
            "reset must never delete source files"
        );
    }

    // ── FrecencyStore init hook tests ─────────────────────────────────────────

    use crate::live_index::frecency::{FRECENCY_FLAG_ENV, FrecencyStore};
    use std::path::PathBuf;
    use std::sync::Mutex as StdMutex;

    // Serialize tests that mutate FRECENCY_FLAG_ENV so a parallel runner (or a
    // sibling test that forgets to clear) cannot interleave env transitions.
    static FRECENCY_ENV_LOCK: StdMutex<()> = StdMutex::new(());

    #[allow(unsafe_code)] // test-only flag helper runs under FRECENCY_ENV_LOCK.
    fn clear_frecency_flag() {
        // SAFETY: callers hold FRECENCY_ENV_LOCK and tests run with
        // --test-threads=1 per the project test policy.
        unsafe { std::env::remove_var(FRECENCY_FLAG_ENV) };
    }

    /// Commit `count` empty-tree commits to the repo at `root`, parenting each
    /// on the last commit of `HEAD`. Returns the SHA of the final commit.
    fn make_commits(root: &Path, count: usize, base_msg: &str) -> String {
        let repo = git2::Repository::open(root).expect("open test repo");
        let sig = git2::Signature::now("t", "t@x").expect("sig");
        let tree_id = {
            let mut idx = repo.index().expect("index");
            idx.write_tree().expect("write tree")
        };
        let tree = repo.find_tree(tree_id).expect("find tree");
        let mut head = repo
            .head()
            .expect("head")
            .peel_to_commit()
            .expect("peel head");
        for i in 0..count {
            let oid = git_test_helpers::commit_head_with_retry(
                &repo,
                &sig,
                &sig,
                &format!("{base_msg} {i}"),
                &tree,
                &[&head],
            );
            head = repo.find_commit(oid).expect("find commit");
        }
        head.id().to_string()
    }

    /// Copy `src`'s tree into `dst` (test-only stand-in for baking a
    /// workspace layer at a different root).
    fn copy_tree(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).expect("create dst");
        for entry in std::fs::read_dir(src).expect("read src") {
            let entry = entry.expect("dir entry");
            let target = dst.join(entry.file_name());
            if entry.file_type().expect("file type").is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), &target).expect("copy file");
            }
        }
    }

    /// Task #23: a host-baked artifact restores at a DIFFERENT root via the
    /// explicit portable lane — path-derived identities rebound, files intact
    /// — and the restore-once policy refuses a second in-process attempt.
    #[test]
    fn portable_import_rebinds_nongit_snapshot_across_roots() {
        super::reset_portable_import_guard_for_tests();
        let host = TempDir::new().expect("host root");
        std::fs::write(host.path().join("lib.rs"), "pub fn baked() {}\n").expect("seed");
        let shared = LiveIndex::load(host.path()).expect("host cold load");
        export_artifact_legacy(&shared.read(), host.path()).expect("host bake");

        let guest = TempDir::new().expect("guest root");
        copy_tree(host.path(), guest.path());

        let placement = project_local_placement(guest.path());
        let snapshot = super::import_portable_snapshot(
            guest.path(),
            &placement,
            super::PortableSnapshotProvenance::HostBakedImageLayer,
        )
        .expect("portable import must accept the moved bake");
        let guest_id = crate::discovery::project_id_for_canonical_root(
            &dunce::canonicalize(guest.path()).expect("canonical guest"),
        );
        assert_eq!(snapshot.project_id, guest_id, "identity rebound to guest");
        assert_eq!(snapshot.source_identity.project_id, guest_id);
        assert_eq!(snapshot.files.len(), 1);

        // Restore-once: any second in-process attempt is refused.
        assert!(
            super::import_portable_snapshot(
                guest.path(),
                &placement,
                super::PortableSnapshotProvenance::HostBakedImageLayer,
            )
            .is_none(),
            "second portable import must be refused"
        );
    }

    /// Task #23: the content-derived git fingerprint stays ENFORCED against
    /// the restoring workspace — a bake restored into a workspace with a
    /// different history (or none at all) is refused, never rebound.
    #[test]
    fn portable_import_refuses_git_fingerprint_drift() {
        // Positive control first: same history moved wholesale restores.
        super::reset_portable_import_guard_for_tests();
        let host = TempDir::new().expect("host root");
        init_repo_with_root_commit(host.path());
        std::fs::write(host.path().join("lib.rs"), "pub fn baked() {}\n").expect("seed");
        let shared = LiveIndex::load(host.path()).expect("host cold load");
        export_artifact_legacy(&shared.read(), host.path()).expect("host bake");

        let guest_same = TempDir::new().expect("guest same-history");
        copy_tree(host.path(), guest_same.path());
        assert!(
            super::import_portable_snapshot(
                guest_same.path(),
                &project_local_placement(guest_same.path()),
                super::PortableSnapshotProvenance::HostBakedImageLayer,
            )
            .is_some(),
            "same git history at a new root must import"
        );

        // Different history: fresh repo (different root commit) at the guest.
        // A FIXED-epoch signature, not `Signature::now` — the helper's empty
        // tree + same author + same message mints an IDENTICAL commit SHA when
        // both inits land in the same wall-clock second, which is no
        // divergence at all.
        super::reset_portable_import_guard_for_tests();
        let guest_drift = TempDir::new().expect("guest drifted");
        copy_tree(host.path(), guest_drift.path());
        std::fs::remove_dir_all(guest_drift.path().join(".git")).expect("drop copied history");
        {
            let repo = git2::Repository::init(guest_drift.path()).expect("drift init");
            let sig = git2::Signature::new("t", "t@x", &git2::Time::new(946_684_800, 0))
                .expect("fixed-epoch sig");
            let tree_id = {
                let mut idx = repo.index().expect("index");
                idx.write_tree().expect("write tree")
            };
            let tree = repo.find_tree(tree_id).expect("find tree");
            git_test_helpers::commit_head_with_retry(&repo, &sig, &sig, "drifted root", &tree, &[]);
        }
        assert!(
            super::import_portable_snapshot(
                guest_drift.path(),
                &project_local_placement(guest_drift.path()),
                super::PortableSnapshotProvenance::HostBakedImageLayer,
            )
            .is_none(),
            "diverged git history must refuse the bake"
        );

        // No repository at all: a git-fingerprinted bake needs one.
        super::reset_portable_import_guard_for_tests();
        let guest_bare = TempDir::new().expect("guest no-git");
        copy_tree(host.path(), guest_bare.path());
        std::fs::remove_dir_all(guest_bare.path().join(".git")).expect("drop history");
        assert!(
            super::import_portable_snapshot(
                guest_bare.path(),
                &project_local_placement(guest_bare.path()),
                super::PortableSnapshotProvenance::HostBakedImageLayer,
            )
            .is_none(),
            "git-fingerprinted bake without a workspace repository must refuse"
        );
    }

    /// Initialize a repo at `root` with one root commit. Returns that SHA.
    fn init_repo_with_root_commit(root: &Path) -> String {
        let repo = git2::Repository::init(root).expect("init");
        let sig = git2::Signature::now("t", "t@x").expect("sig");
        let tree_id = {
            let mut idx = repo.index().expect("index");
            idx.write_tree().expect("write tree")
        };
        let tree = repo.find_tree(tree_id).expect("find tree");
        let oid = git_test_helpers::commit_head_with_retry(&repo, &sig, &sig, "root", &tree, &[]);
        oid.to_string()
    }

    #[test]
    fn init_frecency_store_is_noop_when_flag_unset() {
        let _g = FRECENCY_ENV_LOCK.lock().unwrap();
        clear_frecency_flag();
        let tmp = TempDir::new().unwrap();
        let project_state =
            crate::domain::ProjectStateDir::new(tmp.path().join(paths::SYMFORGE_DIR_NAME));
        init_frecency_store(tmp.path(), &project_state);
        assert!(
            !crate::live_index::frecency::frecency_db_path(&project_state).exists(),
            "init must not create the frecency database when flag is unset"
        );
        assert!(
            !tmp.path().join(paths::SYMFORGE_DIR_NAME).exists(),
            "init must not create the .symforge directory when flag is unset"
        );
    }

    #[test]
    fn run_frecency_init_is_noop_when_project_root_is_not_a_repo() {
        // A path with no .git ancestry must degrade gracefully: the DB may be
        // opened (migrate is cheap), but no reset policy can apply since there
        // is no HEAD to read. We assert no last_head gets stored.
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("frecency.db");
        run_frecency_init(&db_path, tmp.path()).expect("init returns Ok on missing repo");
        let store = FrecencyStore::open(&db_path).unwrap();
        assert_eq!(
            store.last_head().unwrap(),
            None,
            "no HEAD should be recorded when the project root is not a git repo"
        );
    }

    #[test]
    fn run_frecency_init_records_head_on_first_session() {
        let tmp = TempDir::new().unwrap();
        let sha = init_repo_with_root_commit(tmp.path());
        let db_path = tmp.path().join("frecency.db");
        run_frecency_init(&db_path, tmp.path()).expect("init ok");
        let store = FrecencyStore::open(&db_path).unwrap();
        assert_eq!(store.last_head().unwrap().as_deref(), Some(sha.as_str()));
    }

    #[test]
    fn run_frecency_init_is_noop_when_head_unchanged() {
        let tmp = TempDir::new().unwrap();
        let sha = init_repo_with_root_commit(tmp.path());
        let db_path = tmp.path().join("frecency.db");
        // Seed: stored_head matches current, some bumps already exist.
        {
            let store = FrecencyStore::open(&db_path).unwrap();
            store.bump(&[PathBuf::from("src/a.rs")], 0).unwrap();
            store.bump(&[PathBuf::from("src/a.rs")], 0).unwrap();
            store
                .reset_or_halve_on_head_change(None, &sha, None)
                .unwrap();
        }
        run_frecency_init(&db_path, tmp.path()).expect("init ok");
        let store = FrecencyStore::open(&db_path).unwrap();
        assert_eq!(
            store.score(Path::new("src/a.rs"), 0).unwrap(),
            2.0,
            "same-HEAD init must not reset hit counts"
        );
        assert_eq!(store.last_head().unwrap().as_deref(), Some(sha.as_str()));
    }

    #[test]
    fn run_frecency_init_halves_at_100_commits() {
        let tmp = TempDir::new().unwrap();
        let first = init_repo_with_root_commit(tmp.path());
        let db_path = tmp.path().join("frecency.db");
        {
            let store = FrecencyStore::open(&db_path).unwrap();
            for _ in 0..10 {
                store.bump(&[PathBuf::from("src/a.rs")], 0).unwrap();
            }
            store
                .reset_or_halve_on_head_change(None, &first, None)
                .unwrap();
        }
        let _new_head = make_commits(tmp.path(), 100, "advance");
        run_frecency_init(&db_path, tmp.path()).expect("init ok");
        let store = FrecencyStore::open(&db_path).unwrap();
        assert_eq!(
            store.score(Path::new("src/a.rs"), 0).unwrap(),
            5.0,
            "100 commits falls into the 50..=500 band and must halve"
        );
    }

    #[test]
    fn run_frecency_init_zeros_above_500_commits() {
        let tmp = TempDir::new().unwrap();
        let first = init_repo_with_root_commit(tmp.path());
        let db_path = tmp.path().join("frecency.db");
        {
            let store = FrecencyStore::open(&db_path).unwrap();
            for _ in 0..10 {
                store.bump(&[PathBuf::from("src/a.rs")], 0).unwrap();
            }
            store
                .reset_or_halve_on_head_change(None, &first, None)
                .unwrap();
        }
        let _new_head = make_commits(tmp.path(), 501, "advance");
        run_frecency_init(&db_path, tmp.path()).expect("init ok");
        let store = FrecencyStore::open(&db_path).unwrap();
        assert_eq!(
            store.score(Path::new("src/a.rs"), 0).unwrap(),
            0.0,
            ">500 commits must zero hit counts"
        );
    }

    #[allow(unsafe_code)] // test-only flag mutation runs under FRECENCY_ENV_LOCK.
    #[test]
    fn init_frecency_store_with_flag_on_wires_boot_policy() {
        let _g = FRECENCY_ENV_LOCK.lock().unwrap();
        let tmp = TempDir::new().unwrap();
        let sha = init_repo_with_root_commit(tmp.path());
        // SAFETY: test holds FRECENCY_ENV_LOCK; tests are --test-threads=1.
        unsafe { std::env::set_var(FRECENCY_FLAG_ENV, "1") };
        let project_state =
            crate::domain::ProjectStateDir::new(tmp.path().join(paths::SYMFORGE_DIR_NAME));
        init_frecency_store(tmp.path(), &project_state);
        clear_frecency_flag();
        let db_path = crate::live_index::frecency::frecency_db_path(&project_state);
        assert!(
            db_path.exists(),
            "flag=1 init must create the frecency database"
        );
        let store = FrecencyStore::open(&db_path).unwrap();
        assert_eq!(
            store.last_head().unwrap().as_deref(),
            Some(sha.as_str()),
            "flag=1 init must record current HEAD"
        );
    }

    #[test]
    fn test_serialize_idempotent() {
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![("a.rs", b"fn a() {}")]);

        // Serialize twice — should succeed both times (no leftover .tmp)
        serialize_index(&index, tmp.path()).expect("first serialize should succeed");
        serialize_index(&index, tmp.path()).expect("second serialize should succeed");

        assert!(tmp.path().join(".symforge").join("index.bin").exists());
        // No tmp file should remain
        assert!(!tmp.path().join(".symforge").join("index.bin.tmp").exists());
    }

    // ── Team artifact tests (Program 015 S1a, C-S1A-005) ──────────────────────

    #[test]
    fn team_artifact_export_refuses_non_project_local_or_protected_binding() {
        let index = make_live_index_with_files(vec![("src/lib.rs", b"pub fn indexed() {}")]);
        let available = CapabilityStatus::Available;

        let protected = TempDir::new().unwrap();
        let protected_binding =
            artifact_binding(protected.path(), SourceAccessMode::ExplicitProtected);
        export_artifact(
            &index,
            &protected_binding.canonical_root,
            protected_binding.access_mode,
            &project_local_placement(&protected_binding.canonical_root),
            &available,
        )
        .expect_err("protected bindings must refuse team-artifact export");
        assert_no_team_artifact_mutation(&protected_binding.canonical_root);

        let relocated = TempDir::new().unwrap();
        let relocated_binding = artifact_binding(relocated.path(), SourceAccessMode::NormalProject);
        let global_state = TempDir::new().unwrap();
        let relocated_placement = StatePlacement::UserLocal {
            directory: ProjectStateDir::new(global_state.path().join("project-state")),
            root_id: relocated_binding.root_id.clone(),
            reason: UserLocalPlacementReason::ProjectLocalUnavailable {
                safe_reason: AccessErrorKind::PermissionDenied,
            },
        };
        export_artifact(
            &index,
            &relocated_binding.canonical_root,
            relocated_binding.access_mode,
            &relocated_placement,
            &available,
        )
        .expect_err("non-project-local bindings must refuse team-artifact export");
        assert_no_team_artifact_mutation(&relocated_binding.canonical_root);
        assert!(!global_state.path().join("project-state").exists());

        let read_only = TempDir::new().unwrap();
        let read_only_binding = artifact_binding(read_only.path(), SourceAccessMode::NormalProject);
        export_artifact(
            &index,
            &read_only_binding.canonical_root,
            read_only_binding.access_mode,
            &project_local_placement(&read_only_binding.canonical_root),
            &CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::SourceReadOnly,
            },
        )
        .expect_err("source-read-only capability must refuse before mutation");
        assert_no_team_artifact_mutation(&read_only_binding.canonical_root);

        let tracked = TempDir::new().unwrap();
        let tracked_repo = git2::Repository::init(tracked.path()).expect("init tracked repo");
        std::fs::create_dir_all(tracked.path().join(".symforge")).unwrap();
        std::fs::write(tracked.path().join(".symforge/index.bin.zst"), b"tracked").unwrap();
        let mut tracked_index = tracked_repo.index().unwrap();
        tracked_index
            .add_path(Path::new(".symforge/index.bin.zst"))
            .unwrap();
        tracked_index.write().unwrap();
        let tracked_binding = artifact_binding(tracked.path(), SourceAccessMode::NormalProject);
        let tracked_report = export_artifact(
            &index,
            &tracked_binding.canonical_root,
            tracked_binding.access_mode,
            &project_local_placement(&tracked_binding.canonical_root),
            &available,
        )
        .expect("tracked export");
        assert_eq!(tracked_report.git_visibility.as_str(), "already_tracked");

        let visible = TempDir::new().unwrap();
        git2::Repository::init(visible.path()).expect("init visible repo");
        let visible_binding = artifact_binding(visible.path(), SourceAccessMode::NormalProject);
        let visible_report = export_artifact(
            &index,
            &visible_binding.canonical_root,
            visible_binding.access_mode,
            &project_local_placement(&visible_binding.canonical_root),
            &available,
        )
        .expect("visible export");
        assert_eq!(visible_report.git_visibility.as_str(), "untracked_visible");

        let ignored = TempDir::new().unwrap();
        git2::Repository::init(ignored.path()).expect("init ignored repo");
        std::fs::write(ignored.path().join(".gitignore"), "/.symforge/\n").unwrap();
        let ignored_binding = artifact_binding(ignored.path(), SourceAccessMode::NormalProject);
        let ignored_report = export_artifact(
            &index,
            &ignored_binding.canonical_root,
            ignored_binding.access_mode,
            &project_local_placement(&ignored_binding.canonical_root),
            &available,
        )
        .expect("ignored export");
        assert_eq!(
            ignored_report.git_visibility.as_str(),
            "ignored_force_add_required"
        );

        let unavailable = TempDir::new().unwrap();
        let unavailable_binding =
            artifact_binding(unavailable.path(), SourceAccessMode::NormalProject);
        let unavailable_report = export_artifact(
            &index,
            &unavailable_binding.canonical_root,
            unavailable_binding.access_mode,
            &project_local_placement(&unavailable_binding.canonical_root),
            &available,
        )
        .expect("non-Git export remains available with an honest receipt");
        assert_eq!(
            unavailable_report.git_visibility.as_str(),
            "git_visibility_unavailable"
        );
    }

    #[test]
    fn test_export_artifact_writes_metadata_and_gitattributes_hint() {
        let tmp = TempDir::new().unwrap();
        let index =
            make_live_index_with_files(vec![("a.rs", b"fn a() {}"), ("b.rs", b"fn b() {}")]);

        let report = export_artifact_legacy(&index, tmp.path()).expect("export should succeed");
        assert_eq!(report.files, 2);
        assert!(report.path.exists(), "index.bin.zst should exist");
        assert!(report.metadata_path.exists(), "artifact.json should exist");
        assert_eq!(report.path.file_name().unwrap(), ARTIFACT_FILENAME);

        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&report.metadata_path).unwrap()).unwrap();
        assert_eq!(metadata["content_hash"], report.content_hash);
        assert_eq!(metadata["files"], 2);

        // A-US2-04: .gitattributes carries the merge=ours hint.
        let gitattributes = std::fs::read_to_string(tmp.path().join(".gitattributes")).unwrap();
        assert!(
            gitattributes
                .lines()
                .any(|line| line.trim() == "*.zst merge=ours"),
            "expected *.zst merge=ours hint, got: {gitattributes:?}"
        );

        // Idempotent: exporting again must not duplicate the gitattributes hint.
        export_artifact_legacy(&index, tmp.path()).expect("second export should succeed");
        let gitattributes_again =
            std::fs::read_to_string(tmp.path().join(".gitattributes")).unwrap();
        assert_eq!(
            gitattributes_again.matches("merge=ours").count(),
            1,
            "repeat export must not duplicate the gitattributes hint"
        );
    }

    #[test]
    fn test_artifact_round_trip_is_byte_exact_and_preserves_content_hash() {
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![
            ("src/foo.rs", b"fn foo() { bar(); }"),
            ("src/bar.py", b"def bar():\n    pass\n"),
        ]);

        let (before, raw, compressed) =
            build_compressed_snapshot(&index, tmp.path()).expect("build compressed snapshot");
        let decompressed = decompress_artifact_bytes(&compressed).expect("decompress");
        let after: IndexSnapshot = decode_snapshot(&decompressed).expect("decode postcard");

        // SP-0B caveat (a), adapted: `IndexSnapshot.files` is a `HashMap`, so
        // re-serializing the *deserialized* snapshot is not guaranteed to
        // reproduce the original bytes (HashMap iteration order is not part
        // of its API contract, even for identical logical content). The
        // property that IS deterministic — and is the real "whole-snapshot
        // byte-exact" guarantee this artifact needs — is the zstd round trip
        // itself: decompression must reproduce the exact pre-compression
        // postcard bytes.
        assert_eq!(
            decompressed, raw,
            "zstd decompress must reproduce the pre-compression postcard bytes exactly"
        );

        for (path, before_file) in &before.files {
            let after_file = after
                .files
                .get(path)
                .expect("file present after round trip");
            assert_eq!(after_file.content_hash, before_file.content_hash);
        }
    }

    #[test]
    fn test_load_snapshot_imports_artifact_when_bin_missing() {
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}")]);

        export_artifact_legacy(&index, tmp.path()).expect("export should succeed");
        assert!(
            !tmp.path().join(".symforge").join("index.bin").exists(),
            "only the .zst artifact should exist for this scenario"
        );

        let snapshot = load_snapshot(tmp.path()).expect("load_snapshot should import the artifact");
        let file = snapshot
            .files
            .get("src/main.rs")
            .expect("imported snapshot should contain the file");
        assert_eq!(file.content_hash, crate::hash::digest_hex(b"fn main() {}"));
    }

    #[test]
    fn same_path_repository_replacement_quarantines_foreign_team_artifact() {
        let tmp = TempDir::new().unwrap();
        init_repo_with_root_commit(tmp.path());
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn original() {}")]);
        export_artifact_legacy(&index, tmp.path()).expect("export should succeed");

        std::fs::remove_dir_all(tmp.path().join(".git")).unwrap();
        let replacement = git2::Repository::init(tmp.path()).expect("replacement init");
        let sig = git2::Signature::now("t", "t@x").expect("replacement signature");
        let tree_id = {
            let mut git_index = replacement.index().expect("replacement index");
            git_index.write_tree().expect("replacement tree")
        };
        let tree = replacement.find_tree(tree_id).expect("replacement tree");
        git_test_helpers::commit_head_with_retry(
            &replacement,
            &sig,
            &sig,
            "foreign-root",
            &tree,
            &[],
        );

        assert!(
            load_snapshot(tmp.path()).is_none(),
            "foreign team artifacts must never hydrate a same-path replacement"
        );
        let artifact_path = tmp.path().join(".symforge").join(ARTIFACT_FILENAME);
        assert!(
            !artifact_path.exists(),
            "foreign team artifact must leave the active import path"
        );
        let quarantined: Vec<_> =
            std::fs::read_dir(paths::resolve_artifact_quarantine_dir(tmp.path()))
                .expect("foreign artifact quarantine must exist")
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    entry.path().extension().and_then(|ext| ext.to_str()) == Some("zst")
                })
                .collect();
        assert_eq!(quarantined.len(), 1);
    }

    #[test]
    fn test_load_snapshot_quarantines_corrupt_artifact_and_returns_none() {
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}")]);
        export_artifact_legacy(&index, tmp.path()).expect("export should succeed");

        let artifact_path = tmp.path().join(".symforge").join(ARTIFACT_FILENAME);
        let good = std::fs::read(&artifact_path).unwrap();
        std::fs::write(&artifact_path, &good[..good.len() / 2]).unwrap();

        let result = load_snapshot(tmp.path());
        assert!(
            result.is_none(),
            "corrupt artifact must fall back to a full re-index, not partial-serve"
        );
        assert!(
            !artifact_path.exists(),
            "corrupt artifact should be removed from the active path after quarantine"
        );

        let quarantine_dir = paths::resolve_artifact_quarantine_dir(tmp.path());
        let quarantined: Vec<_> = std::fs::read_dir(&quarantine_dir)
            .expect("quarantine dir should exist")
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|ext| ext.to_str()) == Some("zst"))
            .collect();
        assert_eq!(
            quarantined.len(),
            1,
            "corrupt artifact should be quarantined under .symforge/quarantine/artifacts/"
        );
    }

    #[test]
    fn artifact_checksum_and_prior_format_are_refused_with_valid_sidecar() {
        for prior_format in [false, true] {
            let tmp = TempDir::new().unwrap();
            let index = make_live_index_with_files(vec![("main.rs", b"fn my_func() {}")]);
            let report = export_artifact_legacy(&index, tmp.path()).unwrap();
            let compressed = std::fs::read(&report.path).unwrap();
            let mut raw = decompress_artifact_bytes(&compressed).unwrap();
            if prior_format {
                let mut snapshot = decode_snapshot(&raw).unwrap();
                snapshot.version = 10;
                raw = postcard::to_stdvec(&snapshot).unwrap();
            } else {
                *raw.last_mut().unwrap() ^= 1;
            }
            let corrupt = zstd::encode_all(raw.as_slice(), ARTIFACT_BEST_ZSTD_LEVEL).unwrap();
            std::fs::write(&report.path, &corrupt).unwrap();
            let mut metadata: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&report.metadata_path).unwrap()).unwrap();
            metadata["content_hash"] = crate::hash::digest_hex(&raw).into();
            std::fs::write(
                &report.metadata_path,
                serde_json::to_vec(&metadata).unwrap(),
            )
            .unwrap();

            assert!(load_snapshot(tmp.path()).is_none());
            assert!(!report.path.exists());
            assert!(!tmp.path().join(".symforge").join(INDEX_FILENAME).exists());
            let quarantine = paths::resolve_artifact_quarantine_dir(tmp.path());
            let copies: Vec<_> = std::fs::read_dir(quarantine)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("zst"))
                .collect();
            assert_eq!(copies.len(), 1);
            assert_eq!(std::fs::read(&copies[0]).unwrap(), corrupt);
        }
    }

    #[test]
    fn test_load_snapshot_quarantines_artifact_with_missing_sidecar() {
        // The artifact and its sidecar are written non-atomically
        // (export_artifact: rename the .zst, then a separate std::fs::write of
        // artifact.json). A crash between them — or a partial checkout that
        // picked up the .zst but not the .json — leaves a VALID compressed
        // artifact with NO sidecar. content_hash is then unverifiable, so the
        // import path must quarantine and fall back, not silently trust it.
        let tmp = TempDir::new().unwrap();
        let index = make_live_index_with_files(vec![("src/main.rs", b"fn main() {}")]);
        export_artifact_legacy(&index, tmp.path()).expect("export should succeed");

        let artifact_path = tmp.path().join(".symforge").join(ARTIFACT_FILENAME);
        let metadata_path = tmp
            .path()
            .join(".symforge")
            .join(ARTIFACT_METADATA_FILENAME);
        std::fs::remove_file(&metadata_path).expect("remove sidecar");
        assert!(
            artifact_path.exists(),
            "artifact bytes remain valid — only the sidecar is gone"
        );

        let result = load_snapshot(tmp.path());
        assert!(
            result.is_none(),
            "a valid artifact with a missing sidecar must NOT be silently trusted; \
             content_hash is unverifiable, so import must quarantine and fall back"
        );
        assert!(
            !artifact_path.exists(),
            "unverifiable artifact should be removed from the active path after quarantine"
        );

        let quarantine_dir = paths::resolve_artifact_quarantine_dir(tmp.path());
        let quarantined: Vec<_> = std::fs::read_dir(&quarantine_dir)
            .expect("quarantine dir should exist")
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|ext| ext.to_str()) == Some("zst"))
            .collect();
        assert_eq!(
            quarantined.len(),
            1,
            "missing-sidecar artifact should be quarantined under .symforge/quarantine/artifacts/"
        );

        let quarantine_json: Vec<_> = std::fs::read_dir(&quarantine_dir)
            .expect("quarantine dir should exist")
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect();
        assert_eq!(quarantine_json.len(), 1);
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(quarantine_json[0].path()).unwrap()).unwrap();
        assert_eq!(
            metadata["reason"], "missing-sidecar",
            "quarantine metadata must record the missing-sidecar integrity failure"
        );
    }
    const CALLABLE_PROBE_FIXTURE: &[(&str, &str)] = &[
        (
            "facts-probe/util.ts",
            "export function makeId(p: string): string { return p; }\nexport const label = (v: string) => v.trim();\nexport const handlers = [makeId];\n",
        ),
        (
            "facts-probe/handlers.ts",
            "import { label, makeId } from \"./util\";\nexport function wire(r: (f: unknown) => void) { r(label); r(makeId); }\nconst handlers = [label, makeId];\n",
        ),
        ("facts-probe/pkg/__init__.py", ""),
        (
            "facts-probe/pkg/a.py",
            "def handler():\n    pass\n\n\nclass Thing:\n    pass\n\nhandlers = [handler]\n",
        ),
        (
            "facts-probe/pkg/b.py",
            "from .a import handler, Thing\n\n\ndef run():\n    register(handler)\n    make(Thing)\n\nhandlers = [handler]\n",
        ),
        (
            "facts-probe/w.js",
            "import { makeId } from \"./util\";\nexport function go() { install(makeId); }\nconst handlers = [makeId];\n",
        ),
    ];

    fn write_callable_probe_fixture(root: &Path) {
        for (name, content) in CALLABLE_PROBE_FIXTURE {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
    }

    fn restore_counting_facts(snapshot: IndexSnapshot, root: &Path) -> (LiveIndex, usize) {
        let probe = &crate::live_index::callable_values::FACTS_PROBE_CALLS;
        let before = probe.load(std::sync::atomic::Ordering::SeqCst);
        let restored = snapshot_to_live_index(snapshot, root);
        let calls = probe.load(std::sync::atomic::Ordering::SeqCst) - before;
        (restored, calls)
    }

    #[test]
    fn restore_adopts_persisted_callable_values_and_falls_back_when_absent_or_unfit() {
        let tmp = TempDir::new().unwrap();
        write_callable_probe_fixture(tmp.path());
        let fresh = LiveIndex::load(tmp.path()).unwrap();
        let expected = fresh.read().callable_values.clone();
        assert!(expected.len() >= 4, "fixture yields facts: {expected:?}");
        serialize_index(&fresh.read(), tmp.path()).unwrap();

        let (adopted, calls) =
            restore_counting_facts(load_snapshot(tmp.path()).unwrap(), tmp.path());
        assert_eq!(adopted.callable_values, expected);
        assert_eq!(calls, 0, "restore with the section parses nothing");

        let mut absent = load_snapshot(tmp.path()).unwrap();
        absent.callable_values = None;
        let (rebuilt, calls) = restore_counting_facts(absent, tmp.path());
        assert_eq!(rebuilt.callable_values, expected);
        assert_eq!(
            calls,
            CALLABLE_PROBE_FIXTURE.len(),
            "no section rebuilds by parsing"
        );

        let mut unfit = load_snapshot(tmp.path()).unwrap();
        unfit
            .files
            .get_mut("facts-probe/util.ts")
            .unwrap()
            .parse_status = ParseStatus::PartialParse {
            warning: "damaged".to_string(),
        };
        let (fallback, calls) = restore_counting_facts(unfit, tmp.path());
        assert_eq!(
            calls,
            CALLABLE_PROBE_FIXTURE.len(),
            "an unfit key rebuilds by parsing"
        );
        assert!(!fallback.callable_values.contains_key("facts-probe/util.ts"));
        assert_eq!(
            fallback.callable_values,
            crate::live_index::callable_values::build_callable_values(&fallback.files, None),
            "an unfit key yields the full rebuild, never a partial adopted table"
        );
    }

    #[test]
    fn persisted_callable_values_encode_identically_for_identical_content() {
        let tmp = TempDir::new().unwrap();
        write_callable_probe_fixture(tmp.path());
        let encode = || {
            let index = LiveIndex::load(tmp.path()).unwrap();
            let section = crate::live_index::callable_values::PersistedCallableValues::capture(
                &index.read().callable_values,
            );
            postcard::to_stdvec(&section).unwrap()
        };
        let first = encode();
        assert!(first.len() > 64);
        for _ in 0..4 {
            assert_eq!(encode(), first);
        }
    }

    #[test]
    fn format_12_collection_references_force_a_cold_reparse() {
        let tmp = TempDir::new().unwrap();
        write_callable_probe_fixture(tmp.path());
        let fresh = LiveIndex::load(tmp.path()).unwrap();
        serialize_index(&fresh.read(), tmp.path()).unwrap();
        let mut legacy = load_snapshot(tmp.path()).unwrap();
        legacy.version = 12;
        for file in legacy.files.values_mut() {
            file.references
                .retain(|reference| reference.kind != crate::domain::ReferenceKind::ValueUse);
        }
        legacy.callable_values = Some(
            crate::live_index::callable_values::PersistedCallableValues::capture(&HashMap::new()),
        );
        let bytes = encode_snapshot(&legacy).unwrap();
        let snapshot_path = tmp.path().join(".symforge").join("index.bin");
        std::fs::write(&snapshot_path, &bytes).unwrap();

        assert!(load_snapshot(tmp.path()).is_none(), "format 12 is stale");
        assert_eq!(std::fs::read(&snapshot_path).unwrap(), bytes);
        let rebuilt = LiveIndex::load(tmp.path()).unwrap();
        let fresh = fresh.read();
        let rebuilt = rebuilt.read();
        assert_eq!(rebuilt.callable_values, fresh.callable_values);
        for (path, file) in &fresh.files {
            assert_eq!(rebuilt.files[path].references, file.references, "{path}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verify_refreshes_adopted_callable_values_for_a_file_edited_after_the_snapshot() {
        let tmp = TempDir::new().unwrap();
        write_callable_probe_fixture(tmp.path());
        let fresh = LiveIndex::load(tmp.path()).unwrap();
        serialize_index(&fresh.read(), tmp.path()).unwrap();
        let snapshot = load_snapshot(tmp.path()).unwrap();
        let mtimes = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect::<HashMap<_, _>>();
        let (restored, calls) = restore_counting_facts(snapshot, tmp.path());
        assert_eq!(calls, 0);
        std::fs::write(
            tmp.path().join("facts-probe/util.ts"),
            "export function makeId(p: string): string { return p + \"-x\"; }\nexport function label(v: string) { return v; }\nexport function extra() {}\n",
        )
        .unwrap();
        let shared = crate::live_index::SharedIndexHandle::shared(restored);
        background_verify(
            shared.clone(),
            tmp.path().to_path_buf(),
            mtimes,
            verify_observer(tmp.path()),
        )
        .await;
        let expected = LiveIndex::load(tmp.path())
            .unwrap()
            .read()
            .callable_values
            .clone();
        let guard = shared.read();
        assert_ne!(
            guard.callable_values.get("facts-probe/util.ts"),
            fresh.read().callable_values.get("facts-probe/util.ts"),
            "the edit changed the exporter's facts"
        );
        assert_eq!(guard.callable_values, expected);
    }
    #[test]
    fn restore_falls_back_when_the_facts_were_written_by_another_build() {
        let tmp = TempDir::new().unwrap();
        write_callable_probe_fixture(tmp.path());
        let fresh = LiveIndex::load(tmp.path()).unwrap();
        let expected = fresh.read().callable_values.clone();
        serialize_index(&fresh.read(), tmp.path()).unwrap();

        let mut foreign = load_snapshot(tmp.path()).unwrap();
        let section = foreign.callable_values.take().unwrap();
        foreign.callable_values = Some(section.with_writer("0.0.0+facts0"));
        let (rebuilt, calls) = restore_counting_facts(foreign, tmp.path());
        assert_eq!(
            calls,
            CALLABLE_PROBE_FIXTURE.len(),
            "another writer's facts are parsed again"
        );
        assert_eq!(rebuilt.callable_values, expected);

        let (adopted, calls) =
            restore_counting_facts(load_snapshot(tmp.path()).unwrap(), tmp.path());
        assert_eq!(calls, 0, "this build's own facts are adopted");
        assert_eq!(adopted.callable_values, expected);
    }

    #[test]
    fn persisted_callable_values_bytes_carry_the_writer_stamp() {
        let tmp = TempDir::new().unwrap();
        write_callable_probe_fixture(tmp.path());
        let index = LiveIndex::load(tmp.path()).unwrap();
        let section = crate::live_index::callable_values::PersistedCallableValues::capture(
            &index.read().callable_values,
        );
        let own = postcard::to_stdvec(&section).unwrap();
        let stamp = crate::live_index::callable_values::facts_writer_stamp();
        assert!(stamp.starts_with(env!("CARGO_PKG_VERSION")));
        assert!(
            own.windows(stamp.len())
                .any(|window| window == stamp.as_bytes())
        );
        let other = postcard::to_stdvec(&section.with_writer("0.0.0+facts0")).unwrap();
        assert_ne!(own, other);
    }

    #[test]
    fn a_current_snapshot_without_the_facts_field_is_refused_softly() {
        let tmp = TempDir::new().unwrap();
        write_callable_probe_fixture(tmp.path());
        let fresh = LiveIndex::load(tmp.path()).unwrap();
        serialize_index(&fresh.read(), tmp.path()).unwrap();
        let mut snapshot = load_snapshot(tmp.path()).unwrap();
        snapshot.callable_values = None;
        let mut payload = postcard::to_stdvec(&snapshot).unwrap();
        assert_eq!(
            payload.pop(),
            Some(0),
            "the absent section is one trailing None tag"
        );
        let checksum = crate::hash::digest(&payload);
        payload.extend_from_slice(&checksum);
        let snapshot_path = tmp.path().join(".symforge").join("index.bin");
        std::fs::write(&snapshot_path, &payload).unwrap();

        assert!(
            load_snapshot(tmp.path()).is_none(),
            "the older layout never restores"
        );
        let reloaded = LiveIndex::load(tmp.path()).unwrap();
        assert_eq!(
            reloaded.read().callable_values,
            fresh.read().callable_values,
            "a fresh parse replaces it"
        );
    }
}

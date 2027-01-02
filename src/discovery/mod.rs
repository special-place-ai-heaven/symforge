use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

pub(crate) mod os_response;

fn check_scout_cancelled(cancel: Option<&AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        anyhow::bail!("embedded reload cancelled during scout");
    }
    Ok(())
}

#[cfg(feature = "__test-internals")]
struct ScoutGateState {
    pause_after_files: usize,
    seen: std::sync::atomic::AtomicUsize,
    blocked: std::sync::Mutex<bool>,
    reached: std::sync::Condvar,
    released: AtomicBool,
}

#[cfg(feature = "__test-internals")]
static SCOUT_GATES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<ScoutGateState>>>,
> = std::sync::OnceLock::new();

/// Root-scoped hold in the scout walk so close-during-scout tests can park
/// part-way through the walk without a sleep.
#[cfg(feature = "__test-internals")]
pub struct ScoutGateForTest {
    root: PathBuf,
    state: std::sync::Arc<ScoutGateState>,
}

#[cfg(feature = "__test-internals")]
pub fn hold_scout_after_files_for_test(root: &Path, pause_after_files: usize) -> ScoutGateForTest {
    assert!(
        pause_after_files > 0,
        "scout gate needs a positive file count"
    );
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let state = std::sync::Arc::new(ScoutGateState {
        pause_after_files,
        seen: std::sync::atomic::AtomicUsize::new(0),
        blocked: std::sync::Mutex::new(false),
        reached: std::sync::Condvar::new(),
        released: AtomicBool::new(false),
    });
    let gates = SCOUT_GATES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let previous = gates
        .lock()
        .expect("scout gate registry")
        .insert(root.clone(), std::sync::Arc::clone(&state));
    assert!(previous.is_none(), "a root can hold only one scout gate");
    ScoutGateForTest { root, state }
}

#[cfg(feature = "__test-internals")]
impl ScoutGateForTest {
    pub fn wait_until_blocked(&self, timeout: std::time::Duration) -> bool {
        let blocked = self.state.blocked.lock().expect("scout gate state");
        let (blocked, _) = self
            .state
            .reached
            .wait_timeout_while(blocked, timeout, |blocked| !*blocked)
            .expect("scout gate state");
        *blocked
    }

    pub fn files_seen(&self) -> usize {
        self.state.seen.load(Ordering::Acquire)
    }

    pub fn release(&self) {
        self.state.released.store(true, Ordering::Release);
        self.state.reached.notify_all();
    }
}

#[cfg(feature = "__test-internals")]
impl Drop for ScoutGateForTest {
    fn drop(&mut self) {
        self.release();
        let gates =
            SCOUT_GATES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        let mut gates = gates.lock().expect("scout gate registry");
        if gates
            .get(&self.root)
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, &self.state))
        {
            gates.remove(&self.root);
        }
    }
}

#[cfg(feature = "__test-internals")]
fn pause_scout_after_files_for_test(root: &Path, cancel: Option<&AtomicBool>) {
    let Some(state) = SCOUT_GATES
        .get()
        .and_then(|gates| gates.lock().ok()?.get(root).cloned())
    else {
        return;
    };
    if state.seen.fetch_add(1, Ordering::AcqRel) + 1 != state.pause_after_files {
        return;
    }
    let mut blocked = state.blocked.lock().expect("scout gate state");
    *blocked = true;
    state.reached.notify_all();
    while !state.released.load(Ordering::Acquire)
        && !cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
    {
        let (next, _) = state
            .reached
            .wait_timeout(blocked, std::time::Duration::from_millis(5))
            .expect("scout gate state");
        blocked = next;
    }
}

#[cfg(not(feature = "__test-internals"))]
fn pause_scout_after_files_for_test(_root: &Path, _cancel: Option<&AtomicBool>) {}

/// How a path forced by [`force_unreadable_for_test`] or
/// [`force_unstable_read_for_test`] fails.
#[cfg(feature = "__test-internals")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForcedAccess {
    /// Every probe and read of the file, or of anything under the
    /// directory, fails as permission denied.
    Unreadable,
    /// The directory cannot be listed: the walk records it as unreadable
    /// and yields nothing under it.
    UnreadableDirectory,
    /// Every stable read of the file sees it change between its passes.
    UnstableRead,
}

#[cfg(feature = "__test-internals")]
static FORCED_ACCESS: std::sync::Mutex<Vec<(PathBuf, ForcedAccess)>> =
    std::sync::Mutex::new(Vec::new());

/// Fails every probe and read of `path` (a file or a directory) in this
/// process until the guard drops, as the platform does for a file another
/// process holds exclusively or a mode-000 path: for a test that must build
/// that state where the platform reads through it (unix as root).
#[cfg(feature = "__test-internals")]
pub fn force_unreadable_for_test(path: &Path) -> ForcedAccessForTest {
    if path.is_dir() {
        ForcedAccessForTest::install(path, ForcedAccess::UnreadableDirectory)
    } else {
        ForcedAccessForTest::install(path, ForcedAccess::Unreadable)
    }
}

/// Makes every stable read of the file at `path` see it change while it is
/// read, until the guard drops.
#[cfg(feature = "__test-internals")]
pub fn force_unstable_read_for_test(path: &Path) -> ForcedAccessForTest {
    ForcedAccessForTest::install(path, ForcedAccess::UnstableRead)
}

#[cfg(feature = "__test-internals")]
pub struct ForcedAccessForTest {
    path: PathBuf,
}

#[cfg(feature = "__test-internals")]
impl ForcedAccessForTest {
    fn install(path: &Path, access: ForcedAccess) -> Self {
        let path = std::fs::canonicalize(path).expect("a forced path exists");
        let mut forced = FORCED_ACCESS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            forced.iter().all(|(held, _)| held != &path),
            "a path is forced at most once"
        );
        forced.push((path.clone(), access));
        Self { path }
    }
}

#[cfg(feature = "__test-internals")]
impl Drop for ForcedAccessForTest {
    fn drop(&mut self) {
        FORCED_ACCESS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(held, _)| held != &self.path);
    }
}

/// The forced failure that applies to `path`, and whether `path` is the
/// forced path itself rather than something under a forced directory.
#[cfg(feature = "__test-internals")]
pub(crate) fn forced_access(path: &Path) -> Option<(ForcedAccess, bool)> {
    let forced = FORCED_ACCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if forced.is_empty() {
        return None;
    }
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    forced.iter().find_map(|(held, access)| {
        if *held == path {
            Some((*access, true))
        } else if *access == ForcedAccess::UnreadableDirectory && path.starts_with(held) {
            Some((ForcedAccess::Unreadable, false))
        } else {
            None
        }
    })
}

use crate::domain::{
    AccessErrorKind, AccessStage, CatalogPath, CoverageStatus, FileClassification, FileStamp,
    FreshnessReason, HardSkipReason, IndexTargets, LanguageId, ManifestResourceUsage,
    MetadataOnlyReason, ProjectId, RootBinding, RootCandidateSource, RootClass, RootRefusalReason,
    RootRequestMode, RootResolution, ScoutDecision, ScoutIssue, ScoutIssueKind, ScoutedEntry,
    SourceAccessMode, StateFailure, StateLocationKind, StatePlacement, UnboundReason,
    UserLocalPlacementReason,
};

/// A file found during directory traversal that has a recognized language extension.
#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    /// Relative path from the root, using forward slashes (e.g., "src/lib.rs").
    pub relative_path: String,
    /// Absolute path on disk.
    pub absolute_path: PathBuf,
    /// Language inferred from the file extension.
    pub language: LanguageId,
    /// Deterministic semantic-lane classification captured at discovery time.
    pub classification: FileClassification,
}

/// A file found during a full-filesystem walk (all files, not just known-language ones).
///
/// Used by the admission gate to classify every file — including those with unknown or
/// denylisted extensions — before deciding whether to parse them.
#[derive(Debug, Clone)]
pub struct DiscoveredEntry {
    /// Relative path from the root, using forward slashes.
    pub relative_path: String,
    /// Lossless repository-relative native path used by the metadata-first scout.
    pub relative_os_path: PathBuf,
    /// Absolute path on disk.
    pub absolute_path: PathBuf,
    /// File size in bytes from the walk metadata (no extra stat syscall).
    pub file_size: u64,
    /// Language inferred from the extension, if recognized.
    pub language: Option<LanguageId>,
    /// Semantic-lane classification (test/vendor/generated/config flags).
    pub classification: FileClassification,
}

/// Immutable metadata-first observation consumed by later content execution.
#[derive(Debug, Clone)]
pub struct ScoutPlan {
    pub coverage: CoverageStatus,
    pub entries: Vec<ScoutedEntry>,
    pub issues: Vec<ScoutIssue>,
    pub usage: ManifestResourceUsage,
}

/// Recompute canonical ordering, coverage, and resource accounting after a
/// generation-fenced incremental manifest mutation.
pub(crate) fn observation_degrades_coverage(plan: &ScoutPlan) -> bool {
    !plan.issues.is_empty()
        || plan
            .entries
            .iter()
            .any(|entry| matches!(entry.decision, ScoutDecision::Unavailable { .. }))
}

pub(crate) fn refresh_scout_plan(plan: &mut ScoutPlan) -> Result<()> {
    plan.entries.sort_by_cached_key(|entry| {
        scout_order_key(
            entry.path.normalized_utf8.as_deref(),
            Some(entry.path.public_id.as_str()),
        )
    });
    plan.issues.sort_by_cached_key(|issue| {
        scout_order_key(issue.safe_path.as_deref(), issue.path_id.as_deref())
    });

    let limits = DiscoveryLimits::from_env();
    let mut catalog_metadata_bytes = 2u64;
    for issue in &plan.issues {
        catalog_metadata_bytes = account_catalog_metadata_record(
            catalog_metadata_bytes,
            &("issue", issue),
            limits.max_catalog_metadata_bytes,
        )?;
    }
    let mut admitted_content_bytes = 0u64;
    for entry in &plan.entries {
        catalog_metadata_bytes = account_catalog_metadata_record(
            catalog_metadata_bytes,
            &(
                "entry",
                &entry.path,
                entry.stamp.size,
                &entry.language,
                entry.classification,
                &entry.decision,
            ),
            limits.max_catalog_metadata_bytes,
        )?;
        if matches!(entry.decision, ScoutDecision::Ingest { .. }) {
            admitted_content_bytes = admitted_content_bytes.saturating_add(entry.stamp.size);
        }
    }

    plan.coverage = if observation_degrades_coverage(plan) {
        CoverageStatus::Degraded
    } else {
        CoverageStatus::Complete
    };
    plan.usage = ManifestResourceUsage {
        catalog_entries: plan.entries.len() as u64,
        catalog_metadata_bytes,
        admitted_content_bytes,
    };
    Ok(())
}

/// A candidate scout refused before a manifest exists because a catalog budget
/// was exhausted. This is operational freshness state, never a manifest issue.
#[derive(Debug)]
pub struct ScoutCapacityError {
    reason: FreshnessReason,
    safe_message: String,
}

impl ScoutCapacityError {
    fn new(reason: FreshnessReason, safe_message: String) -> Self {
        Self {
            reason,
            safe_message,
        }
    }

    pub fn reason(&self) -> FreshnessReason {
        self.reason
    }
}

impl std::fmt::Display for ScoutCapacityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.safe_message)
    }
}

impl std::error::Error for ScoutCapacityError {}

/// Canonical repository-relative subtrees that are outside source scope.
///
/// The name-based `.git` / `.symforge` exclusions are universal. This policy
/// carries resolved state directories whose names are not universal (for
/// example, a user-local state root configured beneath the repository). Keeping
/// the policy repository-relative lets watcher paths be rejected before any
/// metadata or content I/O.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceExclusions {
    relative_subtrees: Vec<PathBuf>,
}

impl SourceExclusions {
    pub(crate) fn for_state_placement(root: &Path, placement: &StatePlacement) -> Self {
        let directory = match placement {
            StatePlacement::ProjectLocal { directory }
            | StatePlacement::UserLocal { directory, .. } => directory.as_path(),
            StatePlacement::MemoryOnly { .. } => return Self::default(),
        };

        let canonical_root = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let canonical_directory =
            dunce::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
        let relative = canonical_directory
            .strip_prefix(&canonical_root)
            .or_else(|_| directory.strip_prefix(root));
        let Ok(relative) = relative else {
            return Self::default();
        };

        let mut relative_subtrees = vec![relative.to_path_buf()];
        relative_subtrees.sort();
        relative_subtrees.dedup();
        Self { relative_subtrees }
    }

    pub(crate) fn excludes_relative(&self, relative_path: &Path) -> bool {
        self.relative_subtrees
            .iter()
            .any(|subtree| relative_path.starts_with(subtree))
    }
}

/// Environment variable overriding the maximum number of files a single
/// discovery pass will accept before refusing to index the tree.
const MAX_INDEX_FILES_ENV: &str = "SYMFORGE_MAX_INDEX_FILES";
/// Environment variable overriding the maximum cumulative byte size a single
/// discovery pass will admit as file payload before refusing to index the tree.
const MAX_INDEX_BYTES_ENV: &str = "SYMFORGE_MAX_INDEX_BYTES";
/// Environment variable overriding the maximum canonical public catalog metadata
/// bytes a single scout candidate may retain.
const MAX_CATALOG_METADATA_BYTES_ENV: &str = "SYMFORGE_MAX_CATALOG_METADATA_BYTES";

/// Default file-count ceiling. Generous enough for very large real monorepos
/// (this repo is ~230 files; 50k+ file monorepos are common), while still well
/// below the point where building the in-memory index maps/strings would
/// exhaust memory or trip `String join would overflow memory bounds`.
const DEFAULT_MAX_INDEX_FILES: u64 = 200_000;
/// Default cumulative-bytes ceiling: 16 GiB of accepted file content. A tree
/// whose discoverable files exceed this is almost certainly a generated-file
/// bomb, a mounted volume, or an accidental scratch root, not a project.
const DEFAULT_MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Default canonical catalog-metadata ceiling: 512 MiB. This remains independent
/// from both file count and admitted payload bytes.
const DEFAULT_MAX_CATALOG_METADATA_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum exact UTF-8 spelling retained in a persisted catalog descriptor.
/// Longer native paths remain addressable transiently but are published only by
/// their bounded opaque ID.
const MAX_CATALOG_SAFE_PATH_BYTES: usize = 64 * 1024;

/// Resource ceilings applied DURING the filesystem walk, before any in-memory
/// index build commits to the discovered set. Bounding the streaming walk (not
/// the post-collection `Vec`) is what keeps a huge but non-sensitive tree from
/// OOM-ing or panicking the reload: we stop and return a graceful error the
/// moment either ceiling is crossed, instead of collecting megabytes of paths
/// and then letting `LiveIndex::load` blow the memory bound.
#[derive(Debug, Clone, Copy)]
pub struct DiscoveryLimits {
    /// Maximum number of files accepted before refusing the tree.
    pub max_files: u64,
    /// Maximum cumulative bytes of accepted files before refusing the tree.
    pub max_bytes: u64,
    /// Maximum canonical encoded bytes of public catalog metadata.
    pub max_catalog_metadata_bytes: u64,
}

impl DiscoveryLimits {
    /// Resolve limits from the environment, falling back to the generous
    /// defaults. A non-parseable or empty override is ignored (the default is
    /// used) so a typo can never silently *lower* the ceiling to zero and brick
    /// indexing — only an explicit, well-formed value takes effect.
    pub fn from_env() -> Self {
        let max_files = parse_positive_env(MAX_INDEX_FILES_ENV).unwrap_or(DEFAULT_MAX_INDEX_FILES);
        let max_bytes = parse_positive_env(MAX_INDEX_BYTES_ENV).unwrap_or(DEFAULT_MAX_INDEX_BYTES);
        let max_catalog_metadata_bytes = parse_positive_env(MAX_CATALOG_METADATA_BYTES_ENV)
            .unwrap_or(DEFAULT_MAX_CATALOG_METADATA_BYTES);
        Self {
            max_files,
            max_bytes,
            max_catalog_metadata_bytes,
        }
    }
}

impl Default for DiscoveryLimits {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_INDEX_FILES,
            max_bytes: DEFAULT_MAX_INDEX_BYTES,
            max_catalog_metadata_bytes: DEFAULT_MAX_CATALOG_METADATA_BYTES,
        }
    }
}

/// Parse a strictly-positive `u64` from the named env var, or `None` if the var
/// is unset, empty, non-numeric, or zero. Zero is rejected so an override can
/// never disable indexing entirely; callers fall back to the default instead.
fn parse_positive_env(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|&value| value > 0)
}

/// Environment variable Cargo honors to relocate the build directory. When set
/// to a path whose final component is a direct child of the repo root, that
/// child is a build dir and must be skipped regardless of `.gitignore`.
const CARGO_TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";

/// Returns `true` when `name` is a Cargo build-directory name: exactly `target`
/// or `target-<suffix>` where `<suffix>` is one or more ASCII alphanumerics or
/// underscores (e.g. `target`, `target-wsl`, `target-x86_64`). This matches the
/// regex `^target(-[A-Za-z0-9_]+)?$` without a per-call regex compile.
///
/// Used to hard-skip build dirs at the REPO ROOT independently of each user's
/// `.gitignore`. `/target` is conventionally gitignored, but a `CARGO_TARGET_DIR`
/// variant like `target-wsl` (common on dual Windows/WSL machines) usually is
/// not, so it would otherwise be indexed as source.
fn is_cargo_build_dir_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("target") else {
        return false;
    };
    match rest.strip_prefix('-') {
        // Bare `target`.
        None if rest.is_empty() => true,
        // `target` followed by something other than `-<suffix>` (e.g. `targets`,
        // `target_dir`) is NOT a build dir.
        None => false,
        // `target-<suffix>`: suffix must be non-empty and [A-Za-z0-9_]+.
        Some(suffix) => {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }
    }
}

/// The repo-root child directory name designated by `CARGO_TARGET_DIR`, if that
/// env var is set AND resolves to a direct child of `root`. Returns `None` when
/// the var is unset, empty, or points somewhere that is not a single-segment
/// child of the root (an absolute path outside the tree never produces
/// discoverable entries, so it needs no skip entry here).
///
/// Comparison is done on canonicalized paths so a relative or symlinked
/// `CARGO_TARGET_DIR` still matches the root child the walk actually traverses.
fn cargo_target_dir_root_child(root: &Path) -> Option<String> {
    let raw = std::env::var_os(CARGO_TARGET_DIR_ENV)?;
    if raw.is_empty() {
        return None;
    }
    let target = PathBuf::from(&raw);
    // Resolve against the root for relative values (Cargo interprets a relative
    // CARGO_TARGET_DIR against the working directory; for discovery we only care
    // about the case where it lands directly under the indexed root).
    let target_abs = if target.is_absolute() {
        target
    } else {
        root.join(&target)
    };
    let canon_target = std::fs::canonicalize(&target_abs).unwrap_or(target_abs);
    let parent = canon_target.parent()?;
    if parent != root {
        return None;
    }
    canon_target
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_string())
}

/// Returns `true` when `relative_path` (forward-slash normalized, relative to the
/// repo root) lives under a repo-root-level Cargo build directory and must be
/// skipped. Only the FIRST path component is inspected, so a legitimately-named
/// nested source dir such as `src/target/mod.rs` is never over-skipped — only a
/// `target*` (or `CARGO_TARGET_DIR`) directory that is a direct child of the root.
pub(crate) fn is_under_repo_root_build_dir(
    relative_path: &str,
    target_dir_child: Option<&str>,
) -> bool {
    let Some(first) = relative_path.split('/').next() else {
        return false;
    };
    // A path with no separator is a root-level FILE, not a build dir; only treat
    // it as build output when it is the first segment of a deeper path.
    if first == relative_path {
        return false;
    }
    if is_cargo_build_dir_name(first) {
        return true;
    }
    matches!(target_dir_child, Some(child) if child == first)
}

/// Whether the cold walk skips `relative_path` as build output under a
/// repo-root build directory (`target`, `target-*`, `CARGO_TARGET_DIR`),
/// whether or not it is gitignored. Shared with the watcher so a live event
/// never indexes what the walk would not. The walk rescues git-tracked files
/// there; applying that rescue is the caller's part.
pub(crate) fn path_is_root_build_output(root: &Path, relative_path: &str) -> bool {
    is_under_repo_root_build_dir(relative_path, cargo_target_dir_root_child(root).as_deref())
}

/// VCS/runtime internals are outside source scope even when ignore rules
/// explicitly re-include them. Other repository-owned hidden paths remain
/// discoverable and flow through normal ignore/admission policy.
///
/// The curation engine's transient files (`.symforge-curation-*`: the root
/// durability probe, policy and recovery temps) are runtime internals too.
/// They appear in the repository root mid-apply; observing one republished
/// the source and staled the very review that apply was guarding on.
pub(crate) fn path_is_hard_scope_excluded(relative_path: &Path) -> bool {
    relative_path.components().any(|component| {
        let std::path::Component::Normal(name) = component else {
            return false;
        };
        name.to_str().is_some_and(|name| {
            let name = crate::paths::fold_case(name);
            matches!(name.as_str(), ".git" | ".symforge") || name.starts_with(".symforge-curation-")
        })
    })
}

/// Why [`resolve_repo_path`] refused a caller-supplied spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathRefusal {
    /// The spelling escapes the root lexically, or its resolved target lies
    /// outside the canonical root, which is how a committed symlink escapes.
    OutsideRoot,
    /// Something exists at the spelling but could not be resolved, such as a
    /// dangling link. The check is never skipped, so this is a refusal.
    Unresolvable(String),
    /// A Windows alias component: a `:` stream suffix, or a trailing dot or
    /// space. Such a name never denotes a distinct file there.
    #[cfg_attr(not(windows), allow(dead_code))]
    WindowsAlias,
    /// Another spelling of an in-repository file: a symlink, letter case or an
    /// 8.3 short name. Carries the on-disk spelling to retry with, or `None`
    /// when that name is hard-scope excluded and must not be suggested.
    SpellingDiffers(Option<String>),
}

/// Resolve a caller-supplied `relative_path` beneath `root`, refusing any
/// spelling that opens a file under a name other than its own.
///
/// Returns `Ok(None)` only when nothing exists at that spelling, and
/// `Ok(Some(canonical))` only when the path the filesystem resolves is,
/// component for component, exactly the caller's spelling. Any other spelling
/// would publish the file under a second key while the credential, gitignore
/// and scope rules judged the alias rather than the file.
///
/// These checks are lexical and run before any filesystem call, so their
/// answer does not depend on whether the file exists:
///
/// * a root or drive prefix or `..` is outside the root;
/// * an absolute path is outside the root unless it lies beneath it, in which
///   case it is refused with its relative spelling to retry with;
/// * an empty or `.` segment or a trailing separator names the same file as the
///   clean spelling, so it is refused with the clean spelling to retry with;
/// * on Windows, an alias component is refused. On Unix such names are
///   ordinary, distinct files and stay legal.
pub(crate) fn resolve_repo_path(
    root: &Path,
    relative_path: &str,
) -> std::result::Result<Option<PathBuf>, PathRefusal> {
    use std::path::Component;

    let requested = Path::new(relative_path);
    if requested.is_absolute() {
        return Err(absolute_beneath_root(root, requested)
            .map_or(PathRefusal::OutsideRoot, refuse_as_spelling_of));
    }
    if requested.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(PathRefusal::OutsideRoot);
    }
    #[cfg(windows)]
    refuse_windows_alias_components(requested)?;

    // `Path::components` drops repeated separators and interior `.`, so the
    // on-disk comparison below cannot see them; compare the raw text instead.
    let clean = clean_spelling(requested);
    let spelled = if cfg!(windows) {
        relative_path.replace('\\', "/")
    } else {
        relative_path.to_string()
    };
    if !clean.is_empty() && spelled != clean {
        return Err(refuse_as_spelling_of(clean));
    }

    // Resolve through the non-verbatim root: a `\\?\` root switches off the
    // Win32 name normalization that turns an alias into the real file, so it
    // would hide an alias that any non-verbatim reader would still open.
    let joined = dunce::simplified(root).join(requested);
    match std::fs::symlink_metadata(&joined) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(PathRefusal::Unresolvable(format!(
                "cannot resolve path '{relative_path}': {error}"
            )));
        }
        Ok(_) => {}
    }
    let canon_root = root
        .canonicalize()
        .map_err(|error| PathRefusal::Unresolvable(format!("cannot resolve repo root: {error}")))?;
    let canon_path = joined.canonicalize().map_err(|error| {
        PathRefusal::Unresolvable(format!("cannot resolve path '{relative_path}': {error}"))
    })?;
    let Ok(canonical) = canon_path.strip_prefix(&canon_root) else {
        return Err(PathRefusal::OutsideRoot);
    };
    let spelled = requested
        .components()
        .filter(|component| !matches!(component, Component::CurDir));
    if canonical.components().eq(spelled) {
        // glibc's realpath returns the caller's spelling on a case-insensitive
        // mount (WSL DrvFs, CIFS, vfat, exFAT, ntfs3, ext4/f2fs casefold), so
        // the comparison above cannot see a case alias there; the directory
        // listing can. Windows and macOS canonicalize to the on-disk name.
        #[cfg(not(any(windows, target_os = "macos")))]
        match listed_spelling(&canon_root, canonical) {
            Some(listed) if listed == canonical => {}
            Some(listed) => {
                return Err(refuse_as_spelling_of(listed.to_string_lossy().into_owned()));
            }
            None => return Err(PathRefusal::SpellingDiffers(None)),
        }
        return Ok(Some(canon_path));
    }

    Err(refuse_as_spelling_of(crate::paths::normalized_path_text(
        &canonical.to_string_lossy(),
        cfg!(windows),
    )))
}

/// The name each component of `relative` is listed under in its parent
/// directory beneath `root`: the exact name when it is listed, otherwise the
/// listed name it case-folds to. `None` when a component is listed under
/// neither or a directory cannot be read.
// ponytail: one directory listing per component, linear in each directory's
// size; only caller-path lanes pay it. Upgrade: an fd-relative name lookup.
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn listed_spelling(root: &Path, relative: &Path) -> Option<PathBuf> {
    let mut parent = root.to_path_buf();
    let mut listed = PathBuf::new();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            continue;
        };
        let folded = crate::paths::fold_case(&name.to_string_lossy());
        let mut fold_match = None;
        let mut exact = false;
        for entry in std::fs::read_dir(&parent).ok()?.flatten() {
            let entry_name = entry.file_name();
            if entry_name == name {
                exact = true;
                break;
            }
            if fold_match.is_none()
                && crate::paths::fold_case(&entry_name.to_string_lossy()) == folded
            {
                fold_match = Some(entry_name);
            }
        }
        let name = if exact {
            name.to_os_string()
        } else {
            fold_match?
        };
        parent.push(&name);
        listed.push(&name);
    }
    Some(listed)
}

/// The refusal for a spelling whose own name is `name`: a credential path gets
/// that path's refusal, a hard-scope-excluded name is never suggested, and any
/// other name is offered as the spelling to retry with.
fn refuse_as_spelling_of(name: String) -> PathRefusal {
    if path_is_hard_scope_excluded(Path::new(&name)) {
        PathRefusal::SpellingDiffers(None)
    } else {
        PathRefusal::SpellingDiffers(Some(name))
    }
}

/// The normal components of `path`, joined with `/`.
fn clean_spelling(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => Some(name.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The relative spelling of an absolute `requested` path that lies beneath
/// `root`, judged lexically first and then on the resolved paths.
fn absolute_beneath_root(root: &Path, requested: &Path) -> Option<String> {
    let relative = dunce::simplified(requested)
        .strip_prefix(dunce::simplified(root))
        .ok()
        .map(Path::to_path_buf)
        .or_else(|| {
            let canon_root = root.canonicalize().ok()?;
            let canon_path = requested.canonicalize().ok()?;
            canon_path
                .strip_prefix(&canon_root)
                .ok()
                .map(Path::to_path_buf)
        })?;
    let escapes = relative
        .components()
        .any(|component| !matches!(component, std::path::Component::Normal(_)));
    let clean = clean_spelling(&relative);
    (!escapes && !clean.is_empty()).then_some(clean)
}

#[cfg(windows)]
fn refuse_windows_alias_components(requested: &Path) -> std::result::Result<(), PathRefusal> {
    let is_alias = requested.components().any(|component| {
        let std::path::Component::Normal(name) = component else {
            return false;
        };
        let name = name.to_string_lossy();
        name.contains(':') || name.ends_with('.') || name.ends_with(' ')
    });
    if is_alias {
        Err(PathRefusal::WindowsAlias)
    } else {
        Ok(())
    }
}

fn repository_walk(
    root: &Path,
    exclusions: &SourceExclusions,
) -> impl Iterator<Item = Result<ignore::DirEntry, ignore::Error>> {
    let filter_root = root.to_path_buf();
    let exclusions = exclusions.clone();
    let rules = RepositoryIgnore::new(root).map(parking_lot::Mutex::new);
    let errors = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let filter_errors = std::sync::Arc::clone(&errors);
    let mut builder = ignore::WalkBuilder::new(root);
    // One hierarchy owns membership and its loading errors. The walk must not
    // prune a directory using uncorrected nested administrative excludes first.
    builder.standard_filters(false).filter_entry(move |entry| {
        entry
            .path()
            .strip_prefix(&filter_root)
            .is_ok_and(|relative| {
                !path_is_hard_scope_excluded(relative)
                    && !exclusions.excludes_relative(relative)
                    && !rules.as_ref().is_some_and(|rules| {
                        let (matched, error) = rules.lock().matched(
                            relative,
                            entry.file_type().is_some_and(|kind| kind.is_dir()),
                        );
                        if let Some(error) = error {
                            record_ignore_issue(&mut filter_errors.lock(), error);
                        }
                        matched
                    })
            })
    });
    builder
        .build()
        .chain(std::iter::from_fn(move || errors.lock().pop().map(Err)))
}

fn record_ignore_issue(errors: &mut Vec<ignore::Error>, error: ignore::Error) {
    const MAX_IGNORE_ISSUES: usize = 32;
    if errors.len() >= MAX_IGNORE_ISSUES {
        return;
    }
    if let ignore::Error::Partial(parts) = error {
        for part in parts {
            record_ignore_issue(errors, part);
        }
        return;
    }
    let path = ignore_error_path(&error);
    if errors
        .iter()
        .any(|existing| ignore_error_path(existing) == path)
    {
        return;
    }
    let bounded = ignore::Error::Io(std::io::Error::new(
        error
            .io_error()
            .map_or(std::io::ErrorKind::InvalidData, std::io::Error::kind),
        "ignore-rule input could not be fully loaded",
    ));
    errors.push(match path {
        Some(path) => ignore::Error::WithPath {
            path: path.to_path_buf(),
            err: Box::new(bounded),
        },
        None => bounded,
    });
}

/// The native hierarchy preserves `.ignore` precedence and nested Git boundaries.
pub(crate) struct RepositoryIgnore {
    root: RepositoryMatcher,
    nested: std::collections::HashMap<PathBuf, std::sync::Arc<[PathBuf]>>,
    nested_matchers: std::collections::HashMap<PathBuf, Option<RepositoryMatcher>>,
}

struct RepositoryMatcher {
    root: PathBuf,
    ancestors: std::sync::Arc<IgnoreContext>,
    directories: std::collections::HashMap<PathBuf, std::sync::Arc<IgnoreContext>>,
    parents: std::collections::HashMap<PathBuf, bool>,
    global_source: Option<PathBuf>,
    errors: Vec<ignore::Error>,
}

impl RepositoryMatcher {
    fn new(root: &Path) -> Option<Self> {
        let ancestors = IgnoreContext::ancestors(root).ok()?;
        let global_source = ancestors
            .global_source
            .as_ref()
            .as_ref()
            .map(|(path, _)| path.clone());
        let mut matcher = Self {
            root: root.to_path_buf(),
            ancestors,
            directories: Default::default(),
            parents: Default::default(),
            global_source,
            errors: Vec::new(),
        };
        let mut context = matcher.context(Path::new(""));
        let mut saw_git = false;
        for directory in root.ancestors() {
            let Some(current) = context else { break };
            matcher.record_context_issues(directory, &current, !saw_git);
            saw_git |= current.has_git;
            context = current.parent.clone();
        }
        Some(matcher)
    }

    fn record_issue(&mut self, path: PathBuf) {
        record_ignore_issue(
            &mut self.errors,
            ignore::Error::WithPath {
                path,
                err: Box::new(ignore::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "ignore-rule input could not be fully loaded",
                ))),
            },
        );
    }

    fn record_context_issues(
        &mut self,
        directory: &Path,
        context: &IgnoreContext,
        git_applicable: bool,
    ) {
        let git_applicable = git_applicable
            && std::iter::successors(Some(context), |context| context.parent.as_deref())
                .any(|context| context.has_git);
        if !context.ignore_complete {
            self.record_issue(directory.join(".ignore"));
        }
        if git_applicable && !context.gitignore_complete {
            self.record_issue(directory.join(".gitignore"));
        }
        if git_applicable && !context.exclude_complete {
            self.record_issue(repository_common_dir(directory).map_or_else(
                || directory.join(".git"),
                |common| common.join("info/exclude"),
            ));
        }
        if git_applicable && context.has_git && !context.global_complete {
            if let Some(path) = self.global_source.clone() {
                self.record_issue(path);
            } else {
                record_ignore_issue(
                    &mut self.errors,
                    ignore::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "global ignore configuration could not be loaded",
                    )),
                );
            }
        }
    }

    fn context(&mut self, relative: &Path) -> Option<std::sync::Arc<IgnoreContext>> {
        if let Some(context) = self.directories.get(relative) {
            return Some(context.clone());
        }
        let parent = if relative.as_os_str().is_empty() {
            self.ancestors.clone()
        } else {
            self.context(relative.parent().unwrap_or_else(|| Path::new("")))?
        };
        let directory = if relative.as_os_str().is_empty() {
            self.root.clone()
        } else {
            self.root.join(relative)
        };
        let dotignore =
            read_optional_git_metadata(&directory.join(".ignore"), REPOSITORY_EXCLUDE_MAX_BYTES);
        let gitignore =
            read_optional_git_metadata(&directory.join(".gitignore"), REPOSITORY_EXCLUDE_MAX_BYTES);
        let has_git = !matches!(
            std::fs::symlink_metadata(directory.join(".git")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        );
        let child = match IgnoreContext::child(
            parent,
            &directory,
            dotignore.as_ref().ok().and_then(|text| text.as_deref()),
            gitignore.as_ref().ok().and_then(|text| text.as_deref()),
            has_git,
        ) {
            Ok(child) => IgnoreContext::with_local_rule_completeness(
                child,
                dotignore.is_ok(),
                gitignore.is_ok(),
            ),
            Err(_) => {
                self.record_issue(directory);
                return None;
            }
        };
        self.record_context_issues(&directory, &child, true);
        self.directories
            .insert(relative.to_path_buf(), child.clone());
        Some(child)
    }

    fn matched(&mut self, relative: &Path, is_dir: bool) -> (bool, Option<ignore::Error>) {
        let mut errors = std::mem::take(&mut self.errors);
        if relative.as_os_str().is_empty() {
            return (
                false,
                (!errors.is_empty()).then_some(ignore::Error::Partial(errors)),
            );
        }
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        if self.parents.get(parent) == Some(&true) {
            return (
                true,
                (!errors.is_empty()).then_some(ignore::Error::Partial(errors)),
            );
        }
        if !parent.as_os_str().is_empty() && !self.parents.contains_key(parent) {
            let directories: Vec<_> = parent
                .ancestors()
                .filter(|path| !path.as_os_str().is_empty())
                .collect();
            for directory in directories.into_iter().rev() {
                let ignored = match self.parents.get(directory) {
                    Some(ignored) => *ignored,
                    None => self.match_path(directory, true, &mut errors),
                };
                self.parents.insert(directory.to_path_buf(), ignored);
                if ignored {
                    return (
                        true,
                        (!errors.is_empty()).then_some(ignore::Error::Partial(errors)),
                    );
                }
            }
        }
        let matched = self.match_path(relative, is_dir, &mut errors);
        if is_dir {
            self.parents.insert(relative.to_path_buf(), matched);
        }
        (
            matched,
            (!errors.is_empty()).then_some(ignore::Error::Partial(errors)),
        )
    }

    fn match_path(
        &mut self,
        relative: &Path,
        is_dir: bool,
        errors: &mut Vec<ignore::Error>,
    ) -> bool {
        let context = self.context(relative.parent().unwrap_or_else(|| Path::new("")));
        errors.append(&mut self.errors);
        context.is_some_and(|context| context.is_ignored(&self.root.join(relative), is_dir))
    }
}

pub(crate) struct IndexIgnore {
    pub(crate) noise: Option<ignore::gitignore::Gitignore>,
    pub(crate) admission: parking_lot::Mutex<RepositoryIgnore>,
}

impl RepositoryIgnore {
    fn new(root: &Path) -> Option<Self> {
        Some(Self {
            root: RepositoryMatcher::new(root)?,
            nested: Default::default(),
            nested_matchers: Default::default(),
        })
    }

    pub(crate) fn is_ignored(&mut self, relative: &Path, is_dir: bool) -> bool {
        let (matched, error) = self.matched(relative, is_dir);
        if let Some(error) = error {
            tracing::debug!("failed to load ignore rules: {error}");
        }
        matched
    }

    fn matched(&mut self, relative: &Path, is_dir: bool) -> (bool, Option<ignore::Error>) {
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        let boundaries =
            std::sync::Arc::clone(self.nested.entry(parent.to_path_buf()).or_insert_with(|| {
                let mut boundaries = parent
                    .ancestors()
                    .filter(|ancestor| {
                        !ancestor.as_os_str().is_empty()
                            && self.root.root.join(ancestor).join(".git").exists()
                    })
                    .map(Path::to_path_buf)
                    .collect::<Vec<_>>();
                boundaries.reverse();
                boundaries.into()
            }));
        let mut owner = None;
        let mut errors = Vec::new();
        for boundary in boundaries.iter() {
            let (matched, error) = self.matched_in_repository(owner, boundary, true);
            errors.extend(error);
            if matched {
                return (
                    matched,
                    (!errors.is_empty()).then_some(ignore::Error::Partial(errors)),
                );
            }
            owner = Some(boundary.as_path());
        }
        let (matched, error) = self.matched_in_repository(owner, relative, is_dir);
        errors.extend(error);
        (
            matched,
            (!errors.is_empty()).then_some(ignore::Error::Partial(errors)),
        )
    }

    fn matched_in_repository(
        &mut self,
        boundary: Option<&Path>,
        relative: &Path,
        is_dir: bool,
    ) -> (bool, Option<ignore::Error>) {
        if let Some(boundary) = boundary {
            let matcher = self
                .nested_matchers
                .entry(boundary.to_path_buf())
                .or_insert_with(|| RepositoryMatcher::new(&self.root.root.join(boundary)));
            if let Some(matcher) = matcher {
                return matcher
                    .matched(relative.strip_prefix(boundary).unwrap_or(relative), is_dir);
            }
        }
        self.root.matched(relative, is_dir)
    }
}

pub(crate) fn load_ignore_matcher(root: &Path) -> Option<std::sync::Arc<IndexIgnore>> {
    Some(std::sync::Arc::new(IndexIgnore {
        noise: load_gitignore(root),
        admission: parking_lot::Mutex::new(RepositoryIgnore::new(root)?),
    }))
}

impl IndexIgnore {
    pub(crate) fn refresh(&self, root: &Path) {
        let mut admission = self.admission.lock();
        if admission.root.root == root
            && let Some(current) = RepositoryIgnore::new(root)
        {
            *admission = current;
        }
    }
}

/// One directory's rules retain their original base and their ignore-file class.
#[derive(Clone)]
pub(crate) struct IgnoreContext {
    parent: Option<std::sync::Arc<IgnoreContext>>,
    ignore: ignore::gitignore::Gitignore,
    gitignore: ignore::gitignore::Gitignore,
    exclude: ignore::gitignore::Gitignore,
    global: std::sync::Arc<ignore::gitignore::Gitignore>,
    global_source: std::sync::Arc<Option<(PathBuf, Option<String>)>>,
    ignore_complete: bool,
    gitignore_complete: bool,
    exclude_complete: bool,
    global_complete: bool,
    global_source_complete: bool,
    has_git: bool,
    tracked: Option<std::sync::Arc<TrackedFiles>>,
    /// A Git rule ignores this directory, which is open only for its tracked files.
    below_git_ignored: bool,
    /// The chosen root is indexed whatever the rules above it say about it.
    above_root: bool,
}

impl IgnoreContext {
    pub(crate) fn ancestors(root: &Path) -> Result<std::sync::Arc<Self>> {
        let (global_source, global_source_complete) = match global_excludes_path() {
            Ok(Some(path)) => {
                match read_authorized_git_metadata(&path, REPOSITORY_EXCLUDE_MAX_BYTES) {
                    Ok(contents) => (Some((path, contents)), true),
                    Err(_) => (Some((path, None)), false),
                }
            }
            Ok(None) => (None, true),
            Err(_) => (None, false),
        };
        let (empty, _) = Self::compile(root, None)?;
        let mut context = std::sync::Arc::new(Self {
            parent: None,
            ignore: empty.clone(),
            gitignore: empty.clone(),
            exclude: empty,
            global: std::sync::Arc::new(ignore::gitignore::Gitignore::empty()),
            global_source: std::sync::Arc::new(global_source),
            ignore_complete: true,
            gitignore_complete: true,
            exclude_complete: true,
            global_complete: global_source_complete,
            global_source_complete,
            has_git: false,
            tracked: None,
            below_git_ignored: false,
            above_root: true,
        });
        let ancestors: Vec<_> = root.ancestors().skip(1).collect();
        for directory in ancestors.into_iter().rev() {
            let has_git = match std::fs::symlink_metadata(directory.join(".git")) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => true,
                Ok(_) => true,
            };
            let ignore = Self::read_ancestor_rule(&directory.join(".ignore"));
            let gitignore = Self::read_ancestor_rule(&directory.join(".gitignore"));
            let child = Self::child(
                context,
                directory,
                ignore.as_ref().ok().and_then(|text| text.as_deref()),
                gitignore.as_ref().ok().and_then(|text| text.as_deref()),
                has_git,
            )?;
            let mut child =
                Self::with_local_rule_completeness(child, ignore.is_ok(), gitignore.is_ok());
            std::sync::Arc::make_mut(&mut child).above_root = true;
            context = child;
        }
        Ok(context)
    }

    pub(crate) fn child(
        parent: std::sync::Arc<Self>,
        directory: &Path,
        ignore: Option<&str>,
        gitignore: Option<&str>,
        has_git: bool,
    ) -> Result<std::sync::Arc<Self>> {
        let (exclude, exclude_read_complete) = if has_git {
            match repository_common_dir(directory).and_then(|common| {
                read_authorized_git_metadata(
                    &common.join("info/exclude"),
                    REPOSITORY_EXCLUDE_MAX_BYTES,
                )
                .ok()
            }) {
                Some(contents) => (contents, true),
                None => (None, false),
            }
        } else {
            (None, true)
        };
        let (global, global_complete) = if has_git {
            let (rules, complete) = Self::compile(
                directory,
                parent
                    .global_source
                    .as_ref()
                    .as_ref()
                    .and_then(|(_, contents)| contents.as_deref()),
            )?;
            (
                std::sync::Arc::new(rules),
                complete && parent.global_source_complete,
            )
        } else {
            (parent.global.clone(), parent.global_complete)
        };
        let below_git_ignored = !has_git
            && !parent.above_root
            && (parent.below_git_ignored
                || parent.ignore_file_decision(directory, true).is_none()
                    && parent.git_rules_match(directory, true));
        let tracked = if has_git {
            Some(std::sync::Arc::new(TrackedFiles {
                worktree: directory.to_path_buf(),
                sorted: Default::default(),
            }))
        } else {
            parent.tracked.clone()
        };
        let (ignore, ignore_complete) = Self::compile(directory, ignore)?;
        let (gitignore, gitignore_complete) = Self::compile(directory, gitignore)?;
        let (exclude, exclude_complete) = Self::compile(directory, exclude.as_deref())?;
        Ok(std::sync::Arc::new(Self {
            ignore,
            gitignore,
            exclude,
            global,
            global_source: parent.global_source.clone(),
            ignore_complete,
            gitignore_complete,
            exclude_complete: exclude_complete && exclude_read_complete,
            global_complete,
            global_source_complete: parent.global_source_complete,
            parent: Some(parent),
            has_git,
            tracked,
            below_git_ignored,
            above_root: false,
        }))
    }

    fn compile(
        directory: &Path,
        contents: Option<&str>,
    ) -> Result<(ignore::gitignore::Gitignore, bool)> {
        let Some(contents) = contents else {
            return Ok((ignore::gitignore::Gitignore::empty(), true));
        };
        let mut builder = ignore::gitignore::GitignoreBuilder::new(directory);
        let mut complete = true;
        for line in contents
            .strip_prefix('\u{feff}')
            .unwrap_or(contents)
            .lines()
        {
            if let Err(error) = builder.add_line(None, line) {
                complete = false;
                tracing::debug!("failed to load ignore pattern: {error}");
            }
        }
        Ok((builder.build()?, complete))
    }

    fn read_ancestor_rule(path: &Path) -> Result<Option<String>> {
        Ok(read_optional_git_metadata(
            path,
            REPOSITORY_EXCLUDE_MAX_BYTES,
        )?)
    }

    pub(crate) fn with_local_rule_completeness(
        mut context: std::sync::Arc<Self>,
        ignore: bool,
        gitignore: bool,
    ) -> std::sync::Arc<Self> {
        let child = std::sync::Arc::make_mut(&mut context);
        child.ignore_complete &= ignore;
        child.gitignore_complete &= gitignore;
        context
    }

    pub(crate) fn is_complete(&self) -> bool {
        let mut context = Some(self);
        let mut saw_git = false;
        let mut git_complete = true;
        while let Some(directory) = context {
            if !directory.ignore_complete {
                return false;
            }
            if !saw_git {
                git_complete &= directory.gitignore_complete && directory.exclude_complete;
            }
            saw_git |= directory.has_git;
            context = directory.parent.as_deref();
        }
        !saw_git || (git_complete && self.global_complete)
    }

    fn ignore_file_decision(&self, absolute: &Path, is_dir: bool) -> Option<bool> {
        std::iter::successors(Some(self), |context| context.parent.as_deref())
            .map(|context| context.ignore.matched(absolute, is_dir))
            .find(|matched| !matched.is_none())
            .map(|matched| matched.is_ignore())
    }

    fn git_rules_match(&self, absolute: &Path, is_dir: bool) -> bool {
        if self.below_git_ignored {
            return true;
        }
        let mut gitignore = ignore::Match::None;
        let mut exclude = ignore::Match::None;
        for directory in std::iter::successors(Some(self), |context| context.parent.as_deref()) {
            if gitignore.is_none() {
                gitignore = directory.gitignore.matched(absolute, is_dir);
            }
            if exclude.is_none() {
                exclude = directory.exclude.matched(absolute, is_dir);
            }
            if directory.has_git {
                return gitignore
                    .or(exclude)
                    .or(self.global.matched(absolute, is_dir))
                    .is_ignore();
            }
        }
        false
    }

    pub(crate) fn is_ignored(&self, absolute: &Path, is_dir: bool) -> bool {
        let decision = self.ignore_file_decision(absolute, is_dir);
        match decision {
            Some(true) => true,
            Some(false) if !self.below_git_ignored => false,
            _ => {
                self.git_rules_match(absolute, is_dir)
                    && !self
                        .tracked
                        .as_ref()
                        .is_some_and(|tracked| tracked.holds(absolute, is_dir))
            }
        }
    }
}

/// The files one repository tracks. Git rules never apply to them.
struct TrackedFiles {
    worktree: PathBuf,
    sorted: std::sync::OnceLock<Vec<String>>,
}

impl TrackedFiles {
    /// Whether this is a tracked file, or a directory that holds one.
    fn holds(&self, absolute: &Path, is_dir: bool) -> bool {
        let Ok(relative) = absolute.strip_prefix(&self.worktree) else {
            return false;
        };
        let sorted = self.sorted.get_or_init(|| {
            crate::git::GitRepo::open_worktree_root(&self.worktree)
                .ok_or_else(|| "the repository could not be opened".to_string())
                .and_then(|repo| repo.tracked_paths())
                .unwrap_or_else(|error| {
                    tracing::warn!("ignore rules apply to tracked files too: {error}");
                    Vec::new()
                })
        });
        let path = relative.to_string_lossy().replace('\\', "/");
        if sorted.binary_search(&path).is_ok() {
            return true;
        }
        let below = format!("{path}/");
        is_dir
            && sorted
                .get(sorted.partition_point(|tracked| *tracked < below))
                .is_some_and(|tracked| tracked.starts_with(&below))
    }
}

/// Build the graceful, explicit over-cap error. Surfaced to the caller (and
/// thus the MCP client) instead of an OOM/panic, and it names the override knob
/// so an operator with a genuinely huge repo can raise the ceiling.
fn tree_too_large_message(files: u64, bytes: u64, limits: &DiscoveryLimits) -> String {
    format!(
        "tree too large to index ({files} files / {bytes} bytes exceeds limit of \
         {max_files} files / {max_bytes} bytes); set {MAX_INDEX_FILES_ENV} or \
         {MAX_INDEX_BYTES_ENV} to override",
        max_files = limits.max_files,
        max_bytes = limits.max_bytes,
    )
}

fn catalog_entry_capacity_error(files: u64, bytes: u64, limits: &DiscoveryLimits) -> anyhow::Error {
    ScoutCapacityError::new(
        FreshnessReason::CatalogEntryCapacityExceeded,
        tree_too_large_message(files, bytes, limits),
    )
    .into()
}

fn admitted_content_capacity_error(
    files: u64,
    bytes: u64,
    limits: &DiscoveryLimits,
) -> anyhow::Error {
    anyhow::anyhow!(tree_too_large_message(files, bytes, limits))
}

fn catalog_metadata_capacity_error(bytes: u64, limit: u64) -> anyhow::Error {
    ScoutCapacityError::new(
        FreshnessReason::CatalogMetadataCapacityExceeded,
        format!(
            "catalog metadata capacity exceeded ({bytes} bytes exceeds limit of {limit} bytes); \
             set {MAX_CATALOG_METADATA_BYTES_ENV} to override"
        ),
    )
    .into()
}

/// Discover all source files under `root` that have a recognized language extension.
///
/// - Respects `.gitignore` files via the `ignore` crate.
/// - Normalizes path separators to `/` in `relative_path`.
/// - Returns files sorted case-insensitively by `relative_path`.
/// - Refuses trees that exceed [`DiscoveryLimits`] with a graceful error rather
///   than collecting an unbounded set and OOM-ing the in-memory index build.
pub fn discover_files(root: &Path) -> Result<Vec<DiscoveredFile>> {
    discover_files_with_exclusions(root, &SourceExclusions::default())
}

pub fn discover_files_with_exclusions(
    root: &Path,
    exclusions: &SourceExclusions,
) -> Result<Vec<DiscoveredFile>> {
    // Canonicalize root so that strip_prefix succeeds even when the walker
    // resolves symlinks to their canonical targets.
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());

    // Bound the walk by accepted file count. This pass only tracks files with a
    // recognized language, so byte ceilings are enforced by `discover_all_files`
    // (the full-load entry point that has file sizes from the walk metadata).
    let limits = DiscoveryLimits::from_env();
    // Repo-root build-dir child designated by CARGO_TARGET_DIR, resolved once.
    let target_dir_child = cargo_target_dir_root_child(&root);
    let mut files: Vec<DiscoveredFile> = Vec::new();
    for entry_result in repository_walk(&root, exclusions) {
        let Ok(entry) = entry_result else { continue };
        let Ok(path) = std::fs::canonicalize(entry.path()) else {
            continue;
        };

        // Use the already-known file_type from the walker instead of
        // path.is_file() which would issue a redundant stat() syscall.
        if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
            continue;
        }

        // Compute relative path from root
        let Ok(relative) = path.strip_prefix(&root) else {
            continue;
        };
        // Normalize backslashes to forward slashes only on Windows; on Unix a
        // backslash is a legal filename byte.
        let relative_path =
            crate::paths::normalized_path_text(&relative.to_string_lossy(), cfg!(windows));
        let Some(language) = LanguageId::from_path(&relative_path) else {
            continue;
        };
        let targets = IndexTargets::for_path(&relative_path, Some(&language));

        // Repo-independent skip for Cargo build dirs at the REPO ROOT level
        // (`target`, `target-wsl`, `CARGO_TARGET_DIR`, …). `/target` is usually
        // gitignored, but variant build dirs often are not, so do not rely on
        // each user's `.gitignore`. Nested source dirs like `src/target/` are
        // unaffected because only the first path component is inspected.
        if is_under_repo_root_build_dir(&relative_path, target_dir_child.as_deref()) {
            continue;
        }

        // Refuse BEFORE growing the set past the ceiling, so a huge tree returns
        // a graceful error rather than collecting an unbounded path vector.
        if files.len() as u64 >= limits.max_files {
            return Err(catalog_entry_capacity_error(
                files.len() as u64 + 1,
                0,
                &limits,
            ));
        }

        files.push(DiscoveredFile {
            classification: FileClassification::for_indexed_path(&relative_path, targets),
            relative_path,
            absolute_path: path,
            language,
        });
    }

    // Cache sort keys once instead of lowercasing paths on every comparator call.
    files.sort_by_cached_key(|file| file.relative_path.to_lowercase());

    Ok(files)
}

/// Discover ALL files under `root` regardless of extension, for admission-gate classification.
///
/// Unlike `discover_files`, this function:
/// - Yields every file (not just known-language ones), so denylisted/binary files are visible.
/// - Captures file size from walk metadata (avoids a separate stat() call).
/// - Sets `language = None` for files with unrecognized extensions.
/// - Returns files sorted case-insensitively by `relative_path`.
/// - Refuses trees that exceed [`DiscoveryLimits`] (file count AND cumulative
///   admitted bytes) with a graceful error rather than collecting an unbounded
///   set and OOM-ing / panicking the in-memory index build in `LiveIndex::load`.
///
/// This is the discovery entry point used by the full `LiveIndex::load`, so the
/// byte ceiling is enforced here (file sizes are already known from the walk
/// metadata, so no extra `stat` is needed to track cumulative admitted bytes).
pub fn discover_all_files(root: &Path) -> Result<Vec<DiscoveredEntry>> {
    discover_all_files_with_exclusions(root, &SourceExclusions::default())
}

pub fn discover_all_files_with_exclusions(
    root: &Path,
    exclusions: &SourceExclusions,
) -> Result<Vec<DiscoveredEntry>> {
    discover_all_files_with_exclusions_and_issues(root, exclusions).map(|(entries, _)| entries)
}

fn discover_all_files_with_exclusions_and_issues(
    root: &Path,
    exclusions: &SourceExclusions,
) -> Result<(Vec<DiscoveredEntry>, Vec<ScoutIssue>)> {
    discover_all_files_with_exclusions_and_issues_cancellable(root, exclusions, None)
}

fn discover_all_files_with_exclusions_and_issues_cancellable(
    root: &Path,
    exclusions: &SourceExclusions,
    cancel: Option<&AtomicBool>,
) -> Result<(Vec<DiscoveredEntry>, Vec<ScoutIssue>)> {
    // Canonicalize root so that strip_prefix succeeds even when the walker
    // resolves symlinks to their canonical targets.
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());

    // Bound the streaming walk by accepted file count AND cumulative admitted
    // bytes, refusing the moment either ceiling is crossed — before the
    // unbounded path/byte set is handed to the in-memory index build.
    let limits = DiscoveryLimits::from_env();
    // Repo-root build-dir child designated by CARGO_TARGET_DIR, resolved once.
    let target_dir_child = cargo_target_dir_root_child(&root);
    let mut total_bytes: u64 = 0;
    let mut entries: Vec<DiscoveredEntry> = Vec::new();
    let mut issues = Vec::new();
    // SF-012(B): the repo-root build-dir heuristic (`is_under_repo_root_build_dir`)
    // matches `target-<alnum>` by design (e.g. `target-wsl`, a `CARGO_TARGET_DIR`
    // variant), but false-positives on legitimately tracked source dirs whose name
    // happens to match — tokio's `target-specs/` (tracked `.md`/`.json`, not
    // gitignored). Build output is NEVER git-tracked, so git-tracked status is a
    // decisive counter-signal: if a path the heuristic would skip is tracked, keep
    // it. The tracked set is computed LAZILY (only on the first build-dir hit) so
    // the common case — no root-level `target-*` dir — pays nothing. `None` means
    // "no git / unreadable index" (fail open: heuristic decides alone, as before).
    let mut tracked_for_build_dirs: Option<Option<std::collections::HashSet<String>>> = None;
    for entry_result in repository_walk(&root, exclusions) {
        check_scout_cancelled(cancel)?;
        let entry = match entry_result {
            Ok(entry) => entry,
            Err(error) => {
                issues.push(walk_issue_for_error(
                    &root,
                    ignore_error_path(&error),
                    error.io_error(),
                ));
                continue;
            }
        };
        if let Some(error) = entry.error() {
            issues.push(walk_issue_for_error(
                &root,
                Some(entry.path()),
                error.io_error(),
            ));
        }
        let Ok(path) = std::fs::canonicalize(entry.path()) else {
            continue;
        };
        #[cfg(feature = "__test-internals")]
        match forced_access(&path) {
            Some((ForcedAccess::UnreadableDirectory, _)) => {
                issues.push(walk_issue_for_error(
                    &root,
                    Some(&path),
                    Some(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                ));
                continue;
            }
            Some((ForcedAccess::Unreadable, false)) => continue,
            _ => {}
        }

        if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
            continue;
        }
        pause_scout_after_files_for_test(&root, cancel);
        check_scout_cancelled(cancel)?;

        // Get file size from the walk metadata (DirEntry has it on most platforms).
        // Fall back to a stat call only when metadata is unavailable.
        let file_size = entry
            .metadata()
            .ok()
            .map(|m| m.len())
            .unwrap_or_else(|| std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0));

        // Compute relative path from root
        let Ok(relative) = path.strip_prefix(&root) else {
            continue;
        };
        let relative_path =
            crate::paths::normalized_path_text(&relative.to_string_lossy(), cfg!(windows));

        // Repo-independent skip for Cargo build dirs at the REPO ROOT level
        // (`target`, `target-wsl`, `CARGO_TARGET_DIR`, …), independent of each
        // user's `.gitignore`. Skipping before the size/byte accounting keeps
        // build output from counting against the discovery ceilings. Nested
        // source dirs like `src/target/` are unaffected (first component only).
        if is_under_repo_root_build_dir(&relative_path, target_dir_child.as_deref()) {
            // SF-012(B): rescue genuine source. Only build output reaches the size
            // ceilings, so the heuristic's intent is to drop build artifacts — but
            // a tracked `target-*` source dir (tokio `target-specs/`) is not build
            // output. Consult the git-tracked set (computed once, lazily); a
            // tracked path overrides the heuristic and is admitted normally. When
            // git is unavailable the set is `None` and the heuristic decides alone.
            let tracked = tracked_for_build_dirs
                .get_or_insert_with(|| tracked_path_set_for_build_dir_rescue(&root));
            check_scout_cancelled(cancel)?;
            let rescued = tracked
                .as_ref()
                .is_some_and(|set| set.contains(relative_path.as_str()));
            if !rescued {
                continue;
            }
        }

        // Attempt language detection; None for unknown/denylisted extensions.
        let language = LanguageId::from_path(&relative_path);
        let targets = IndexTargets::for_path(&relative_path, language.as_ref());
        let classification = FileClassification::for_indexed_path(&relative_path, targets);

        // Apply metadata-terminal admission before accounting. Files that are
        // already MetadataOnly or HardSkip are never read, so their declared
        // size must not consume the ingest budget.
        let admitted_bytes = match classify_admission(&path, file_size, None).tier {
            AdmissionTier::Normal => file_size,
            AdmissionTier::MetadataOnly | AdmissionTier::HardSkip => 0,
        };

        // Refuse BEFORE pushing past either ceiling. `saturating_add` keeps the
        // admitted-byte counter from wrapping on a pathological tree; once it
        // crosses the limit we return the graceful error instead of allocating.
        let projected_files = entries.len() as u64 + 1;
        let projected_bytes = total_bytes.saturating_add(admitted_bytes);
        if projected_files > limits.max_files {
            return Err(catalog_entry_capacity_error(
                projected_files,
                projected_bytes,
                &limits,
            ));
        }
        if projected_bytes > limits.max_bytes {
            return Err(admitted_content_capacity_error(
                projected_files,
                projected_bytes,
                &limits,
            ));
        }
        total_bytes = projected_bytes;

        entries.push(DiscoveredEntry {
            relative_path,
            relative_os_path: relative.to_path_buf(),
            absolute_path: path,
            file_size,
            language,
            classification,
        });
    }

    // Cache sort keys once instead of lowercasing paths on every comparator call.
    entries.sort_by_cached_key(|entry| entry.relative_path.to_lowercase());

    Ok((entries, issues))
}

/// Build an immutable metadata-first plan without retaining file payload bytes.
pub fn scout_repository(root: &Path) -> Result<ScoutPlan> {
    scout_repository_with_metadata(root, |path| std::fs::metadata(path))
}

pub fn scout_repository_with_exclusions(
    root: &Path,
    exclusions: &SourceExclusions,
) -> Result<ScoutPlan> {
    scout_repository_with_io_and_exclusions(
        root,
        exclusions,
        |path| std::fs::metadata(path),
        read_binary_probe,
    )
}

/// Embedded reload variant. The public scout contract stays non-cancellable;
/// close only abandons work owned by the embedding worker.
pub(crate) fn scout_repository_with_exclusions_cancellable(
    root: &Path,
    exclusions: &SourceExclusions,
    cancel: &AtomicBool,
) -> Result<ScoutPlan> {
    scout_repository_with_io_and_exclusions_cancellable(
        root,
        exclusions,
        |path| std::fs::metadata(path),
        read_binary_probe,
        Some(cancel),
    )
}

fn scout_repository_with_metadata<F>(root: &Path, metadata_reader: F) -> Result<ScoutPlan>
where
    F: Fn(&Path) -> std::io::Result<std::fs::Metadata> + Sync,
{
    scout_repository_with_io(root, metadata_reader, read_binary_probe)
}

fn scout_repository_with_io<F, P>(
    root: &Path,
    metadata_reader: F,
    probe_reader: P,
) -> Result<ScoutPlan>
where
    F: Fn(&Path) -> std::io::Result<std::fs::Metadata> + Sync,
    P: Fn(&Path, usize) -> std::io::Result<Vec<u8>> + Sync,
{
    scout_repository_with_io_and_exclusions(
        root,
        &SourceExclusions::default(),
        metadata_reader,
        probe_reader,
    )
}

/// Scout one watcher/reconciliation path through the same metadata-first
/// admission pipeline as a cold repository walk.
pub(crate) fn scout_single_path_with_io<F, P>(
    relative_path: &str,
    absolute_path: &Path,
    metadata_reader: F,
    probe_reader: P,
) -> Result<ScoutedEntry>
where
    F: Fn(&Path) -> std::io::Result<std::fs::Metadata> + Sync,
    P: Fn(&Path, usize) -> std::io::Result<Vec<u8>> + Sync,
{
    let language = LanguageId::from_path(relative_path);
    let targets = IndexTargets::for_path(relative_path, language.as_ref());
    let discovered = DiscoveredEntry {
        relative_path: relative_path.to_string(),
        relative_os_path: PathBuf::from(relative_path),
        absolute_path: absolute_path.to_path_buf(),
        file_size: 0,
        language,
        classification: FileClassification::for_indexed_path(relative_path, targets),
    };
    let plan = scout_entries_with_io(
        vec![discovered],
        metadata_reader,
        probe_reader,
        Vec::new(),
        None,
    )?;
    plan.entries
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("single-path scout produced no entry for {relative_path}"))
}

pub(crate) fn scout_single_path(relative_path: &str, absolute_path: &Path) -> Result<ScoutedEntry> {
    scout_single_path_with_io(
        relative_path,
        absolute_path,
        crate::paths::path_must_be_regular_non_link,
        read_binary_probe,
    )
}

fn scout_repository_with_io_and_exclusions<F, P>(
    root: &Path,
    exclusions: &SourceExclusions,
    metadata_reader: F,
    probe_reader: P,
) -> Result<ScoutPlan>
where
    F: Fn(&Path) -> std::io::Result<std::fs::Metadata> + Sync,
    P: Fn(&Path, usize) -> std::io::Result<Vec<u8>> + Sync,
{
    scout_repository_with_io_and_exclusions_cancellable(
        root,
        exclusions,
        metadata_reader,
        probe_reader,
        None,
    )
}

fn scout_repository_with_io_and_exclusions_cancellable<F, P>(
    root: &Path,
    exclusions: &SourceExclusions,
    metadata_reader: F,
    probe_reader: P,
    cancel: Option<&AtomicBool>,
) -> Result<ScoutPlan>
where
    F: Fn(&Path) -> std::io::Result<std::fs::Metadata> + Sync,
    P: Fn(&Path, usize) -> std::io::Result<Vec<u8>> + Sync,
{
    let (discovered, walk_issues) =
        discover_all_files_with_exclusions_and_issues_cancellable(root, exclusions, cancel)?;
    check_scout_cancelled(cancel)?;
    scout_entries_with_io(
        discovered,
        metadata_reader,
        probe_reader,
        walk_issues,
        cancel,
    )
}

fn scout_entries_with_io<F, P>(
    discovered: Vec<DiscoveredEntry>,
    metadata_reader: F,
    probe_reader: P,
    mut issues: Vec<ScoutIssue>,
    cancel: Option<&AtomicBool>,
) -> Result<ScoutPlan>
where
    F: Fn(&Path) -> std::io::Result<std::fs::Metadata> + Sync,
    P: Fn(&Path, usize) -> std::io::Result<Vec<u8>> + Sync,
{
    // The compatibility walk supplies path candidates only. Its metadata fallback
    // is not authoritative here: this observation either yields real metadata or a
    // typed issue, never a fabricated size.
    let mut admitted_content_bytes = 0u64;
    let limits = DiscoveryLimits::from_env();
    // Exact compact-JSON array framing for the canonical logical metadata records.
    let mut catalog_metadata_bytes = 2u64;
    let mut entries = Vec::with_capacity(discovered.len());
    let mut degraded = !issues.is_empty();

    for issue in &issues {
        catalog_metadata_bytes = account_catalog_metadata_record(
            catalog_metadata_bytes,
            &("issue", issue),
            limits.max_catalog_metadata_bytes,
        )?;
    }

    // Spec 036 FR-020: one transient-retry budget for the whole scout.
    let retry_budget = os_response::current_budget();
    // The per-file metadata read and binary probe are independent I/O, so they
    // run on the query pool; everything order-sensitive (issues, accounting,
    // failure records, cancellation) stays in the serial fold below, in the
    // discovered order, exactly as before.
    let observations = crate::live_index::store::ordered_parallel_map(&discovered, |entry| {
        observe_scout_entry(
            entry,
            &metadata_reader,
            &probe_reader,
            &retry_budget,
            cancel,
        )
    });
    for (mut entry, observation) in discovered.into_iter().zip(observations) {
        check_scout_cancelled(cancel)?;
        let Some(observation) = observation else {
            // Only a raised cancel flag skips an observation, and it never
            // lowers again, so the check above has already returned.
            anyhow::bail!("embedded reload cancelled during scout");
        };
        let catalog_path = observation.catalog_path;
        let public_id = catalog_path.public_id.clone();
        let (metadata, decision) = match observation.outcome {
            Ok(observed) => observed,
            Err(kind) => {
                degraded = true;
                let issue = ScoutIssue {
                    path_id: Some(public_id),
                    safe_path: catalog_path.normalized_utf8.clone(),
                    kind: ScoutIssueKind::DirectoryEntryUnreadable { kind },
                    safe_message: "metadata unavailable".to_string(),
                };
                catalog_metadata_bytes = account_catalog_metadata_record(
                    catalog_metadata_bytes,
                    &("issue", &issue),
                    limits.max_catalog_metadata_bytes,
                )?;
                issues.push(issue);
                let scouted_entry = ScoutedEntry {
                    path: catalog_path,
                    absolute_path: Some(entry.absolute_path),
                    stamp: FileStamp {
                        size: entry.file_size,
                        created_hint: None,
                        modified_hint: None,
                        platform_id: None,
                    },
                    language: entry.language,
                    classification: entry.classification,
                    decision: ScoutDecision::Unavailable {
                        stage: AccessStage::Metadata,
                        kind,
                    },
                };
                catalog_metadata_bytes = account_catalog_metadata_record(
                    catalog_metadata_bytes,
                    &(
                        "entry",
                        &scouted_entry.path,
                        scouted_entry.stamp.size,
                        &scouted_entry.language,
                        scouted_entry.classification,
                        &scouted_entry.decision,
                    ),
                    limits.max_catalog_metadata_bytes,
                )?;
                entries.push(scouted_entry);
                continue;
            }
        };

        entry.file_size = metadata.len();
        if let Some(cause) = &observation.probe_failure {
            degraded = true;
            os_response::record_failure(&entry.absolute_path, cause);
        }
        check_scout_cancelled(cancel)?;
        if matches!(decision, ScoutDecision::Ingest { .. }) {
            admitted_content_bytes = admitted_content_bytes.saturating_add(entry.file_size);
        }
        let scouted_entry = ScoutedEntry {
            path: catalog_path,
            absolute_path: Some(entry.absolute_path),
            stamp: FileStamp {
                size: entry.file_size,
                created_hint: metadata.created().ok(),
                modified_hint: metadata.modified().ok(),
                platform_id: None,
            },
            language: entry.language,
            classification: entry.classification,
            decision,
        };
        catalog_metadata_bytes = account_catalog_metadata_record(
            catalog_metadata_bytes,
            &(
                "entry",
                &scouted_entry.path,
                scouted_entry.stamp.size,
                &scouted_entry.language,
                scouted_entry.classification,
                &scouted_entry.decision,
            ),
            limits.max_catalog_metadata_bytes,
        )?;
        entries.push(scouted_entry);
    }
    entries.sort_by_cached_key(|entry| {
        scout_order_key(
            entry.path.normalized_utf8.as_deref(),
            Some(entry.path.public_id.as_str()),
        )
    });
    let collision_issues = path_identity_collision_issues(&entries);
    if !collision_issues.is_empty() {
        degraded = true;
        for issue in collision_issues {
            catalog_metadata_bytes = account_catalog_metadata_record(
                catalog_metadata_bytes,
                &("issue", &issue),
                limits.max_catalog_metadata_bytes,
            )?;
            issues.push(issue);
        }
    }
    issues.sort_by_cached_key(|issue| {
        scout_order_key(issue.safe_path.as_deref(), issue.path_id.as_deref())
    });

    Ok(ScoutPlan {
        coverage: if degraded {
            CoverageStatus::Degraded
        } else {
            CoverageStatus::Complete
        },
        usage: ManifestResourceUsage {
            catalog_entries: entries.len() as u64,
            catalog_metadata_bytes,
            admitted_content_bytes,
        },
        entries,
        issues,
    })
}

fn account_catalog_metadata_record<T: serde::Serialize + ?Sized>(
    current_bytes: u64,
    record: &T,
    limit: u64,
) -> Result<u64> {
    let encoded_bytes = serde_json::to_vec(record)?.len() as u64;
    let separator_bytes = u64::from(current_bytes > 2);
    let projected_bytes = current_bytes
        .saturating_add(separator_bytes)
        .saturating_add(encoded_bytes);
    if projected_bytes > limit {
        Err(catalog_metadata_capacity_error(projected_bytes, limit))
    } else {
        Ok(projected_bytes)
    }
}

fn catalog_path_for_relative(path: &Path) -> CatalogPath {
    catalog_path_projection(path).0
}

fn catalog_path_projection(path: &Path) -> (CatalogPath, Option<MetadataOnlyReason>) {
    let (normalized_utf8, reason) = match path.to_str() {
        None => (None, Some(MetadataOnlyReason::UnsupportedPathEncoding)),
        Some(value) if value.len() > MAX_CATALOG_SAFE_PATH_BYTES => {
            (None, Some(MetadataOnlyReason::PathMetadataTooLarge))
        }
        Some(value) if !is_safe_catalog_path(path, value) => {
            (None, Some(MetadataOnlyReason::UnsupportedPathEncoding))
        }
        Some(value) => (Some(normalize_catalog_path(value)), None),
    };
    let mut identity = Vec::new();

    if let Some(safe_path) = normalized_utf8.as_deref() {
        identity.extend_from_slice(b"symforge-catalog-path-v1:utf8\0");
        identity.extend_from_slice(safe_path.as_bytes());
    } else {
        identity.extend_from_slice(b"symforge-catalog-path-v1:native\0");
        identity.extend_from_slice(&native_path_identity_bytes(path));
    }

    (
        CatalogPath {
            public_id: crate::hash::digest_hex(&identity),
            normalized_utf8,
        },
        reason,
    )
}

fn is_safe_catalog_path(path: &Path, value: &str) -> bool {
    !value.is_empty()
        && !value.chars().any(char::is_control)
        && path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

#[cfg(windows)]
fn normalize_catalog_path(value: &str) -> String {
    value.replace('\\', "/")
}

#[cfg(not(windows))]
fn normalize_catalog_path(value: &str) -> String {
    value.to_string()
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

fn scout_order_key(
    safe_path: Option<&str>,
    public_id: Option<&str>,
) -> (u8, String, Vec<u8>, String) {
    match safe_path {
        Some(path) => (
            0,
            path.to_lowercase(),
            path.as_bytes().to_vec(),
            public_id.unwrap_or_default().to_string(),
        ),
        None => (
            1,
            String::new(),
            Vec::new(),
            public_id.unwrap_or_default().to_string(),
        ),
    }
}

fn path_identity_collision_issues(entries: &[ScoutedEntry]) -> Vec<ScoutIssue> {
    let mut issues = Vec::new();
    let mut start = 0usize;

    while start < entries.len() {
        let Some(path) = entries[start].path.normalized_utf8.as_deref() else {
            start += 1;
            continue;
        };
        let folded = path.to_lowercase();
        let mut end = start + 1;
        while end < entries.len()
            && entries[end]
                .path
                .normalized_utf8
                .as_deref()
                .is_some_and(|candidate| candidate.to_lowercase() == folded)
        {
            end += 1;
        }

        let has_distinct_spellings = entries[start..end]
            .windows(2)
            .any(|pair| pair[0].path.normalized_utf8 != pair[1].path.normalized_utf8);
        if has_distinct_spellings {
            for entry in &entries[start..end] {
                issues.push(ScoutIssue {
                    path_id: Some(entry.path.public_id.clone()),
                    safe_path: entry.path.normalized_utf8.clone(),
                    kind: ScoutIssueKind::PathIdentityCollision,
                    safe_message: "case-fold path identity collision".to_string(),
                });
            }
        }
        start = end;
    }

    issues
}

fn walk_issue_for_error(
    root: &Path,
    failed_path: Option<&Path>,
    error: Option<&std::io::Error>,
) -> ScoutIssue {
    let catalog_path = failed_path
        .and_then(|path| path.strip_prefix(root).ok())
        .map(catalog_path_for_relative);
    ScoutIssue {
        path_id: catalog_path.as_ref().map(|path| path.public_id.clone()),
        safe_path: catalog_path.and_then(|path| path.normalized_utf8),
        kind: ScoutIssueKind::DirectoryEntryUnreadable {
            kind: error.map_or(
                AccessErrorKind::Other,
                crate::discovery::os_response::stored_kind_of,
            ),
        },
        safe_message: "directory entry unavailable".to_string(),
    }
}

fn ignore_error_path(error: &ignore::Error) -> Option<&Path> {
    match error {
        ignore::Error::Partial(errors) => errors.iter().find_map(ignore_error_path),
        ignore::Error::WithLineNumber { err, .. } | ignore::Error::WithDepth { err, .. } => {
            ignore_error_path(err)
        }
        ignore::Error::WithPath { path, .. } => Some(path.as_path()),
        ignore::Error::Loop { child, .. } => Some(child.as_path()),
        ignore::Error::Io(_)
        | ignore::Error::Glob { .. }
        | ignore::Error::UnrecognizedFileType(_)
        | ignore::Error::InvalidDefinition => None,
    }
}

fn read_binary_probe(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    let mut bytes = Vec::with_capacity(max_bytes);
    std::fs::File::open(path)?
        .take(max_bytes as u64)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// What the scout's per-file I/O observed for one discovered entry: its
/// catalog path, then either the metadata read failure kind or the metadata
/// plus the admission decision, and the classified probe failure (recorded by
/// the serial fold so the failure log fills in discovered order).
struct ScoutObservation {
    catalog_path: CatalogPath,
    outcome: std::result::Result<(std::fs::Metadata, ScoutDecision), AccessErrorKind>,
    probe_failure: Option<os_response::OsCause>,
}

/// The order-independent half of one scout step. `None` means the cancel flag
/// was raised before this entry's I/O ran.
fn observe_scout_entry<F, P>(
    entry: &DiscoveredEntry,
    metadata_reader: &F,
    probe_reader: &P,
    retry_budget: &os_response::RetryBudget,
    cancel: Option<&AtomicBool>,
) -> Option<ScoutObservation>
where
    F: Fn(&Path) -> std::io::Result<std::fs::Metadata> + Sync,
    P: Fn(&Path, usize) -> std::io::Result<Vec<u8>> + Sync,
{
    if check_scout_cancelled(cancel).is_err() {
        return None;
    }
    let (catalog_path, path_reason) = catalog_path_projection(&entry.relative_os_path);
    let metadata = match metadata_reader(&entry.absolute_path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Some(ScoutObservation {
                catalog_path,
                outcome: Err(os_response::stored_kind_of(&error)),
                probe_failure: None,
            });
        }
    };
    let file_size = metadata.len();
    let mut probe_failure = None;
    let decision = if let Some(reason) = path_reason {
        ScoutDecision::MetadataOnly { reason }
    } else {
        match scout_decision_for_discovered(entry, file_size, None) {
            ScoutDecision::Ingest { .. } => {
                match os_response::retry_transient(retry_budget, Some(&entry.absolute_path), || {
                    probe_reader(
                        &entry.absolute_path,
                        crate::domain::index::BINARY_SNIFF_BYTES,
                    )
                    .map_err(os_response::AccessFailure::capture)
                }) {
                    Ok(sample) => scout_decision_for_discovered(entry, file_size, Some(&sample)),
                    Err(cause) => {
                        let decision = ScoutDecision::Unavailable {
                            stage: AccessStage::Probe,
                            kind: cause.stored_kind(),
                        };
                        probe_failure = Some(cause);
                        decision
                    }
                }
            }
            terminal => terminal,
        }
    };
    Some(ScoutObservation {
        catalog_path,
        outcome: Ok((metadata, decision)),
        probe_failure,
    })
}
fn scout_decision_for_discovered(
    entry: &DiscoveredEntry,
    file_size: u64,
    content_sample: Option<&[u8]>,
) -> ScoutDecision {
    let admission = classify_admission(&entry.absolute_path, file_size, content_sample);
    match admission.tier {
        AdmissionTier::Normal => ScoutDecision::Ingest {
            targets: IndexTargets::for_path(&entry.relative_path, entry.language.as_ref()),
        },
        AdmissionTier::HardSkip => ScoutDecision::HardSkip {
            reason: match admission.reason {
                Some(SkipReason::SizeCeiling) => HardSkipReason::PerFileCeiling,
                _ => HardSkipReason::ArtifactType,
            },
        },
        AdmissionTier::MetadataOnly => ScoutDecision::MetadataOnly {
            reason: match admission.reason {
                Some(SkipReason::DependencyLockfile) => MetadataOnlyReason::Lockfile,
                Some(SkipReason::BinaryContent) => MetadataOnlyReason::Binary,
                Some(SkipReason::SizeThreshold) => MetadataOnlyReason::OversizedData,
                Some(SkipReason::DenylistedExtension)
                | Some(SkipReason::Untracked)
                | Some(SkipReason::GeneratedOutput) => MetadataOnlyReason::GeneratedOrVendor,
                // A >100MB ceiling skip is a SIZE fact and already has a
                // correct home; it used to land in the text-encoding bucket and
                // resurface as "unsupported language".
                Some(SkipReason::SizeCeiling) => MetadataOnlyReason::OversizedData,
                // Display-only reasons. These are minted by the
                // disposition->reason mapping for REPORTING and are never
                // produced by the admission pipeline, so they cannot arrive
                // here; mapped defensively rather than panicking.
                Some(SkipReason::UnsupportedTextEncoding)
                | Some(SkipReason::PolicyWithheld)
                | Some(SkipReason::LfsPointer)
                | Some(SkipReason::UnsupportedPath)
                | Some(SkipReason::Unreadable) => MetadataOnlyReason::UnsupportedTextEncoding,
                // `None` means the reason was NOT RECORDED. It is not evidence
                // of anything, so it keeps the neutral text-encoding bucket
                // rather than being promoted into a substantive claim.
                Some(SkipReason::UnsupportedLanguage) | None => {
                    MetadataOnlyReason::UnsupportedTextEncoding
                }
            },
        },
    }
}

/// Load all `.gitignore` patterns from a repository root and nested directories.
///
/// Uses `ignore::gitignore::GitignoreBuilder` to build a composite gitignore matcher.
/// Walks nested `.gitignore` files up to `max_depth` levels (default 6), and
/// applies each one relative to its own directory, as git does.
/// Returns `None` if no `.gitignore` files are found or if loading fails.
pub fn load_gitignore(root: &Path) -> Option<ignore::gitignore::Gitignore> {
    use ignore::gitignore::GitignoreBuilder;
    use std::collections::VecDeque;

    let mut builder = GitignoreBuilder::new(root);
    add_repository_excludes(&mut builder, root);

    // BFS to find nested .gitignore files (max depth 6)
    let max_depth: usize = 6;
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), 0));

    while let Some((dir, depth)) = queue.pop_front() {
        let gitignore_path = dir.join(".gitignore");
        if gitignore_path.is_file() {
            add_gitignore_file(&mut builder, root, &dir, &gitignore_path);
        }

        if depth < max_depth
            && let Ok(entries) = std::fs::read_dir(&dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    // Skip common directories that won't have relevant .gitignore files
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if name_str.starts_with('.') && name_str != ".github" {
                        continue;
                    }
                    queue.push_back((path, depth + 1));
                }
            }
        }
    }

    match builder.build() {
        Ok(gi) => {
            // Only return Some if there are actual patterns
            if gi.is_empty() { None } else { Some(gi) }
        }
        Err(e) => {
            tracing::debug!("failed to build gitignore matcher: {}", e);
            None
        }
    }
}

pub(crate) fn global_excludes_path() -> Result<Option<PathBuf>, String> {
    let failure = || "global Git configuration could not be read or parsed".to_string();
    let global = std::env::var_os("GIT_CONFIG_GLOBAL");
    let system = std::env::var_os("GIT_CONFIG_SYSTEM");
    let no_system = std::env::var("GIT_CONFIG_NOSYSTEM")
        .ok()
        .map(|value| git2::Config::parse_bool(&value).map_err(|_| failure()))
        .transpose()?
        .unwrap_or(false);
    let config = if global.is_none() && system.is_none() && !no_system {
        git2::Config::open_default().map_err(|_| failure())?
    } else {
        let optional = |path: Result<PathBuf, git2::Error>| match path {
            Ok(path) => Ok(Some(path)),
            Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(_) => Err(failure()),
        };
        let mut paths = Vec::new();
        if !no_system {
            let path = match system {
                Some(path) => Some(PathBuf::from(path)),
                None => optional(git2::Config::find_system())?,
            };
            paths.extend(path.map(|path| (path, git2::ConfigLevel::System)));
        }
        match global {
            Some(path) => paths.push((PathBuf::from(path), git2::ConfigLevel::Global)),
            None => {
                paths.extend(
                    optional(git2::Config::find_xdg())?.map(|path| (path, git2::ConfigLevel::XDG)),
                );
                paths.extend(
                    optional(git2::Config::find_global())?
                        .map(|path| (path, git2::ConfigLevel::Global)),
                );
            }
        }
        let mut config = git2::Config::new().map_err(|_| failure())?;
        for (path, level) in paths {
            // Git documents these exact device names as empty configurations.
            // Never open other non-regular inputs as configuration files.
            if is_null_git_path(&path) {
                continue;
            }
            match std::fs::metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Ok(metadata) if metadata.is_file() => {}
                _ => return Err(failure()),
            }
            // libgit2 stores this spelling for relative include resolution;
            // its dirname parser recognizes forward slashes on Windows too.
            #[cfg(windows)]
            let path = PathBuf::from(path.to_str().ok_or_else(failure)?.replace('\\', "/"));
            config
                .add_file(&path, level, false)
                .map_err(|_| failure())?;
        }
        config
    };
    global_excludes_from_config(&config)
}

fn global_excludes_from_config(config: &git2::Config) -> Result<Option<PathBuf>, String> {
    match config.get_path("core.excludesFile") {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.code() == git2::ErrorCode::NotFound => {
            Ok(std::env::var_os("XDG_CONFIG_HOME")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| dirs::home_dir().map(|home| home.join(".config")))
                .map(|directory| directory.join("git/ignore")))
        }
        Err(_) => Err("the global Git exclude path could not be parsed".to_string()),
    }
}

fn is_null_git_path(path: &Path) -> bool {
    (cfg!(unix) && path == Path::new("/dev/null"))
        || (cfg!(windows)
            && path
                .to_str()
                .is_some_and(|path| path.eq_ignore_ascii_case("NUL")))
}

const REPOSITORY_EXCLUDE_MAX_BYTES: u64 = 256 * 1024;

pub(crate) fn add_repository_excludes(
    builder: &mut ignore::gitignore::GitignoreBuilder,
    root: &Path,
) {
    let info_exclude = read_repository_exclude(root);
    add_git_excludes(
        builder,
        root,
        info_exclude.as_deref(),
        global_excludes_path().ok().flatten().as_deref(),
    );
}

const GIT_POINTER_MAX_BYTES: u64 = 4 * 1024;

fn read_git_metadata(path: &Path, max_bytes: u64) -> Option<String> {
    read_authorized_git_metadata(path, max_bytes).ok().flatten()
}

fn read_optional_git_metadata(path: &Path, max_bytes: u64) -> std::io::Result<Option<String>> {
    open_regular_metadata_file(path, max_bytes)?
        .map(|file| read_metadata_text(&file, max_bytes))
        .transpose()
}

fn open_regular_metadata_file(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<Option<std::fs::File>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ignore metadata is not a bounded regular file",
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ignore metadata is not a regular file",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if opened.file_attributes() & 0x400 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ignore metadata is a reparse point",
            ));
        }
    }
    Ok(Some(file))
}

fn read_metadata_text(file: &std::fs::File, max_bytes: u64) -> std::io::Result<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ignore metadata exceeds its byte limit",
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ignore metadata is not UTF-8",
        )
    })
}

// Git explicitly authorizes these administrative paths, including links. Source
// and workspace ignore files continue to use the strict no-follow reader above.
fn read_authorized_git_metadata(path: &Path, max_bytes: u64) -> std::io::Result<Option<String>> {
    read_authorized_git_metadata_with(path, max_bytes, || {})
}

fn read_authorized_git_metadata_with(
    path: &Path,
    max_bytes: u64,
    after_read: impl FnOnce(),
) -> std::io::Result<Option<String>> {
    let changed = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "authorized Git metadata changed or is not a regular file",
        )
    };
    if is_null_git_path(path) {
        return Ok(Some(String::new()));
    }
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    if !std::fs::metadata(path)?.is_file() {
        return Err(changed());
    }
    let resolved = std::fs::canonicalize(path)?;
    let file = open_regular_metadata_file(&resolved, max_bytes)?.ok_or_else(changed)?;
    let identity = same_file::Handle::from_file(file.try_clone()?)?;
    let before = file.metadata()?;
    let text = read_metadata_text(&file, max_bytes)?;
    after_read();
    if std::fs::canonicalize(path)? != resolved {
        return Err(changed());
    }
    let current = open_regular_metadata_file(&resolved, max_bytes)?.ok_or_else(changed)?;
    let after = current.metadata()?;
    if same_file::Handle::from_file(current)? != identity
        || before.len() != after.len()
        || before.modified()? != after.modified()?
        || std::fs::canonicalize(path)? != resolved
    {
        return Err(changed());
    }
    Ok(Some(text))
}

fn repository_common_dir(root: &Path) -> Option<PathBuf> {
    let marker = root.join(".git");
    let metadata = std::fs::metadata(&marker).ok()?;
    let git_dir = if metadata.is_dir() {
        marker
    } else {
        let pointer = read_git_metadata(&marker, GIT_POINTER_MAX_BYTES)?;
        let git_dir = PathBuf::from(pointer.lines().next()?.strip_prefix("gitdir: ")?.trim_end());
        if git_dir.is_absolute() {
            git_dir
        } else {
            root.join(git_dir)
        }
    };
    let commondir_path = git_dir.join("commondir");
    match std::fs::symlink_metadata(&commondir_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(git_dir);
        }
        _ => {}
    }
    let commondir = read_git_metadata(&commondir_path, GIT_POINTER_MAX_BYTES)?;
    let commondir = commondir.lines().next()?.trim_end();
    let common_path = Path::new(commondir);
    Some(if common_path.is_absolute() {
        common_path.to_path_buf()
    } else {
        git_dir.join(common_path)
    })
}

fn read_repository_exclude(root: &Path) -> Option<String> {
    let common = repository_common_dir(root)?;
    read_git_metadata(
        &common.join("info").join("exclude"),
        REPOSITORY_EXCLUDE_MAX_BYTES,
    )
}

pub(crate) fn add_git_excludes(
    builder: &mut ignore::gitignore::GitignoreBuilder,
    root: &Path,
    info_exclude: Option<&str>,
    global_excludes: Option<&Path>,
) {
    if !root.join(".git").exists() {
        return;
    }
    if let Some(global) = global_excludes {
        match read_authorized_git_metadata(global, REPOSITORY_EXCLUDE_MAX_BYTES) {
            Ok(Some(contents)) => add_gitignore_contents(builder, Path::new(""), global, &contents),
            Ok(None) => {}
            Err(error) => tracing::debug!("failed to load {:?}: {}", global, error),
        }
    }
    if let Some(contents) = info_exclude {
        add_gitignore_contents(
            builder,
            Path::new(""),
            &root.join(".git/info/exclude"),
            contents,
        );
    }
}

/// Add `dir/.gitignore` to a matcher rooted at `root`. Git applies a nested
/// file's patterns relative to the directory holding it; fed to the root
/// matcher unchanged they would apply at the repository root instead, so each
/// one is re-anchored beneath `dir` first.
fn add_gitignore_file(
    builder: &mut ignore::gitignore::GitignoreBuilder,
    root: &Path,
    dir: &Path,
    file: &Path,
) {
    let Ok(relative) = dir.strip_prefix(root) else {
        return;
    };
    let contents = match read_optional_git_metadata(file, REPOSITORY_EXCLUDE_MAX_BYTES) {
        Ok(Some(contents)) => contents,
        Ok(None) => return,
        Err(err) => {
            tracing::debug!("failed to load {:?}: {}", file, err);
            return;
        }
    };
    add_gitignore_contents(builder, relative, file, &contents);
}

/// Add patterns already read through an admitted source capability. This is the
/// same nested reanchoring used by the filesystem loader, with no file access.
pub(crate) fn add_gitignore_contents(
    builder: &mut ignore::gitignore::GitignoreBuilder,
    relative_dir: &Path,
    file: &Path,
    contents: &str,
) {
    let prefix = relative_dir
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => Some(escape_glob(&name.to_string_lossy())),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    for line in contents.lines() {
        let pattern = if prefix.is_empty() {
            Some(line.to_string())
        } else {
            anchor_nested_gitignore_line(&prefix, line)
        };
        if let Some(pattern) = pattern
            && let Err(err) = builder.add_line(Some(file.to_path_buf()), &pattern)
        {
            tracing::debug!("failed to load {:?}: {}", file, err);
        }
    }
}

/// Rewrite one line of a nested `.gitignore` in directory `prefix` (glob
/// escaped, `/`-separated) into the root-anchored pattern git's rule gives
/// it: a slash anywhere but the end anchors the pattern to its directory,
/// otherwise it matches at any depth below it. Comment and blank lines, which
/// match nothing, yield `None`; trailing spaces are judged as the matcher
/// judges them.
fn anchor_nested_gitignore_line(prefix: &str, line: &str) -> Option<String> {
    if line.starts_with('#') {
        return None;
    }
    let line = if line.ends_with("\\ ") {
        line
    } else {
        line.trim_end()
    };
    if line.is_empty() {
        return None;
    }
    let (negation, pattern) = match line.strip_prefix('!') {
        Some(rest) => ("!", rest),
        None => ("", line),
    };
    let body = pattern.strip_suffix('/').unwrap_or(pattern);
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    Some(if body.contains('/') {
        format!("{negation}/{prefix}/{pattern}")
    } else {
        format!("{negation}/{prefix}/**/{pattern}")
    })
}

/// Escape glob metacharacters so a directory name matches only itself.
fn escape_glob(name: &str) -> String {
    let mut escaped = String::with_capacity(name.len());
    for character in name.chars() {
        if matches!(character, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Environment override for the project root used by cold-start discovery.
///
/// Some launchers cannot give the server a useful working directory: Claude
/// Desktop on Windows launches MCP servers with CWD = `C:\WINDOWS\System32`
/// (forbidden), so the wrapper `cd`s to `%USERPROFILE%`, which is also forbidden
/// and leaves `find_project_root` with no root. An operator can name one under
/// this key in the client's MCP `env`. `symforge init` never writes it: these
/// configs are global, and it outranks every session's own folder.
pub const WORKSPACE_ROOT_ENV: &str = "SYMFORGE_WORKSPACE_ROOT";

/// The project directory Claude Code exports into every MCP server it launches.
///
/// It is where the git-ancestor walk STARTS, in place of the process CWD, so a
/// session opened in `repo/src` still binds `repo`. It is not a bound root and
/// not authoritative: a client-declared root may still retarget the session.
pub const CLAUDE_PROJECT_DIR_ENV: &str = "CLAUDE_PROJECT_DIR";

/// Test-only permit that allows `CLAUDE_PROJECT_DIR` consultation.
///
/// Under `__test-internals` (cargo test / integration suite) the suite ignores an
/// inherited `CLAUDE_PROJECT_DIR` so discovery never binds a foreign Claude
/// checkout. Deliberate tests that exercise the env hold this permit for the
/// duration of their env mutation.
#[cfg(feature = "__test-internals")]
static CLAUDE_PROJECT_DIR_TEST_PERMIT: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

/// RAII permit for deliberate `CLAUDE_PROJECT_DIR` tests.
#[cfg(feature = "__test-internals")]
pub struct ClaudeProjectDirTestPermit;

#[cfg(feature = "__test-internals")]
impl ClaudeProjectDirTestPermit {
    /// Allow `claude_project_dir_start` to read the env until this permit drops.
    pub fn enter() -> Self {
        CLAUDE_PROJECT_DIR_TEST_PERMIT.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

#[cfg(feature = "__test-internals")]
impl Drop for ClaudeProjectDirTestPermit {
    fn drop(&mut self) {
        CLAUDE_PROJECT_DIR_TEST_PERMIT.fetch_sub(1, Ordering::SeqCst);
    }
}

enum WorkspaceRootEnvResolution {
    AbsentOrRecoverable,
    Resolved(PathBuf),
    UnsupportedEncoding,
}

/// Walk upward from the current working directory, looking for a `.git` directory.
/// Returns `None` if no git root is found and the cwd is a forbidden directory.
///
/// A non-empty `SYMFORGE_WORKSPACE_ROOT` env var takes priority over CWD-based
/// discovery (TR-03): it names the workspace for a launcher whose CWD is
/// otherwise useless. It is
/// still validated through the SAME `is_forbidden_root` guard as CWD discovery,
/// so the override can never widen the trust boundary. Missing, non-directory,
/// or sensitive/broad paths remain recoverable and fall back to CWD. A present
/// native path that cannot be represented losslessly as UTF-8 is terminal:
/// falling back would silently replace explicit operator authority with another
/// workspace.
///
/// After that override, the `.git` walk starts at `CLAUDE_PROJECT_DIR` (exported
/// by Claude Code) when it names an existing directory, else at the process CWD.
/// A start that yields no usable root falls through to the CWD walk.
pub fn find_project_root() -> Option<PathBuf> {
    match workspace_root_env_resolution() {
        WorkspaceRootEnvResolution::Resolved(root) => return Some(root),
        WorkspaceRootEnvResolution::UnsupportedEncoding => return None,
        WorkspaceRootEnvResolution::AbsentOrRecoverable => {}
    }
    if let Some(start) = claude_project_dir_start()
        && let Some(root) = root_from_walk(&start, RootCandidateSource::ClaudeProjectDir, true)
    {
        return Some(root);
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // #1118: an auto-bound launch cwd must be (inside) a git checkout root.
    // A plain folder is not indexed/hidden-pinned just because a connector
    // started there; explicit index_folder and SYMFORGE_WORKSPACE_ROOT still
    // bind plain folders.
    root_from_walk(&cwd, RootCandidateSource::LaunchCwd, false)
}

/// Blank an inherited `CLAUDE_PROJECT_DIR` once under the test door.
///
/// Deliberate tests hold [`ClaudeProjectDirTestPermit`] before setting the env,
/// so this Once either already ran (harmless) or never runs for them.
#[cfg(feature = "__test-internals")]
#[allow(unsafe_code)] // test-isolation blank of inherited CLAUDE_PROJECT_DIR
fn blank_inherited_claude_project_dir_once() {
    use std::sync::Once;
    static BLANK_INHERITED: Once = Once::new();
    BLANK_INHERITED.call_once(|| {
        // SAFETY: cargo test runs env-mutating suites with `--test-threads=1`;
        // this Once fires only while no deliberate permit is held.
        unsafe {
            std::env::remove_var(CLAUDE_PROJECT_DIR_ENV);
        }
    });
}

/// `CLAUDE_PROJECT_DIR` as a walk start, or `None` when it is unset, blank, not
/// UTF-8, or not an existing directory. Every `None` falls through to the CWD
/// walk: this is a hint about where the walk begins, never an operator override,
/// so a bad value must not refuse discovery the way `SYMFORGE_WORKSPACE_ROOT` does.
fn claude_project_dir_start() -> Option<PathBuf> {
    // Test isolation (Task C): cargo-test builds enable `__test-internals` and
    // must not inherit a shell's CLAUDE_PROJECT_DIR (Claude Code exports it into
    // MCP sessions; the same shell then runs the suite). Without a deliberate
    // permit the env is blanked once and ignored so roots stay in temp dirs /
    // the test CWD. Production builds never enable `__test-internals`, so the
    // resolution path below is unchanged for non-test binaries.
    #[cfg(feature = "__test-internals")]
    {
        if CLAUDE_PROJECT_DIR_TEST_PERMIT.load(Ordering::SeqCst) == 0 {
            blank_inherited_claude_project_dir_once();
            return None;
        }
    }
    let raw = std::env::var_os(CLAUDE_PROJECT_DIR_ENV)?;
    if raw.to_str().is_none_or(|value| value.trim().is_empty()) {
        return None;
    }
    let path = PathBuf::from(raw);
    path.is_dir().then_some(path)
}

/// Walk upward from `start` for a `.git` directory. When none is found,
/// fall back to `start` itself (labelled `fallback_source`) only if
/// `allow_plain_fallback` is true; launch-CWD discovery passes false (#1118).
///
/// Try to find a git root first (scoped by repo boundary), BUT run the same
/// sensitive/forbidden guard on the discovered `.git` root that the fallback
/// uses. A `.git` planted at a sensitive ancestor (e.g. `git init` in
/// `C:\Users\<name>` or a malicious `/etc/.git`) must NOT be selected and
/// indexed unguarded: it is refused, not indexed.
fn root_from_walk(
    start: &Path,
    fallback_source: RootCandidateSource,
    allow_plain_fallback: bool,
) -> Option<PathBuf> {
    let mut current = start.to_path_buf();
    loop {
        if current.join(".git").exists() {
            return validate_workspace_candidate(
                &current,
                "git ancestor",
                RootCandidateSource::GitAncestor,
            );
        }
        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => break,
        }
    }

    // No git root found: launch-CWD discovery refuses plain folders (#1118);
    // an explicit CLAUDE_PROJECT_DIR hint keeps its documented self fallback.
    if allow_plain_fallback {
        validate_workspace_candidate(start, "walk start", fallback_source)
    } else {
        None
    }
}

/// Walk up from `start` looking for a `.git`-bearing ancestor STRICTLY ABOVE
/// `start` (the directory itself is not considered). Returns the first such
/// non-forbidden ancestor, or `None` when there is no wider git root.
///
/// Used by `index_folder` to warn (without retargeting) when a caller indexes a
/// subfolder of a git repo, which shifts the path namespace off the repo root.
pub(crate) fn git_root_above(start: &Path) -> Option<PathBuf> {
    let mut current = start.parent()?.to_path_buf();
    loop {
        if current.join(".git").exists() && !is_forbidden_root(&current) {
            return Some(current);
        }
        current = current.parent()?.to_path_buf();
    }
}

/// Resolve and validate the `SYMFORGE_WORKSPACE_ROOT` cold-start override.
///
/// Returns `Some(root)` only when the env var is set to a non-empty path that
/// exists, is a directory, and passes the SAME `is_forbidden_root` guard used by
/// CWD-based discovery — so the override can never index a sensitive or overly
/// broad tree. Recoverable failures return `None` and let `find_project_root`
/// fall back to its normal CWD walk. Unsupported native path encoding is kept
/// as an authoritative refusal so discovery cannot silently bind another root.
///
/// Public so the per-connection retarget gate
/// (`SymForgeServer::bind_workspace_from_client_roots`, feature 012 D4-A) can ask
/// "did the bound root come from the env override?" — when it did, `env > roots`
/// precedence requires the env decision to win and client-roots retarget is
/// skipped; when it did not, the bound root came from the CWD walk and declared
/// client roots are allowed to retarget the session (`roots > CWD`).
pub fn workspace_root_env_override() -> Option<PathBuf> {
    match workspace_root_env_resolution() {
        WorkspaceRootEnvResolution::Resolved(root) => Some(root),
        WorkspaceRootEnvResolution::AbsentOrRecoverable
        | WorkspaceRootEnvResolution::UnsupportedEncoding => None,
    }
}

/// Whether a configured environment root must prevent CWD/client-root fallback.
///
/// A valid override is authoritative by precedence. A present non-UTF-8 root is
/// also authoritative, but refused: treating it as absent would select a
/// different workspace than the operator named.
pub fn workspace_root_env_is_authoritative() -> bool {
    matches!(
        workspace_root_env_resolution(),
        WorkspaceRootEnvResolution::Resolved(_) | WorkspaceRootEnvResolution::UnsupportedEncoding
    )
}

fn workspace_root_env_resolution() -> WorkspaceRootEnvResolution {
    let Some(raw) = std::env::var_os(WORKSPACE_ROOT_ENV) else {
        return WorkspaceRootEnvResolution::AbsentOrRecoverable;
    };
    if raw.is_empty() || raw.to_str().is_some_and(|value| value.trim().is_empty()) {
        return WorkspaceRootEnvResolution::AbsentOrRecoverable;
    }

    match resolve_root_candidate(
        Path::new(&raw),
        RootCandidateSource::WorkspaceEnvironment,
        RootRequestMode::Automatic,
    ) {
        RootResolution::Bound(binding) => {
            WorkspaceRootEnvResolution::Resolved(binding.canonical_root)
        }
        RootResolution::Unbound {
            reason: UnboundReason::Refused(RootRefusalReason::UnsupportedPathEncoding),
            ..
        } => WorkspaceRootEnvResolution::UnsupportedEncoding,
        RootResolution::Unbound { .. } => WorkspaceRootEnvResolution::AbsentOrRecoverable,
    }
}

#[cfg(windows)]
pub(crate) fn is_device_or_special_namespace(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;

    let mut native: Vec<u16> = path.as_os_str().encode_wide().collect();
    for unit in &mut native {
        if (*unit >= b'A' as u16) && (*unit <= b'Z' as u16) {
            *unit += (b'a' - b'A') as u16;
        }
    }
    let starts_with = |prefix: &str| {
        let prefix: Vec<u16> = prefix.encode_utf16().collect();
        native.starts_with(&prefix)
    };

    starts_with(r"\\.\")
        || starts_with(r"\\?\globalroot\")
        || starts_with(r"\\?\device\")
        || starts_with(r"\device\")
        || starts_with(r"\??\")
}

#[cfg(unix)]
pub(crate) fn is_device_or_special_namespace(path: &Path) -> bool {
    let mut components = path.components();
    if !matches!(components.next(), Some(std::path::Component::RootDir)) {
        return false;
    }
    matches!(
        components.next(),
        Some(std::path::Component::Normal(component))
            if component == "dev" || component == "proc" || component == "sys"
    )
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn is_device_or_special_namespace(_path: &Path) -> bool {
    false
}

#[cfg(unix)]
fn is_special_filesystem_entry(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;

    std::fs::metadata(path).is_ok_and(|metadata| {
        let kind = metadata.file_type();
        kind.is_block_device() || kind.is_char_device() || kind.is_fifo() || kind.is_socket()
    })
}

#[cfg(not(unix))]
fn is_special_filesystem_entry(_path: &Path) -> bool {
    false
}

/// Resolve one declared source root without selecting or touching project state.
pub fn resolve_root_candidate(
    candidate: &Path,
    source: RootCandidateSource,
    mode: RootRequestMode,
) -> RootResolution {
    resolve_root_candidate_with(
        candidate,
        source,
        mode,
        |path| path.is_dir(),
        |path| path.canonicalize(),
    )
}

fn resolve_root_candidate_with<D, C>(
    candidate: &Path,
    source: RootCandidateSource,
    mode: RootRequestMode,
    is_directory: D,
    canonicalize: C,
) -> RootResolution
where
    D: Fn(&Path) -> bool,
    C: Fn(&Path) -> std::io::Result<PathBuf>,
{
    let safe_path_id = || {
        format!(
            "path-{}",
            crate::hash::digest_hex(&native_path_identity_bytes(candidate))
        )
    };
    let unbound = |reason| RootResolution::Unbound {
        rejected_source: Some(source),
        reason: UnboundReason::Refused(reason),
        safe_path_id: Some(safe_path_id()),
    };

    // First, and string-only: a UNC root must be refused before any filesystem
    // call can wait on a remote host.
    if crate::paths::is_network_path(candidate) {
        return unbound(RootRefusalReason::NetworkPath);
    }
    if is_device_or_special_namespace(candidate) || is_special_filesystem_entry(candidate) {
        return unbound(RootRefusalReason::DeviceOrSpecialNamespace);
    }
    // Checked on both spellings and never overridable: no explicit authority
    // turns a credential store into a project.
    if crate::paths::is_credential_directory_path(candidate) {
        return unbound(RootRefusalReason::CredentialDirectory);
    }

    let raw_is_protected =
        crate::paths::is_sensitive_path(candidate) || is_forbidden_root(candidate);
    if raw_is_protected
        && !matches!(
            mode,
            RootRequestMode::ExplicitIndexFolder {
                allow_protected_root: true
            }
        )
    {
        return unbound(RootRefusalReason::ProtectedRootRequiresExplicitOverride);
    }
    if !is_directory(candidate) {
        return unbound(RootRefusalReason::MissingOrNotDirectory);
    }
    let canonical_root = match canonicalize(candidate) {
        Ok(root) => root,
        Err(_) => return unbound(RootRefusalReason::CanonicalizationFailed),
    };
    if crate::paths::is_network_path(&canonical_root) {
        return unbound(RootRefusalReason::NetworkPath);
    }
    // Every shipped protocol and persisted root record is UTF-8. A lossy
    // conversion would turn a distinct native path into another project's
    // identity, so reject it before indexing, publication, or state placement.
    if canonical_root.to_str().is_none() {
        return unbound(RootRefusalReason::UnsupportedPathEncoding);
    }
    if is_device_or_special_namespace(&canonical_root)
        || is_special_filesystem_entry(&canonical_root)
    {
        return unbound(RootRefusalReason::DeviceOrSpecialNamespace);
    }
    if crate::paths::is_credential_directory_path(&canonical_root) {
        return unbound(RootRefusalReason::CredentialDirectory);
    }
    let canonical_is_protected =
        crate::paths::is_sensitive_path(&canonical_root) || is_forbidden_root(&canonical_root);
    let class = if raw_is_protected || canonical_is_protected {
        RootClass::Protected
    } else {
        RootClass::Normal
    };

    let access_mode = match (class, mode) {
        (
            RootClass::Protected,
            RootRequestMode::ExplicitIndexFolder {
                allow_protected_root: true,
            },
        ) => SourceAccessMode::ExplicitProtected,
        (RootClass::Protected, _) => {
            return unbound(RootRefusalReason::ProtectedRootRequiresExplicitOverride);
        }
        (RootClass::Normal, _) => SourceAccessMode::NormalProject,
        (RootClass::NeverIndexable, _) => unreachable!("terminal roots return before binding"),
    };
    RootResolution::Bound(RootBinding {
        source,
        root_id: project_id_for_canonical_root(&canonical_root),
        canonical_root,
        access_mode,
    })
}

/// Derive the daemon/catalog identity for an already-canonical source root.
///
/// Keep this in the root-resolution layer so every consumer uses the same
/// platform-equivalence rule and cannot disagree about the user-local state
/// directory for one binding.
pub(crate) fn project_id_for_canonical_root(canonical_root: &Path) -> ProjectId {
    #[cfg(windows)]
    let platform_domain: &[u8] = b"windows";
    #[cfg(unix)]
    let platform_domain: &[u8] = b"unix";
    #[cfg(not(any(windows, unix)))]
    let platform_domain: &[u8] = b"other";
    let root_identity = canonical_root_identity_bytes(canonical_root);
    let mut digest_input = Vec::with_capacity(48 + root_identity.len());
    digest_input.extend_from_slice(b"symforge.project-state-root\0v1\0");
    digest_input.extend_from_slice(platform_domain);
    digest_input.push(0);
    digest_input.extend_from_slice(&(root_identity.len() as u64).to_le_bytes());
    digest_input.extend_from_slice(&root_identity);

    ProjectId(format!(
        "project-v1-{}",
        crate::hash::digest_hex(&digest_input)
    ))
}

#[cfg(windows)]
fn canonical_root_identity_bytes(canonical_root: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;

    // `Path::canonicalize` returns a verbatim `\\?\` path on Windows while
    // `dunce::canonicalize` deliberately returns the equivalent ordinary form.
    // Project identity must describe the directory, not which canonicalizer a
    // caller used, or binding and persistence can disagree about one root.
    let canonical_root = dunce::simplified(canonical_root);
    let mut identity = Vec::new();
    for decoded in std::char::decode_utf16(canonical_root.as_os_str().encode_wide()) {
        match decoded {
            Ok(character) => {
                let character = if character == '/' { '\\' } else { character };
                for folded in character.to_lowercase() {
                    identity.push(0);
                    identity.extend_from_slice(&u32::from(folded).to_le_bytes());
                }
            }
            Err(unpaired) => {
                identity.push(1);
                identity.extend_from_slice(&unpaired.unpaired_surrogate().to_le_bytes());
            }
        }
    }
    identity
}

#[cfg(not(windows))]
fn canonical_root_identity_bytes(canonical_root: &Path) -> Vec<u8> {
    native_path_identity_bytes(canonical_root)
}

pub(crate) fn resolve_state_placement_with<F>(
    binding: &RootBinding,
    user_local_directory: Option<PathBuf>,
    mut prepare: F,
) -> StatePlacement
where
    F: FnMut(&Path) -> std::result::Result<(), AccessErrorKind>,
{
    let mut failures = Vec::new();
    let user_reason = if binding.access_mode == SourceAccessMode::ExplicitProtected {
        UserLocalPlacementReason::ExplicitProtected
    } else {
        let project_directory = binding.canonical_root.join(".symforge");
        let project_placement = prepare_state_directory_with(&project_directory, &mut prepare)
            .and_then(|()| {
                let empty_ignore = std::fs::symlink_metadata(project_directory.join(".gitignore"))
                    .is_ok_and(|metadata| metadata.is_file() && metadata.len() == 0);
                if empty_ignore
                    && !crate::live_index::persist::project_local_snapshot_paths_are_git_hidden(
                        &project_directory,
                    )
                {
                    Err(AccessErrorKind::InvalidData)
                } else {
                    Ok(())
                }
            });
        match project_placement {
            Ok(()) => {
                return StatePlacement::ProjectLocal {
                    directory: crate::domain::ProjectStateDir::new(project_directory),
                };
            }
            Err(safe_reason) => {
                failures.push(StateFailure {
                    location: StateLocationKind::ProjectLocal,
                    safe_reason,
                });
                UserLocalPlacementReason::ProjectLocalUnavailable { safe_reason }
            }
        }
    };

    if let Some(directory) = user_local_directory {
        match prepare_state_directory_with(&directory, &mut prepare) {
            Ok(()) => {
                return StatePlacement::UserLocal {
                    directory: crate::domain::ProjectStateDir::new(directory),
                    root_id: binding.root_id.clone(),
                    reason: user_reason,
                };
            }
            Err(safe_reason) => failures.push(StateFailure {
                location: StateLocationKind::UserLocal,
                safe_reason,
            }),
        }
    } else {
        failures.push(StateFailure {
            location: StateLocationKind::UserLocal,
            safe_reason: AccessErrorKind::NotFound,
        });
    }
    StatePlacement::MemoryOnly { failures }
}

fn prepare_state_directory_with<F>(
    directory: &Path,
    prepare: &mut F,
) -> std::result::Result<(), AccessErrorKind>
where
    F: FnMut(&Path) -> std::result::Result<(), AccessErrorKind>,
{
    match std::fs::symlink_metadata(directory) {
        Ok(metadata) => {
            if crate::paths::state_directory_metadata_is_unsafe(&metadata) {
                return Err(AccessErrorKind::InvalidData);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(crate::discovery::os_response::stored_kind_of(&error)),
    }

    prepare(directory)?;

    let metadata = std::fs::symlink_metadata(directory)
        .map_err(|error| crate::discovery::os_response::stored_kind_of(&error))?;
    if crate::paths::state_directory_metadata_is_unsafe(&metadata) {
        Err(AccessErrorKind::InvalidData)
    } else {
        Ok(())
    }
}

pub fn resolve_state_placement(binding: &RootBinding) -> StatePlacement {
    let user_local_directory = crate::paths::resolve_user_local_project_state_base()
        .ok()
        .map(|base| base.join("projects").join(&binding.root_id.0));
    resolve_state_placement_with(binding, user_local_directory, |directory| {
        std::fs::create_dir_all(directory)
            .map_err(|error| crate::discovery::os_response::stored_kind_of(&error))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| crate::discovery::os_response::stored_kind_of(&error))?;
        }
        Ok(())
    })
}

/// Validate a workspace-root candidate through the SAME guard chain used by
/// `SYMFORGE_WORKSPACE_ROOT` and CWD discovery: it must be an existing directory
/// that passes [`is_forbidden_root`]. Returns `Some(path)` only when both hold;
/// any failure logs (tagged with `source` for diagnosis) and returns `None`.
///
/// This is the single shared gate so that no workspace-resolution path — env
/// override, MCP client roots, or CWD walk — can ever widen the trust boundary.
fn validate_workspace_candidate(
    candidate: &Path,
    source: &str,
    candidate_source: RootCandidateSource,
) -> Option<PathBuf> {
    match resolve_root_candidate(candidate, candidate_source, RootRequestMode::Automatic) {
        RootResolution::Bound(binding) => Some(binding.canonical_root),
        RootResolution::Unbound {
            reason,
            safe_path_id,
            ..
        } => {
            let reason = match reason {
                UnboundReason::NoCandidateDeclared => "no_candidate_declared",
                UnboundReason::Refused(reason) => reason.code(),
            };
            tracing::warn!(
                safe_path_id = safe_path_id.as_deref().unwrap_or("path-unavailable"),
                reason,
                "ignoring {source}: workspace root refused"
            );
            None
        }
    }
}

/// Decode `%XX` percent-escapes in a URI path segment back to raw bytes, then
/// interpret the result as UTF-8. Returns `None` only when an escape is
/// malformed; un-escaped input passes through unchanged. Kept dependency-free
/// so it compiles in the engine-only `embed` build (where `url`/`reqwest` are
/// absent).
pub(crate) fn percent_decode_path(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = bytes.get(i + 1).copied()?;
            let lo = bytes.get(i + 2).copied()?;
            let decode = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            out.push(decode(hi)? << 4 | decode(lo)?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Convert an MCP `roots/list` URI into a filesystem path.
///
/// MCP roots arrive as `file://` URIs (per spec) but lenient clients may send a
/// bare path. Returns `None` for empty input or a non-`file` scheme (e.g. an
/// `http://` root we cannot index locally). Parsing is dependency-free so it
/// compiles in the engine-only `embed` build (no `url`/`reqwest`): the `file://`
/// authority and a leading slash before a Windows drive letter
/// (`file:///C:/proj`) are stripped, and `%XX` escapes are decoded. A raw
/// (non-URI) path is accepted verbatim for lenient clients.
pub fn parse_root_uri(uri: &str) -> Option<PathBuf> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Non-`file` scheme (http/https/...) is not a local path. Detect a generic
    // `scheme://` prefix; only `file` proceeds.
    if let Some(scheme_end) = trimmed.find("://") {
        let scheme = &trimmed[..scheme_end];
        if !scheme.eq_ignore_ascii_case("file") {
            // A scheme that is not `file` cannot be a local workspace root.
            // Reject rather than guess.
            if scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
            {
                return None;
            }
        }
    }

    // Strip a `file://<authority>` prefix if present. The authority is empty for
    // the common `file:///path` form; a non-empty authority (`file://host/path`)
    // is treated as a UNC-style or remote host we cannot index, so it is dropped
    // to the path component only when the authority is `localhost`/empty.
    let rest = if let Some(after) = trimmed.strip_prefix("file://") {
        // `after` is `<authority><path>`; the path begins at the first `/`.
        let idx = after.find('/')?;
        let authority = &after[..idx];
        if authority.is_empty() || authority.eq_ignore_ascii_case("localhost") {
            &after[idx..]
        } else {
            // Remote/UNC host — not a local workspace root.
            return None;
        }
    } else {
        trimmed
    };

    let decoded = percent_decode_path(rest)?;

    // Windows drive form: `/C:/proj` -> `C:/proj`. A leading slash before a
    // `<letter>:` drive is the URI artifact, not part of the path.
    let cleaned = {
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            decoded[1..].to_string()
        } else {
            decoded
        }
    };

    Some(PathBuf::from(cleaned))
}

/// Resolve the workspace root from the three resolution sources in strict
/// precedence order, independent of process global state so it is unit-testable:
///
/// 1. `env_root` — the [`WORKSPACE_ROOT_ENV`] override (explicit operator intent).
/// 2. `root_uris` — MCP client-declared roots, in client order (the open workspace folder).
/// 3. `cwd_root` — the launch-CWD walk result from [`find_project_root`] (last resort).
///
/// Every candidate is validated through the SAME
/// [`validate_workspace_candidate`] guard, so no automatic source can push a
/// forbidden root (home dir, drive root, system path) past the trust boundary.
/// The first source that yields a usable directory wins; a forbidden or
/// unparseable candidate is skipped, not fatal.
///
/// `env_root` and `cwd_root` are passed pre-resolved (the caller owns reading
/// `WORKSPACE_ROOT_ENV` and walking the CWD). This function still validates
/// them at the final binding boundary, keeping the precedence logic testable
/// with a temp-dir fixture without trusting caller provenance.
pub fn resolve_workspace_root(
    env_root: Option<PathBuf>,
    root_uris: &[String],
    cwd_root: Option<PathBuf>,
) -> Option<PathBuf> {
    // 1. Explicit env override wins when it passes the shared binding guard.
    if let Some(candidate) = env_root
        && let Some(root) = validate_workspace_candidate(
            &candidate,
            "workspace environment root",
            RootCandidateSource::WorkspaceEnvironment,
        )
    {
        return Some(root);
    }

    // 2. MCP client roots, in order; first valid directory wins.
    for uri in root_uris {
        let Some(candidate) = parse_root_uri(uri) else {
            continue;
        };
        if let Some(root) = validate_workspace_candidate(
            &candidate,
            "MCP client root",
            RootCandidateSource::McpClientRoot,
        ) {
            return Some(root);
        }
    }

    // 3. Launch-CWD walk, revalidated at the final binding boundary.
    cwd_root.and_then(|candidate| {
        validate_workspace_candidate(
            &candidate,
            "launch CWD root",
            RootCandidateSource::LaunchCwd,
        )
    })
}

/// Returns `true` if `path` is a directory that should never be auto-indexed
/// because it would be too large or contain unrelated files.
fn is_forbidden_root(path: &Path) -> bool {
    // Canonicalize for reliable comparison (resolves symlinks, normalizes separators).
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());

    // 0. Unified trust-boundary guard. `paths::is_sensitive_path` is the SINGLE
    //    canonical guard shared with the attacker-facing index tools
    //    (`tools::index_folder`, `daemon::index_folder_for_session`,
    //    `daemon::open_project_session`). Delegating here makes the trusted
    //    launcher AT LEAST as strict as the tool surface, so the two can never
    //    drift apart again — the drift that caused the original daemon bypass.
    //    The launcher-specific rules below (running-user `$HOME`, WSL probe)
    //    remain as additional, narrower checks on top of this shared floor.
    if crate::paths::is_sensitive_path(&path) {
        return true;
    }

    // 1. Drive roots: C:\, D:\, /, etc.
    if path.parent().is_none() {
        return true;
    }

    // 2. Windows drive roots that have a parent but are still just "C:\"
    #[cfg(target_os = "windows")]
    {
        let path_str = path.to_string_lossy();
        if path_str.len() <= 7 && path_str.ends_with('\\') {
            return true;
        }
    }

    // 3. User home directories.
    if let Some(home) = home_dir() {
        let home = home.canonicalize().unwrap_or(home);
        if path == home {
            return true;
        }
    }

    // 4a. System directory names — always forbidden anywhere.
    //     These are unambiguous: a directory literally named `system32`
    //     or `node_modules` is virtually never a project root.
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_lowercase();
        const SYSTEM_NAMES: &[&str] = &[
            "windows",
            "system32",
            "program files",
            "program files (x86)",
            "programdata",
            "node_modules",
            ".npm",
            ".cargo",
        ];
        if SYSTEM_NAMES.contains(&lower.as_str()) {
            return true;
        }
    }

    // 4b. Top-level container names — forbidden only when sitting directly
    //     under a filesystem root or drive root. A legitimate project named
    //     `tmp` or `var` deeper in the tree is allowed.
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_lowercase();
        const CONTAINER_NAMES: &[&str] = &["users", "home", "tmp", "temp", "var", "appdata"];
        if CONTAINER_NAMES.contains(&lower.as_str())
            && path
                .parent()
                .map(|p| {
                    // Parent is a drive root or filesystem root → forbid.
                    p.parent().is_none() || {
                        #[cfg(target_os = "windows")]
                        {
                            let pstr = p.to_string_lossy();
                            pstr.len() <= 7 && pstr.ends_with('\\')
                        }
                        #[cfg(not(target_os = "windows"))]
                        {
                            false
                        }
                    }
                })
                .unwrap_or(false)
        {
            return true;
        }
    }

    // 4c. WSL DrvFs Windows-profile / drive-root guard (Linux only).
    //     Under WSL, Windows drives mount at /mnt/<drive> (default automount root)
    //     and the Windows user profile surfaces at /mnt/<drive>/Users/<name>. None
    //     of the rules above catch this: $HOME is the Linux home (/home/<user>), so
    //     the home-based guards never match, and the leaf-name guards never inspect
    //     the intermediate `Users` component. Auto-indexing any of these roots walks
    //     a huge tree over the slow DrvFs/9p mount and hangs the daemon.
    //
    //     We forbid the broad container roots only — NOT deep project dirs — so a
    //     non-git project kept at /mnt/c/Users/<name>/dev/proj stays auto-indexable:
    //       /mnt/<drive>                 (bare Windows drive root)
    //       /mnt/<drive>/Users           (the profile container)
    //       /mnt/<drive>/Users/<name>    (a bare profile root)
    //     A genuine git repo anywhere under these is still indexable because the
    //     `.git` fast-path in `find_project_root` returns before this gate runs.
    //
    //     Gated on an actual WSL probe so a real Linux host that merely mounts a
    //     volume at /mnt/<letter>/Users is not falsely forbidden. The `Users`
    //     segment is matched case-insensitively because DrvFs is case-insensitive
    //     but path canonicalization is case-preserving — `cd /mnt/c/users/...`
    //     reaches the identical Windows tree and must be caught too.
    #[cfg(not(target_os = "windows"))]
    {
        if is_running_under_wsl() && is_wsl_windows_container_path(&path) {
            return true;
        }
    }

    // 5. Parent-of-home: e.g. C:\Users or /home
    if let Some(home) = home_dir() {
        let home = home.canonicalize().unwrap_or(home);
        if let Some(parent) = home.parent() {
            let parent = parent
                .canonicalize()
                .unwrap_or_else(|_| parent.to_path_buf());
            if path == parent {
                return true;
            }
        }
    }

    false
}

/// Cross-platform home directory lookup.
fn home_dir() -> Option<PathBuf> {
    // std::env::home_dir is deprecated but dirs::home_dir may not be available.
    // Use environment variables directly for reliability.
    #[cfg(target_os = "windows")]
    {
        std::env::var("USERPROFILE").ok().map(PathBuf::from)
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var("HOME").ok().map(PathBuf::from)
    }
}

/// Returns `true` when running inside the Windows Subsystem for Linux.
///
/// Detected by sniffing `/proc/version` for the `microsoft` / `WSL` marker the
/// WSL kernel writes there. The result is computed once and cached, so the file
/// is read at most one time per process. Always `false` on non-Linux targets.
#[cfg(not(target_os = "windows"))]
fn is_running_under_wsl() -> bool {
    use std::sync::OnceLock;
    static IS_WSL: OnceLock<bool> = OnceLock::new();
    *IS_WSL.get_or_init(|| {
        std::fs::read_to_string("/proc/version")
            .map(|v| {
                let v = v.to_ascii_lowercase();
                v.contains("microsoft") || v.contains("wsl")
            })
            .unwrap_or(false)
    })
}

/// Pure path-shape test for the broad WSL DrvFs container roots that must never
/// be auto-indexed: the bare Windows drive mount and the Windows user-profile
/// container/root surfaced under WSL's default `/mnt/` automount.
///
/// Returns `true` for exactly:
///
/// - `/mnt/<drive>` (bare drive root)
/// - `/mnt/<drive>/Users` (profile container)
/// - `/mnt/<drive>/Users/<name>` (bare profile root)
///
/// where `<drive>` is a single ASCII letter and `Users` matches case-insensitively
/// (DrvFs is case-insensitive but canonicalization is case-preserving). Anything
/// deeper (`/mnt/<drive>/Users/<name>/...`) and any non-`Users` mount path
/// (`/mnt/<drive>/code/proj`) returns `false` and stays indexable.
///
/// Path-shape only — the caller is responsible for confirming the host is WSL.
/// Kept separate from the WSL probe so it is host-independent and unit-testable.
#[cfg(not(target_os = "windows"))]
fn is_wsl_windows_container_path(path: &Path) -> bool {
    // Lexically normalize: drop `.`, pop on `..`. A path that escapes above the
    // root via `..` is treated as non-matching rather than silently collapsing,
    // so the gate never misfires on `..`-bearing input a future caller passes.
    let mut comps: Vec<&str> = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(os) => {
                if let Some(s) = os.to_str() {
                    comps.push(s);
                }
            }
            // `..` that pops past the root means the path escapes above `/mnt`;
            // treat as non-matching rather than silently collapsing.
            std::path::Component::ParentDir if comps.pop().is_none() => return false,
            std::path::Component::ParentDir => {}
            // RootDir / CurDir / Prefix carry no addressable segment.
            _ => {}
        }
    }

    if comps.first() != Some(&"mnt") {
        return false;
    }

    let is_drive_letter =
        |s: &str| s.len() == 1 && s.chars().next().is_some_and(|c| c.is_ascii_alphabetic());

    let is_users = |s: &str| s.eq_ignore_ascii_case("Users");

    match comps.as_slice() {
        // /mnt/<drive> — bare Windows drive root.
        [_mnt, drive] => is_drive_letter(drive),
        // /mnt/<drive>/Users — the profile container.
        [_mnt, drive, users] => is_drive_letter(drive) && is_users(users),
        // /mnt/<drive>/Users/<name> — a bare profile root (exactly 4 segments).
        [_mnt, drive, users, _name] => is_drive_letter(drive) && is_users(users),
        // Bare /mnt, or deeper than a bare profile root
        // (/mnt/<drive>/Users/<name>/...), stays indexable.
        _ => false,
    }
}

/// Check if content appears to be binary.
/// Examines up to BINARY_SNIFF_BYTES of the content using three heuristics:
/// 1. NUL byte present -> binary
/// 2. UTF-8 decode failure -> binary
/// 3. >30% suspicious control bytes (excluding \t, \n, \r) -> binary
pub fn is_binary_content(content: &[u8]) -> bool {
    is_binary_content_sample(content, content.len() as u64)
}

fn is_binary_content_sample(content: &[u8], file_size: u64) -> bool {
    if content.is_empty() {
        return false;
    }
    let check_len = content.len().min(crate::domain::index::BINARY_SNIFF_BYTES);
    let window = &content[..check_len];

    // Heuristic 1: NUL byte
    if window.contains(&0) {
        return true;
    }

    // Heuristic 2: Invalid UTF-8. An INCOMPLETE multibyte sequence at the end
    // of a TRUNCATED window is a sampling artifact (the cut landed mid-char),
    // not binary evidence — `error_len() == None` means "unexpected end of
    // data", and more bytes exist beyond the window to complete the sequence.
    // (Dogfood 2026-07-11: the 8KB cut split a `─` in src/protocol/tools.rs
    // at byte 8190 and demoted 1.1 MB of pure-UTF-8 Rust to Tier 2 "binary".)
    if let Err(error) = std::str::from_utf8(window) {
        let boundary_cut = error.error_len().is_none() && (check_len as u64) < file_size;
        if !boundary_cut {
            return true;
        }
    }

    // Heuristic 3: High control byte ratio
    // Control bytes: 0x01-0x08, 0x0E-0x1F, 0x7F
    // Excludes common text controls: \t (0x09), \n (0x0A), \r (0x0D)
    let suspicious_controls = window
        .iter()
        .filter(|&&b| matches!(b, 0x01..=0x08 | 0x0E..=0x1F | 0x7F))
        .count();
    let ratio = suspicious_controls as f64 / window.len() as f64;
    ratio > 0.30
}

use crate::domain::index::{
    AdmissionDecision, AdmissionTier, HARD_SKIP_BYTES, METADATA_ONLY_BYTES, SkipReason,
};

/// Shared PATH+SIZE admission tiers (Feature 020 L-R10/L-G04 parity).
///
/// Returns the `MetadataOnlyReason` a `(path, size)` pair earns from the
/// dependency-lockfile basename, denylisted-extension, and language-aware oversize
/// thresholds — the exact tiers `classify_admission` applies on disk — or `None`
/// when the pair clears them all. Content-dependent tiers (binary sniff, secret
/// scan, LFS pointer) are NOT decided here; the caller runs those on bytes.
///
/// Both the filesystem scout (`classify_admission`) and the local-ref-blob scout
/// (`classify_ref_blob` in `live_index::local_ref_scout`) route through THIS one
/// function, so an identical `(path, size)` withholds identically regardless of
/// origin — one home, no copy to drift (the L-R10/L-G04 root cause of finding D1).
pub fn path_admission_reason(path: &Path, size: u64) -> Option<MetadataOnlyReason> {
    use crate::domain::index::{
        METADATA_ONLY_CODE_BYTES, is_denylisted_extension, is_dependency_lockfile,
    };

    // Dependency lockfiles (exact basename) before the size tier, so a >1 MiB
    // lockfile still reports `Lockfile` rather than `OversizedData`.
    if is_dependency_lockfile(path) {
        return Some(MetadataOnlyReason::Lockfile);
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str())
        && is_denylisted_extension(ext)
    {
        return Some(MetadataOnlyReason::GeneratedOrVendor);
    }
    // Code languages get the larger 4 MiB threshold; data/markup keep 1 MiB.
    let size_threshold = path
        .extension()
        .and_then(|e| e.to_str())
        .and_then(crate::domain::LanguageId::from_extension)
        .filter(crate::domain::LanguageId::is_code_language)
        .map_or(METADATA_ONLY_BYTES, |_| METADATA_ONLY_CODE_BYTES);
    if size > size_threshold {
        return Some(MetadataOnlyReason::OversizedData);
    }
    None
}

/// Classify a file's admission tier. Returns AdmissionDecision with both tier and reason.
///
/// Precedence (first match wins):
/// 1. Hard-skip size ceiling (>100MB) → Tier 3
/// 2. Dependency lockfile (exact basename) → Tier 2
/// 3. Extension denylist → Tier 2
/// 4. Metadata-only size threshold (1MB data / 4MB code) → Tier 2
/// 5. Binary sniff (null bytes in first 8KB) → Tier 2
/// 6. All else → Tier 1
///
/// Tiers 2–4 (the PATH+SIZE decision) live in `path_admission_reason`, shared
/// with the local-ref-blob scout so both origins withhold identically (L-R10/
/// L-G04, finding D1).
pub fn classify_admission(
    path: &std::path::Path,
    file_size: u64,
    content_sample: Option<&[u8]>,
) -> AdmissionDecision {
    if file_size > HARD_SKIP_BYTES {
        return AdmissionDecision::skip(AdmissionTier::HardSkip, SkipReason::SizeCeiling);
    }
    // Shared PATH+SIZE tiers (lockfile / denylisted extension / oversize). One
    // home, so the filesystem scout and the ref-blob scout cannot drift.
    if let Some(reason) = path_admission_reason(path, file_size) {
        let skip = match reason {
            MetadataOnlyReason::Lockfile => SkipReason::DependencyLockfile,
            MetadataOnlyReason::OversizedData => SkipReason::SizeThreshold,
            // `path_admission_reason` returns only Lockfile / OversizedData /
            // GeneratedOrVendor; the denylisted extension is the sole remainder.
            _ => SkipReason::DenylistedExtension,
        };
        return AdmissionDecision::skip(AdmissionTier::MetadataOnly, skip);
    }
    if let Some(content) = content_sample
        && is_binary_content_sample(content, file_size)
    {
        return AdmissionDecision::skip(AdmissionTier::MetadataOnly, SkipReason::BinaryContent);
    }
    AdmissionDecision::normal()
}

/// SF-004 / SF-012: reconcile a `classify_admission` result for a file whose
/// extension maps to no supported tree-sitter grammar.
///
/// `classify_admission` only inspects size / denylist / binary content — it has
/// no concept of language recognition, so a small, non-binary, non-denylisted
/// file with an unknown extension (`.tcl`, `.sh`, `.m`, `.eex`, extensionless
/// `LICENSE`/`Makefile`, …) comes back `AdmissionTier::Normal`. But the parser
/// cannot extract symbols from it, so storing a `Normal` decision is
/// self-contradictory: such records were silently dropped by `tier_counts`
/// (the `Normal => {}` arm) and minted a false "File not found" in
/// `get_file_context`.
///
/// This helper is the single place that maps that "Normal but unparseable"
/// state onto an honest `Tier-2 metadata-only / UnsupportedLanguage` decision.
/// A non-`Normal` decision (real size/denylist/binary skip) is returned
/// unchanged, so this never overrides a more specific reason. Callers invoke it
/// ONLY on the no-recognized-language branch, so a `Normal` input here always
/// means "unparseable language", never "Tier-1 source".
pub fn unsupported_language_decision(decision: AdmissionDecision) -> AdmissionDecision {
    if decision.tier == AdmissionTier::Normal {
        AdmissionDecision::skip(AdmissionTier::MetadataOnly, SkipReason::UnsupportedLanguage)
    } else {
        decision
    }
}

/// Env var gating the SF-009 opt-in "exclude untracked" admission policy.
/// Default OFF — when unset (or set to anything other than a truthy value) the
/// index admits files exactly as before, so admission defaults are unchanged.
pub const EXCLUDE_UNTRACKED_ENV: &str = "SYMFORGE_EXCLUDE_UNTRACKED";

/// Returns `true` when the opt-in `SYMFORGE_EXCLUDE_UNTRACKED` policy is enabled.
///
/// Accepts the usual truthy spellings (`1`, `true`, `yes`, `on`,
/// case-insensitive). Anything else — including unset — is treated as OFF, so
/// the default is a strict no-op. This gate is the ONLY thing that can demote a
/// recognized-extension file to Tier-2 on the basis of git-tracking; with it
/// off, the admission gate behaves identically to before SF-009.
pub fn exclude_untracked_enabled() -> bool {
    std::env::var(EXCLUDE_UNTRACKED_ENV)
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
}

/// Compute the set of git-tracked relative paths (forward-slash normalized) for
/// the repository containing `root`, for the SF-009 exclude-untracked policy.
///
/// **Fails open to `None`** when the policy is disabled, when no git repository
/// is discoverable, or when the git index cannot be read. A `None` result means
/// "do not demote anything" — never "treat every file as untracked". An empty
/// tracked set (readable but empty index) also yields `None` for the same
/// reason, so a freshly `git init`-ed tree does not demote every source file.
///
/// Uses the git index (`git ls-files` semantics) via [`crate::git::GitRepo`],
/// NOT the `ignore` crate — the `ignore` crate models gitignore rules but has no
/// concept of which files are tracked.
pub fn tracked_path_set_for_exclusion(root: &Path) -> Option<std::collections::HashSet<String>> {
    if !exclude_untracked_enabled() {
        return None;
    }
    let git_repo = crate::git::GitRepo::open(root).ok()?;
    let tracked = git_repo.tracked_paths().ok()?;
    if tracked.is_empty() {
        return None;
    }
    Some(tracked.into_iter().collect())
}

/// SF-012(B): git-tracked path set used to RESCUE source files the repo-root
/// build-dir heuristic (`is_under_repo_root_build_dir`) would otherwise skip.
///
/// Unlike [`tracked_path_set_for_exclusion`] this is NOT env-gated: build output
/// is never git-tracked, so a tracked path matching `target-<alnum>` (e.g.
/// tokio's `target-specs/`) is real source, not a build artifact, and must be
/// admitted. **Fails open to `None`** (heuristic decides alone) when no git repo
/// is discoverable, the index cannot be read, or the tracked set is empty — so a
/// non-git tree keeps the conservative build-dir skip exactly as before.
fn tracked_path_set_for_build_dir_rescue(root: &Path) -> Option<std::collections::HashSet<String>> {
    let git_repo = crate::git::GitRepo::open(root).ok()?;
    let tracked = git_repo.tracked_paths().ok()?;
    if tracked.is_empty() {
        return None;
    }
    Some(tracked.into_iter().collect())
}

/// Env var opting back INTO full indexing of untracked generated-output
/// directories (F5). Default OFF — when unset, files under an untracked
/// directory matching [`is_generated_output_dir_name`] are demoted to Tier-2
/// metadata-only. Set to a truthy value (`1`, `true`, `yes`, `on`) to restore
/// the previous behavior (full Tier-1 admission).
pub const INDEX_GENERATED_OUTPUT_ENV: &str = "SYMFORGE_INDEX_GENERATED_OUTPUT";

/// Returns `true` when the operator opted back into indexing untracked
/// generated-output dirs. Same truthy spellings as [`exclude_untracked_enabled`].
fn index_generated_output_enabled() -> bool {
    std::env::var(INDEX_GENERATED_OUTPUT_ENV)
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
}

/// Conservative name heuristic for machine-generated output directories.
///
/// Deliberately small: only names that are overwhelmingly build/cache output in
/// practice (`dist`, `build`, `out`, `output`, `cache`, `.cache`, `generated`,
/// `*-out`, `*-output`). False positives are bounded by the tracked-file guard
/// in [`untracked_generated_output_demotions`]: a dir with ANY tracked file
/// beneath it is never demoted.
pub fn is_generated_output_dir_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(
        n.as_str(),
        "dist" | "build" | "out" | "output" | "cache" | ".cache" | "generated"
    ) || n.ends_with("-out")
        || n.ends_with("-output")
}

/// F5: compute the set of discovered file paths to demote to Tier-2 because
/// they live under an UNTRACKED generated-output directory.
///
/// Field-report motivation: a single untracked (not gitignored) JSON cache dump
/// (`graphify-out/cache`, 963 files) contributed 86% of a 327k-symbol index.
/// Untracked dirs whose name matches [`is_generated_output_dir_name`] are
/// machine output the operator never chose to version; demote their files to
/// Tier-2 metadata-only (path stays searchable, no symbol extraction).
///
/// Conservative guarantees:
/// - A directory with ANY git-tracked file beneath it is NEVER demoted
///   (tracked = the operator chose to version it; this also preserves the
///   SF-012(B) tracked-rescue contract, e.g. a committed `frontend/dist`).
/// - Non-git trees / unreadable git index → empty set (fail open: admit,
///   exactly the current behavior).
/// - `SYMFORGE_INDEX_GENERATED_OUTPUT=1` → empty set (explicit opt-in).
pub fn untracked_generated_output_demotions(
    root: &Path,
    entries: &[DiscoveredEntry],
) -> std::collections::HashSet<String> {
    if index_generated_output_enabled() {
        return std::collections::HashSet::new();
    }
    let Some(tracked) = tracked_path_set_for_build_dir_rescue(root) else {
        return std::collections::HashSet::new();
    };
    untracked_generated_output_demotions_inner(entries, &tracked)
}

/// Shallowest DIRECTORY component (never the file name) of `relative_path`
/// matching [`is_generated_output_dir_name`]; returns the prefix up to and
/// including that component. `None` for root-level files and paths with no
/// generated-looking directory. The ONE path-shape rule shared by the bulk
/// demotion walk and the watcher single-file parity check.
fn shallowest_generated_output_prefix(relative_path: &str) -> Option<&str> {
    let (dirs, _file) = relative_path.rsplit_once('/')?;
    let mut end = 0usize;
    for comp in dirs.split('/') {
        end += comp.len();
        if is_generated_output_dir_name(comp) {
            return Some(&relative_path[..end]);
        }
        end += 1; // the '/' separator
    }
    None
}

/// F5 watcher parity: does ONE relative path fall under the untracked
/// generated-output demotion policy? Same contract as the bulk
/// [`untracked_generated_output_demotions`] walk, evaluated per event:
///
/// - no generated-looking directory component → `false` (checked FIRST, pure
///   string work, so ordinary watcher events never touch git);
/// - `SYMFORGE_INDEX_GENERATED_OUTPUT` opt-in → `false`;
/// - no git repo / unreadable index / empty tracked set → `false` (fail open,
///   exactly like the bulk walk);
/// - the file itself is tracked → `false` (operator versioned it);
/// - ANY tracked file beneath the candidate prefix → `false` (prefix-wide
///   tracked rescue);
/// - otherwise → `true` (demote to Tier-2 `GeneratedOutput`).
pub(crate) fn is_untracked_generated_output_path(root: &Path, relative_path: &str) -> bool {
    let Some(candidate) = shallowest_generated_output_prefix(relative_path) else {
        return false;
    };
    if index_generated_output_enabled() {
        return false;
    }
    let Some(tracked) = tracked_path_set_for_build_dir_rescue(root) else {
        return false;
    };
    if tracked.contains(relative_path) {
        return false;
    }
    let prefix = format!("{candidate}/");
    !tracked.iter().any(|t| t.starts_with(&prefix))
}

/// Env-free core of [`untracked_generated_output_demotions`], unit-testable
/// without process-global state.
fn untracked_generated_output_demotions_inner(
    entries: &[DiscoveredEntry],
    tracked: &std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    use std::collections::{HashMap, HashSet};

    // Candidate-dir decision cache: prefix -> has any tracked file beneath it.
    // ponytail: O(candidates * tracked) linear scans; prefix trie if this shows
    // up in load profiles.
    let mut dir_has_tracked: HashMap<String, bool> = HashMap::new();
    let mut demoted: HashSet<String> = HashSet::new();

    for entry in entries {
        let rel = entry.relative_path.as_str();
        if tracked.contains(rel) {
            continue; // tracked file: never demoted by this policy
        }
        let Some(candidate) = shallowest_generated_output_prefix(rel) else {
            continue;
        };
        let has_tracked = *dir_has_tracked
            .entry(candidate.to_string())
            .or_insert_with(|| {
                let prefix = format!("{candidate}/");
                tracked.iter().any(|t| t.starts_with(&prefix))
            });
        if !has_tracked {
            demoted.insert(entry.relative_path.clone());
        }
    }
    demoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_ignore_file_errors_make_rescout_coverage_degraded() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        std::fs::write(tmp.path().join("saved.rs"), "fn saved() {}\n").unwrap();
        std::fs::write(tmp.path().join(".ignore"), "{unclosed\n").unwrap();
        let plan = scout_repository(tmp.path()).unwrap();
        assert_eq!(plan.coverage, crate::domain::CoverageStatus::Degraded);
    }

    #[test]
    fn fallback_rule_errors_degrade_the_scout_once_per_source() {
        const CHILD_ROOT: &str = "SYMFORGE_TEST_FALLBACK_RULE_ERROR_ROOT";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            let global = root.parent().unwrap().join("global-ignore");
            let common = root.join(".git/common/info/exclude");
            assert_eq!(
                scout_repository(&root).unwrap().coverage,
                CoverageStatus::Complete
            );
            for bytes in [
                b"{unclosed\n".to_vec(),
                vec![0xff],
                vec![b'x'; REPOSITORY_EXCLUDE_MAX_BYTES as usize + 1],
            ] {
                std::fs::write(&global, &bytes).unwrap();
                std::fs::write(&common, &bytes).unwrap();
                let plan = scout_repository(&root).unwrap();
                assert_eq!(plan.coverage, CoverageStatus::Degraded);
                assert_eq!(plan.issues.len(), 2, "{:#?}", plan.issues);
            }
            std::fs::write(&global, "{unclosed\n").unwrap();
            std::fs::write(&common, "{unclosed\n").unwrap();
            std::fs::write(root.join(".ignore"), "{unclosed\n").unwrap();
            assert_eq!(scout_repository(&root).unwrap().issues.len(), 3);
            std::fs::remove_file(root.join(".ignore")).unwrap();
            for path in [&global, &common] {
                std::fs::remove_file(path).unwrap();
                std::fs::create_dir(path).unwrap();
            }
            let plan = scout_repository(&root).unwrap();
            assert_eq!(plan.coverage, CoverageStatus::Degraded);
            assert_eq!(plan.issues.len(), 2);
            for path in [&global, &common] {
                std::fs::remove_dir(path).unwrap();
            }
            assert_eq!(
                scout_repository(&root).unwrap().coverage,
                CoverageStatus::Complete
            );
            for index in 0..40 {
                create_file(&root, &format!("dir-{index}/.ignore"), "{unclosed\n");
            }
            let plan = scout_repository(&root).unwrap();
            assert_eq!(plan.coverage, CoverageStatus::Degraded);
            assert_eq!(plan.issues.len(), 32);
            return;
        }

        // Keep global configuration local to a hidden child test process.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(root.join(".git/common/info")).unwrap();
        std::fs::write(root.join(".git/commondir"), "common\n").unwrap();
        for index in 0..40 {
            create_file(&root, &format!("dir-{index}/saved.rs"), "fn saved() {}\n");
        }
        let config = tmp.path().join("gitconfig");
        let global = tmp.path().join("global-ignore");
        std::fs::write(
            &config,
            format!(
                "[core]\n excludesFile = \"{}\"\n",
                global.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        let output = crate::process_util::hidden_command(std::env::current_exe().unwrap())
            .args([
                "discovery::tests::fallback_rule_errors_degrade_the_scout_once_per_source",
                "--nocapture",
            ])
            .env(CHILD_ROOT, &root)
            .env("GIT_CONFIG_GLOBAL", &config)
            .output()
            .unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn literal_tilde_global_config_paths_match_git_in_all_consumers() {
        const CHILD: &str = "SYMFORGE_TEST_LITERAL_TILDE_CONFIG";
        const NULL_CONFIG: &str = "SYMFORGE_TEST_NULL_GIT_CONFIG";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let directory = root.parent().unwrap();
            if std::env::var(NULL_CONFIG).as_deref() == Ok("1") {
                let expected =
                    PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap()).join("git/ignore");
                assert_eq!(global_excludes_path().unwrap(), Some(expected));
                for (path, status) in [("healthy.rs", 0), ("blocked.rs", 1)] {
                    let oracle = crate::process_util::hidden_command("git")
                        .args(["check-ignore", "-q", path])
                        .current_dir(&root)
                        .output()
                        .unwrap();
                    assert_eq!(oracle.status.code(), Some(status));
                }
                let plan = scout_repository(&root).unwrap();
                assert_eq!(plan.coverage, CoverageStatus::Complete);
                assert!(
                    plan.entries
                        .iter()
                        .any(|entry| entry.path.normalized_utf8.as_deref() == Some("blocked.rs"))
                );
                assert!(
                    !plan
                        .entries
                        .iter()
                        .any(|entry| entry.path.normalized_utf8.as_deref() == Some("healthy.rs"))
                );
                let context = IgnoreContext::child(
                    IgnoreContext::ancestors(&root).unwrap(),
                    &root,
                    None,
                    None,
                    true,
                )
                .unwrap();
                assert!(context.is_complete());
                assert!(context.is_ignored(&root.join("healthy.rs"), false));
                return;
            }
            let expected = directory.join("global-ignore");
            let actual = global_excludes_path().unwrap().unwrap();
            assert_eq!(actual, expected);
            assert!(actual.to_string_lossy().contains("RUNNER~1"));
            let oracle = crate::process_util::hidden_command("git")
                .args(["config", "--path", "--get", "core.excludesFile"])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(oracle.status.success());
            assert_eq!(
                String::from_utf8(oracle.stdout)
                    .unwrap()
                    .trim()
                    .replace('\\', "/"),
                actual.to_string_lossy().replace('\\', "/")
            );
            let plan = scout_repository(&root).unwrap();
            assert_eq!(plan.coverage, CoverageStatus::Complete);
            assert!(
                !plan
                    .entries
                    .iter()
                    .any(|entry| entry.path.normalized_utf8.as_deref() == Some("blocked.rs"))
            );
            assert!(
                plan.entries
                    .iter()
                    .any(|entry| entry.path.normalized_utf8.as_deref() == Some("healthy.rs"))
            );
            let context = IgnoreContext::child(
                IgnoreContext::ancestors(&root).unwrap(),
                &root,
                None,
                None,
                true,
            )
            .unwrap();
            assert!(context.is_complete());
            assert!(context.is_ignored(&root.join("blocked.rs"), false));
            assert!(!context.is_ignored(&root.join("healthy.rs"), false));
            assert!(
                load_gitignore(&root)
                    .unwrap()
                    .matched("blocked.rs", false)
                    .is_ignore()
            );
            #[cfg(any(unix, windows))]
            {
                let target = expected.with_extension("owned");
                std::fs::rename(&expected, &target).unwrap();
                metadata_link(&target, &expected, false);
                assert!(
                    crate::process_util::hidden_command("git")
                        .args(["check-ignore", "-q", "blocked.rs"])
                        .current_dir(&root)
                        .output()
                        .unwrap()
                        .status
                        .success()
                );
                let plan = scout_repository(&root).unwrap();
                assert_eq!(plan.coverage, CoverageStatus::Complete);
                assert!(
                    !plan
                        .entries
                        .iter()
                        .any(|entry| entry.path.normalized_utf8.as_deref() == Some("blocked.rs"))
                );
                assert!(
                    plan.entries
                        .iter()
                        .any(|entry| entry.path.normalized_utf8.as_deref() == Some("healthy.rs"))
                );
                let context = IgnoreContext::child(
                    IgnoreContext::ancestors(&root).unwrap(),
                    &root,
                    None,
                    None,
                    true,
                )
                .unwrap();
                assert!(context.is_complete());
                assert!(context.is_ignored(&root.join("blocked.rs"), false));
                assert!(
                    load_gitignore(&root)
                        .unwrap()
                        .matched("blocked.rs", false)
                        .is_ignore()
                );
            }
            std::fs::write(
                directory.join("included.config"),
                format!(
                    "[core]\n excludesFile = \"{}\"\n",
                    expected.to_string_lossy().replace('\\', "/")
                ),
            )
            .unwrap();
            std::fs::write(
                directory.join("gitconfig"),
                "[include]\n path = included.config\n",
            )
            .unwrap();
            assert_eq!(global_excludes_path().unwrap(), Some(expected));
            std::fs::write(directory.join("gitconfig"), "[core\n").unwrap();
            assert!(global_excludes_path().is_err());
            assert_eq!(
                scout_repository(&root).unwrap().coverage,
                CoverageStatus::Degraded
            );
            std::fs::remove_file(directory.join("gitconfig")).unwrap();
            assert!(global_excludes_path().is_ok());
            assert_eq!(
                scout_repository(&root).unwrap().coverage,
                CoverageStatus::Complete
            );
            return;
        }
        let tmp = TempDir::new().unwrap();
        let directory = tmp.path().join("RUNNER~1");
        let root = directory.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        assert!(
            crate::process_util::hidden_command("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .output()
                .unwrap()
                .status
                .success()
        );
        create_file(&root, "blocked.rs", "fn blocked() {}\n");
        create_file(&root, "healthy.rs", "fn healthy() {}\n");
        let global = directory.join("global-ignore");
        std::fs::write(&global, "/blocked.rs\n").unwrap();
        let config = directory.join("gitconfig");
        std::fs::write(
            &config,
            format!(
                "[core]\n excludesFile = \"{}\"\n",
                global.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        let xdg = directory.join("xdg");
        std::fs::create_dir_all(xdg.join("git")).unwrap();
        std::fs::write(xdg.join("git/ignore"), "/healthy.rs\n").unwrap();
        let run = |config: &std::ffi::OsStr, null: bool| {
            crate::process_util::hidden_command(std::env::current_exe().unwrap())
            .args([
                "discovery::tests::literal_tilde_global_config_paths_match_git_in_all_consumers",
                "--nocapture",
            ])
            .env(CHILD, &root)
            .env("GIT_CONFIG_GLOBAL", config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(NULL_CONFIG, if null { "1" } else { "0" })
            .env("XDG_CONFIG_HOME", &xdg)
            .current_dir(tmp.path())
            .output()
            .unwrap()
        };
        let output = run(config.as_os_str(), false);
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let null = std::ffi::OsStr::new(if cfg!(windows) { "NUL" } else { "/dev/null" });
        let output = run(null, true);
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn scoped_rules_preserve_priority_parent_pruning_and_repository_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(root.join(".git/info/exclude"), "!src/common.rs\nnested/*\n").unwrap();
        let mut ancestors = IgnoreContext::ancestors(root).unwrap();
        std::sync::Arc::get_mut(&mut ancestors)
            .unwrap()
            .global_source = std::sync::Arc::new(Some((
            root.join("global-ignore"),
            Some("src/*\n".to_string()),
        )));
        let context = IgnoreContext::child(
            ancestors,
            root,
            Some("!src/dot.rs\n!blocked/keep.rs\nnested/*.drop\n"),
            Some("!src/root.rs\nblocked/\n"),
            true,
        )
        .unwrap();
        for (path, ignored) in [
            ("src/common.rs", false),
            ("src/root.rs", false),
            ("src/dot.rs", false),
            ("src/other.rs", true),
        ] {
            assert_eq!(
                context.is_ignored(&root.join(path), false),
                ignored,
                "{path}"
            );
        }
        assert!(context.is_ignored(&root.join("blocked"), true));
        assert!(!context.is_ignored(&root.join("nested"), true));
        std::fs::create_dir_all(root.join("nested/.git")).unwrap();
        let nested = IgnoreContext::child(context, &root.join("nested"), None, None, true).unwrap();
        assert!(!nested.is_ignored(&root.join("nested/kept.rs"), false));
        assert!(nested.is_ignored(&root.join("nested/outer.drop"), false));
    }

    #[test]
    fn common_directories_resolve_from_the_repository_metadata_base() {
        for directory_marker in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("workspace");
            let admin = if directory_marker {
                root.join(".git")
            } else {
                tmp.path().join("admin")
            };
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&admin).unwrap();
            if !directory_marker {
                std::fs::write(root.join(".git"), "gitdir: ../admin\n").unwrap();
            }
            assert_eq!(
                std::fs::canonicalize(repository_common_dir(&root).unwrap()).unwrap(),
                std::fs::canonicalize(&admin).unwrap()
            );
            let common = admin.join("common");
            std::fs::create_dir(&common).unwrap();
            for value in [
                "common".to_string(),
                "./common".to_string(),
                common.to_string_lossy().into_owned(),
            ] {
                std::fs::write(admin.join("commondir"), format!("{value}\n")).unwrap();
                assert_eq!(
                    std::fs::canonicalize(repository_common_dir(&root).unwrap()).unwrap(),
                    std::fs::canonicalize(&common).unwrap()
                );
            }
        }
    }
    use std::fs;
    use tempfile::TempDir;

    fn create_file(dir: &Path, name: &str, content: &str) {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn test_discover_files_finds_rs_py_js() {
        let tmp = TempDir::new().unwrap();
        create_file(tmp.path(), "main.rs", "fn main() {}");
        create_file(tmp.path(), "script.py", "def foo(): pass");
        create_file(tmp.path(), "app.js", "function bar() {}");

        let files = discover_files(tmp.path()).unwrap();
        let extensions: Vec<&str> = files
            .iter()
            .map(|f| f.relative_path.rsplit('.').next().unwrap())
            .collect();

        assert!(extensions.contains(&"rs"), "should find .rs");
        assert!(extensions.contains(&"py"), "should find .py");
        assert!(extensions.contains(&"js"), "should find .js");
        assert_eq!(files.len(), 3);
    }

    #[test]
    fn test_discover_files_includes_config_files() {
        let tmp = TempDir::new().unwrap();
        create_file(tmp.path(), "config.json", "{}");
        create_file(tmp.path(), "README.md", "# readme");
        create_file(tmp.path(), "Cargo.toml", "[package]");
        create_file(tmp.path(), "main.rs", "fn main() {}");

        let files = discover_files(tmp.path()).unwrap();
        assert_eq!(files.len(), 4, "should discover .rs + .json + .md + .toml");
        let paths: Vec<&str> = files.iter().map(|f| f.relative_path.as_str()).collect();
        assert!(paths.contains(&"config.json"), "should find .json");
        assert!(paths.contains(&"README.md"), "should find .md");
        assert!(paths.contains(&"Cargo.toml"), "should find .toml");
        assert!(paths.contains(&"main.rs"), "should find .rs");
    }

    #[test]
    fn test_discover_files_respects_gitignore() {
        let tmp = TempDir::new().unwrap();
        // Must create .git dir for gitignore to be respected
        fs::create_dir(tmp.path().join(".git")).unwrap();
        fs::write(tmp.path().join(".gitignore"), "ignored.rs\n").unwrap();

        create_file(tmp.path(), "main.rs", "fn main() {}");
        create_file(tmp.path(), "ignored.rs", "fn ignored() {}");

        let files = discover_files(tmp.path()).unwrap();
        let paths: Vec<&str> = files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![".gitignore", "main.rs"],
            "generic text admission must retain .gitignore while its rule excludes ignored.rs"
        );
    }

    #[test]
    fn test_discover_files_normalizes_backslashes() {
        let tmp = TempDir::new().unwrap();
        // Create a file in a subdirectory — the path separator will be OS-native
        create_file(tmp.path(), "src/lib.rs", "pub fn lib() {}");

        let files = discover_files(tmp.path()).unwrap();
        assert_eq!(files.len(), 1);
        // Must use forward slashes regardless of OS
        assert!(
            !files[0].relative_path.contains('\\'),
            "should have no backslashes: {:?}",
            files[0].relative_path
        );
        assert!(files[0].relative_path.contains('/') || files[0].relative_path == "src/lib.rs");
    }

    #[test]
    fn test_discover_files_deterministic_sorted_order() {
        let tmp = TempDir::new().unwrap();
        create_file(tmp.path(), "Zoo.rs", "fn zoo() {}");
        create_file(tmp.path(), "apple.rs", "fn apple() {}");
        create_file(tmp.path(), "Mango.rs", "fn mango() {}");

        let files = discover_files(tmp.path()).unwrap();
        assert_eq!(files.len(), 3);
        // Case-insensitive alphabetical order
        let names: Vec<&str> = files.iter().map(|f| f.relative_path.as_str()).collect();
        // "apple" < "Mango" < "Zoo" case-insensitively
        let lower: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
        let mut sorted = lower.clone();
        sorted.sort();
        assert_eq!(
            lower, sorted,
            "files should be in case-insensitive sorted order"
        );
    }

    #[test]
    fn test_discover_files_assigns_classification_tags_from_path() {
        let tmp = TempDir::new().unwrap();
        create_file(tmp.path(), "tests/unit_spec.rs", "fn spec_case() {}");
        create_file(tmp.path(), "vendor/pkg/lib.rs", "fn vendored() {}");
        create_file(
            tmp.path(),
            "src/generated/client.generated.rs",
            "fn generated() {}",
        );

        let files = discover_files(tmp.path()).unwrap();
        let by_path: std::collections::HashMap<&str, &DiscoveredFile> = files
            .iter()
            .map(|file| (file.relative_path.as_str(), file))
            .collect();

        assert!(
            by_path["tests/unit_spec.rs"].classification.is_test,
            "tests path should set is_test"
        );
        assert!(
            by_path["vendor/pkg/lib.rs"].classification.is_vendor,
            "vendor path should set is_vendor"
        );
        assert!(
            by_path["src/generated/client.generated.rs"]
                .classification
                .is_generated,
            "generated path should set is_generated"
        );
    }

    // ── repo-root Cargo build-dir skip (X6) ──
    //
    // Build dirs at the repo root (`target`, `target-wsl`, `CARGO_TARGET_DIR`)
    // must be skipped independently of `.gitignore`, while normal source and a
    // legitimately-named non-build dir stay indexed. The skip inspects only the
    // first path component, so a nested `src/target/` source dir is preserved.
    mod cargo_build_dir_skip {
        use super::*;

        #[test]
        fn build_dir_name_matcher_classifies_correctly() {
            // Matches: bare `target` and `target-<alnum/underscore suffix>`.
            assert!(is_cargo_build_dir_name("target"));
            assert!(is_cargo_build_dir_name("target-wsl"));
            assert!(is_cargo_build_dir_name("target-debug"));
            assert!(is_cargo_build_dir_name("target-x86_64"));
            assert!(is_cargo_build_dir_name("target-CI_2"));
            // Non-matches: lookalikes that are legitimate source dir names.
            assert!(!is_cargo_build_dir_name("targets"));
            assert!(!is_cargo_build_dir_name("target_dir"));
            assert!(!is_cargo_build_dir_name("target-"));
            assert!(!is_cargo_build_dir_name("target-foo/bar"));
            assert!(!is_cargo_build_dir_name("my-target"));
            assert!(!is_cargo_build_dir_name("src"));
        }

        #[test]
        fn under_repo_root_build_dir_only_matches_root_child() {
            // Root-level build dirs are skipped.
            assert!(is_under_repo_root_build_dir("target/debug/foo.rs", None));
            assert!(is_under_repo_root_build_dir(
                "target-wsl/release/x.rs",
                None
            ));
            // A nested source dir literally named `target` is NOT skipped.
            assert!(!is_under_repo_root_build_dir("src/target/mod.rs", None));
            // A root-level FILE (no separator) is not a build dir.
            assert!(!is_under_repo_root_build_dir("target", None));
            // Normal source is untouched.
            assert!(!is_under_repo_root_build_dir("src/lib.rs", None));
            // CARGO_TARGET_DIR child is skipped when supplied.
            assert!(is_under_repo_root_build_dir(
                "build-out/app.rs",
                Some("build-out")
            ));
            assert!(!is_under_repo_root_build_dir(
                "src/build-out/app.rs",
                Some("build-out")
            ));
        }

        #[test]
        fn discover_files_skips_target_wsl_keeps_source() {
            let tmp = TempDir::new().unwrap();
            // A build-dir variant that is NOT gitignored here.
            create_file(
                tmp.path(),
                "target-wsl/debug/build_artifact.rs",
                "fn a() {}",
            );
            // Bare `target` build dir.
            create_file(tmp.path(), "target/debug/other.rs", "fn b() {}");
            // Normal source MUST be indexed.
            create_file(tmp.path(), "src/lib.rs", "pub fn lib() {}");
            // A legitimately-named non-build dir must NOT be over-skipped.
            create_file(tmp.path(), "targets/config.rs", "fn cfg() {}");
            // A nested source dir literally named `target` must be preserved.
            create_file(tmp.path(), "src/target/mod.rs", "fn nested() {}");

            let files = discover_files(tmp.path()).unwrap();
            let paths: Vec<&str> = files.iter().map(|f| f.relative_path.as_str()).collect();

            assert!(
                !paths.contains(&"target-wsl/debug/build_artifact.rs"),
                "target-wsl/ build output must be skipped: {paths:?}"
            );
            assert!(
                !paths.contains(&"target/debug/other.rs"),
                "target/ build output must be skipped: {paths:?}"
            );
            assert!(
                paths.contains(&"src/lib.rs"),
                "normal source must be indexed: {paths:?}"
            );
            assert!(
                paths.contains(&"targets/config.rs"),
                "non-build dir `targets/` must not be over-skipped: {paths:?}"
            );
            assert!(
                paths.contains(&"src/target/mod.rs"),
                "nested source dir `src/target/` must be preserved: {paths:?}"
            );
        }

        #[test]
        fn discover_all_files_skips_target_wsl_keeps_source() {
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "target-wsl/debug/artifact.rs", "fn a() {}");
            create_file(tmp.path(), "src/main.rs", "fn main() {}");
            create_file(tmp.path(), "targets/x.rs", "fn x() {}");

            let entries = discover_all_files(tmp.path()).unwrap();
            let paths: Vec<&str> = entries.iter().map(|e| e.relative_path.as_str()).collect();

            assert!(
                !paths.contains(&"target-wsl/debug/artifact.rs"),
                "target-wsl/ build output must be skipped in full discovery: {paths:?}"
            );
            assert!(
                paths.contains(&"src/main.rs"),
                "normal source must be discovered: {paths:?}"
            );
            assert!(
                paths.contains(&"targets/x.rs"),
                "non-build dir `targets/` must not be over-skipped: {paths:?}"
            );
        }
    }

    // ── SF-004 / SF-012(A): unsupported-language admission demotion ──
    //
    // A small, non-binary file with an extension that maps to no supported
    // grammar must be admitted Tier-2 (metadata-only / unsupported-language),
    // NOT stored with a contradictory Tier-1/Normal decision that vanishes from
    // tier accounting and mints a false "File not found".
    mod unsupported_language {
        use super::*;

        #[test]
        fn unsupported_language_decision_demotes_normal_to_metadata_only() {
            // classify_admission returns Normal for a small non-binary file (it
            // never inspects language); the helper must demote it honestly.
            let normal = AdmissionDecision::normal();
            let demoted = unsupported_language_decision(normal);
            assert_eq!(demoted.tier, AdmissionTier::MetadataOnly);
            assert_eq!(demoted.reason, Some(SkipReason::UnsupportedLanguage));
        }

        #[test]
        fn unsupported_language_decision_preserves_specific_skip_reasons() {
            // A real size/denylist/binary skip must pass through unchanged — the
            // helper only rewrites the contradictory Normal-but-unparseable state.
            for original in [
                AdmissionDecision::skip(AdmissionTier::HardSkip, SkipReason::SizeCeiling),
                AdmissionDecision::skip(AdmissionTier::MetadataOnly, SkipReason::SizeThreshold),
                AdmissionDecision::skip(AdmissionTier::MetadataOnly, SkipReason::BinaryContent),
                AdmissionDecision::skip(
                    AdmissionTier::MetadataOnly,
                    SkipReason::DependencyLockfile,
                ),
            ] {
                assert_eq!(
                    unsupported_language_decision(original),
                    original,
                    "non-Normal decision must be returned unchanged"
                );
            }
        }

        #[test]
        fn unsupported_language_reason_renders_honestly() {
            assert_eq!(
                SkipReason::UnsupportedLanguage.to_string(),
                "unsupported language"
            );
        }
    }

    /// `git check-ignore` exits 0 for an ignored path and 1 for one that is not.
    fn git_ignores(root: &Path, relative_path: &str) -> bool {
        let excludes = root.join(".no-global-excludes");
        let output = crate::process_util::hidden_command("git")
            .arg("-C")
            .arg(root)
            .arg("-c")
            .arg(format!("core.excludesFile={}", excludes.display()))
            .args(["check-ignore", "-q", "--", relative_path])
            .output()
            .expect("run git check-ignore");
        match output.status.code() {
            Some(0) => true,
            Some(1) => false,
            other => panic!(
                "git check-ignore {relative_path} failed ({other:?}): {}",
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    }

    #[test]
    fn load_gitignore_honours_the_repository_and_global_exclude_files() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let init = crate::process_util::hidden_command("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .output()
            .expect("git init");
        assert!(init.status.success(), "git init failed");
        std::fs::write(root.join(".git/info/exclude"), "hidden/\n").unwrap();
        create_file(&root, "src/.gitignore", "gen/\n");
        let gitignore = load_gitignore(&root).expect("rules were loaded");
        for (path, ignored) in [
            ("hidden/new.rs", true),
            ("src/gen/g.rs", true),
            ("src/a.rs", false),
        ] {
            assert_eq!(
                gitignore
                    .matched_path_or_any_parents(path, false)
                    .is_ignore(),
                ignored,
                "{path}"
            );
        }

        let global = tmp.path().join("global-ignore");
        std::fs::write(&global, "*.secret\n").unwrap();
        let mut builder = ignore::gitignore::GitignoreBuilder::new(&root);
        add_git_excludes(&mut builder, &root, Some("hidden/\n"), Some(&global));
        let seeded = builder.build().unwrap();
        assert!(
            seeded
                .matched_path_or_any_parents("src/key.secret", false)
                .is_ignore()
        );
        assert!(
            seeded
                .matched_path_or_any_parents("hidden/x.rs", false)
                .is_ignore()
        );
        assert!(
            !seeded
                .matched_path_or_any_parents("src/a.rs", false)
                .is_ignore()
        );

        let outside = tmp.path().join("plain");
        std::fs::create_dir_all(&outside).unwrap();
        let mut builder = ignore::gitignore::GitignoreBuilder::new(&outside);
        add_git_excludes(&mut builder, &outside, Some("hidden/\n"), Some(&global));
        assert!(
            builder.build().unwrap().is_empty(),
            "no repository, no git excludes"
        );
    }

    #[test]
    fn a_separate_git_dir_without_commondir_supplies_its_own_exclude() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        let git_dir = tmp.path().join("gitdir");
        let out = crate::process_util::hidden_command("git")
            .arg("init")
            .arg("-q")
            .arg("--separate-git-dir")
            .arg(&git_dir)
            .arg(&root)
            .output()
            .expect("git init");
        assert!(out.status.success(), "git init --separate-git-dir failed");
        assert!(root.join(".git").is_file());
        assert!(!git_dir.join("commondir").exists());
        std::fs::write(git_dir.join("info/exclude"), "hidden/\n").unwrap();
        create_file(&root, "src/a.rs", "fn a() {}\n");
        create_file(&root, "hidden/b.rs", "fn b() {}\n");
        let rules = load_gitignore(&root).expect("the git dir exclude was loaded");
        assert!(
            rules
                .matched_path_or_any_parents("hidden/b.rs", false)
                .is_ignore()
        );
        let cold: Vec<String> = discover_files(&root)
            .unwrap()
            .into_iter()
            .map(|file| file.relative_path)
            .filter(|path| path.ends_with(".rs"))
            .collect();
        assert_eq!(cold, ["src/a.rs"]);
    }

    #[test]
    fn oversized_git_pointer_files_give_no_exclude_rules() {
        let tmp = TempDir::new().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = crate::process_util::hidden_command("git")
                .args([
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(args)
                .current_dir(dir)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}");
        };
        git(&main, &["init", "-q"]);
        std::fs::write(main.join("README.md"), "main\n").unwrap();
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-qm", "init"]);
        let worktree = tmp.path().join("linked");
        git(
            &main,
            &["worktree", "add", "-q", worktree.to_str().unwrap()],
        );
        std::fs::write(main.join(".git/info/exclude"), "hidden/\n").unwrap();
        assert!(read_repository_exclude(&worktree).is_some());

        let pointer_path = worktree.join(".git");
        let pointer = std::fs::read_to_string(&pointer_path).unwrap();
        let git_dir = PathBuf::from(pointer.trim().strip_prefix("gitdir: ").unwrap());
        let padding = "#".repeat(8 * 1024);
        std::fs::write(&pointer_path, format!("{}\n{padding}\n", pointer.trim())).unwrap();
        assert_eq!(
            read_repository_exclude(&worktree),
            None,
            "oversized .git pointer"
        );
        assert!(load_gitignore(&worktree).is_none_or(|rules| {
            !rules
                .matched_path_or_any_parents("hidden/x.rs", false)
                .is_ignore()
        }));
        std::fs::write(&pointer_path, &pointer).unwrap();

        let commondir_path = git_dir.join("commondir");
        let commondir = std::fs::read_to_string(&commondir_path).unwrap();
        std::fs::write(
            &commondir_path,
            format!("{}\n{padding}\n", commondir.trim()),
        )
        .unwrap();
        assert_eq!(
            read_repository_exclude(&worktree),
            None,
            "oversized commondir"
        );
        std::fs::write(&commondir_path, &commondir).unwrap();
        assert!(read_repository_exclude(&worktree).is_some());
    }

    #[cfg(any(unix, windows))]
    fn metadata_link(target: &Path, link: &Path, directory: bool) {
        #[cfg(unix)]
        {
            let _ = directory;
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        #[cfg(windows)]
        if directory {
            std::os::windows::fs::symlink_dir(target, link).unwrap();
        } else {
            std::os::windows::fs::symlink_file(target, link).unwrap();
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn authorized_git_metadata_links_match_git_and_keep_local_rules_nofollow() {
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
                    metadata_link(&admin, &root.join(".git"), true);
                } else {
                    let pointer = tmp.path().join("metadata/deep/pointer");
                    std::fs::create_dir_all(pointer.parent().unwrap()).unwrap();
                    std::fs::write(&pointer, "gitdir: ../admin\n").unwrap();
                    metadata_link(&pointer, &root.join(".git"), false);
                }
            }
            let exclude = if mode == "exclude" {
                root.join(".git/info/exclude")
            } else {
                admin.join("info/exclude")
            };
            std::fs::remove_file(&exclude).unwrap();
            let contents = tmp.path().join("owned-exclude");
            std::fs::write(&contents, "/blocked.rs\n").unwrap();
            metadata_link(&contents, &exclude, false);
            create_file(&root, "blocked.rs", "fn blocked() {}\n");
            create_file(&root, "healthy.rs", "fn healthy() {}\n");
            for (path, code) in [("blocked.rs", 0), ("healthy.rs", 1)] {
                let oracle = crate::process_util::hidden_command("git")
                    .args(["check-ignore", "-q", path])
                    .current_dir(&root)
                    .output()
                    .unwrap();
                assert_eq!(oracle.status.code(), Some(code), "{mode}: {path}");
            }
            let plan = scout_repository(&root).unwrap();
            assert_eq!(
                plan.coverage,
                CoverageStatus::Complete,
                "{mode}: {:?}",
                plan.issues
            );
            for (path, ignored) in [("blocked.rs", true), ("healthy.rs", false)] {
                assert_eq!(
                    plan.entries
                        .iter()
                        .any(|entry| entry.path.normalized_utf8.as_deref() == Some(path)),
                    !ignored,
                    "{mode}: {path}"
                );
                assert_eq!(
                    load_gitignore(&root)
                        .unwrap()
                        .matched(path, false)
                        .is_ignore(),
                    ignored
                );
            }
            let context = IgnoreContext::child(
                IgnoreContext::ancestors(&root).unwrap(),
                &root,
                None,
                None,
                true,
            )
            .unwrap();
            assert!(context.is_complete(), "{mode}");
            assert!(context.is_ignored(&root.join("blocked.rs"), false));
            assert!(!context.is_ignored(&root.join("healthy.rs"), false));
            let local = root.join(".gitignore");
            metadata_link(&contents, &local, false);
            assert!(read_optional_git_metadata(&local, REPOSITORY_EXCLUDE_MAX_BYTES).is_err());
            assert_eq!(
                read_authorized_git_metadata(&exclude, REPOSITORY_EXCLUDE_MAX_BYTES).unwrap(),
                Some("/blocked.rs\n".to_string())
            );
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn authorized_git_metadata_refuses_retargeting_and_nonregular_targets() {
        let tmp = TempDir::new().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        let link = tmp.path().join("linked");
        std::fs::write(&first, "/first.rs\n").unwrap();
        std::fs::write(&second, "/other.rs\n").unwrap();
        metadata_link(&first, &link, false);
        assert!(
            read_authorized_git_metadata_with(&link, 1024, || {
                std::fs::remove_file(&link).unwrap();
                metadata_link(&second, &link, false);
            })
            .is_err()
        );
        assert!(read_authorized_git_metadata(&link, 2).is_err());
        assert!(
            read_authorized_git_metadata_with(&second, 1024, || {
                std::fs::rename(&second, tmp.path().join("retired")).unwrap();
                std::fs::write(&second, "/newer.rs\n").unwrap();
            })
            .is_err()
        );
        assert!(read_authorized_git_metadata(tmp.path(), 1024).is_err());
        assert_eq!(
            read_authorized_git_metadata(&tmp.path().join("missing"), 1024).unwrap(),
            None
        );
        #[cfg(unix)]
        {
            let fifo = tmp.path().join("fifo");
            assert!(
                crate::process_util::hidden_command("mkfifo")
                    .arg(&fifo)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
            assert!(read_authorized_git_metadata(&fifo, 1024).is_err());
            let linked_fifo = tmp.path().join("linked-fifo");
            metadata_link(&fifo, &linked_fifo, false);
            assert!(read_authorized_git_metadata(&linked_fifo, 1024).is_err());
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn linked_workspace_ignore_rules_are_partial_without_following_the_target() {
        for name in [".gitignore", ".ignore"] {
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
            let target = tmp.path().join("owned-rules");
            std::fs::write(&target, "/blocked.rs\n").unwrap();
            metadata_link(&target, &root.join(name), false);
            create_file(&root, "blocked.rs", "fn blocked() {}\n");
            create_file(&root, "healthy.rs", "fn healthy() {}\n");
            let oracle = crate::process_util::hidden_command("git")
                .args(["check-ignore", "-q", "blocked.rs"])
                .current_dir(&root)
                .output()
                .unwrap();
            assert_eq!(oracle.status.code(), Some(1));
            let plan = scout_repository(&root).unwrap();
            assert_eq!(plan.coverage, CoverageStatus::Degraded, "{name}");
            for path in ["blocked.rs", "healthy.rs"] {
                assert!(
                    plan.entries
                        .iter()
                        .any(|entry| entry.path.normalized_utf8.as_deref() == Some(path)),
                    "{name}: {path}"
                );
            }
            assert!(
                !load_gitignore(&root)
                    .is_some_and(|rules| rules.matched("blocked.rs", false).is_ignore())
            );
        }
    }

    #[test]
    fn nested_repository_cutoff_scopes_rule_loading_diagnostics() {
        let tmp = TempDir::new().unwrap();
        let outer = tmp.path().join("outer");
        let nested = outer.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        for root in [&outer, &nested] {
            assert!(
                crate::process_util::hidden_command("git")
                    .args(["init", "-q"])
                    .current_dir(root)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
        std::fs::write(outer.join(".gitignore"), "{unclosed\n").unwrap();
        std::fs::remove_file(outer.join(".git/info/exclude")).unwrap();
        std::fs::create_dir(outer.join(".git/info/exclude")).unwrap();
        create_file(&nested, "healthy.rs", "fn healthy() {}\n");
        let oracle = crate::process_util::hidden_command("git")
            .args(["check-ignore", "-q", "healthy.rs"])
            .current_dir(&nested)
            .output()
            .unwrap();
        assert_eq!(oracle.status.code(), Some(1));
        assert_eq!(
            scout_repository(&nested).unwrap().coverage,
            CoverageStatus::Complete
        );
        std::fs::write(outer.join(".ignore"), "{unclosed\n").unwrap();
        let plan = scout_repository(&nested).unwrap();
        assert_eq!(plan.coverage, CoverageStatus::Degraded);
        assert_eq!(plan.issues.len(), 1);
    }

    #[test]
    fn load_gitignore_reads_the_common_exclude_of_a_linked_worktree() {
        let tmp = TempDir::new().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = crate::process_util::hidden_command("git")
                .args([
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(args)
                .current_dir(dir)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}");
        };
        git(&main, &["init", "-q"]);
        std::fs::write(main.join("README.md"), "main\n").unwrap();
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-qm", "init"]);
        let worktree = tmp.path().join("linked");
        git(
            &main,
            &["worktree", "add", "-q", worktree.to_str().unwrap()],
        );
        std::fs::write(main.join(".git/info/exclude"), "hidden/\n").unwrap();
        let gitignore = load_gitignore(&worktree).expect("the common exclude was loaded");
        assert!(
            gitignore
                .matched_path_or_any_parents("hidden/x.rs", false)
                .is_ignore()
        );
        assert!(
            !gitignore
                .matched_path_or_any_parents("src/a.rs", false)
                .is_ignore()
        );

        std::fs::write(main.join(".git/info/exclude"), [0xff, 0xfe, b'\n']).unwrap();
        assert!(
            load_gitignore(&worktree).is_none_or(|rules| !rules
                .matched_path_or_any_parents("hidden/x.rs", false)
                .is_ignore()),
            "a non-UTF-8 exclude file is skipped"
        );
    }

    /// Nested `.gitignore` rules apply relative to their own directory, as git
    /// applies them. A root-anchored matcher fed the nested file would ignore
    /// the root `needle.txt` and index `sub/needle.txt` instead.
    #[test]
    fn nested_gitignore_matches_like_git_check_ignore() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let init = crate::process_util::hidden_command("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .expect("git init");
        assert!(init.status.success(), "git init failed");

        create_file(root, ".gitignore", "*.tmp\n");
        create_file(
            root,
            "sub/.gitignore",
            "/needle.txt\nlocal.log\n!keep.tmp\nbuild/\ndeep/*.rs\n",
        );
        create_file(root, "br[a]ck/.gitignore", "/x.txt\n");
        let paths = [
            "needle.txt",
            "sub/needle.txt",
            "sub/deeper/needle.txt",
            "local.log",
            "sub/local.log",
            "sub/deeper/local.log",
            "keep.tmp",
            "sub/keep.tmp",
            "sub/other.tmp",
            "build/x.rs",
            "sub/build/x.rs",
            "sub/deep/a.rs",
            "sub/x/deep/a.rs",
            "deep/a.rs",
            "br[a]ck/x.txt",
            "bra/x.txt",
            "x.txt",
        ];
        for path in paths {
            create_file(root, path, "placeholder\n");
        }

        let gitignore = load_gitignore(root).expect("rules were loaded");
        let mut disagreements = Vec::new();
        for path in paths {
            let ours = gitignore
                .matched_path_or_any_parents(path, false)
                .is_ignore();
            let git = git_ignores(root, path);
            if ours != git {
                disagreements.push(format!("{path}: ours={ours} git={git}"));
            }
        }
        assert!(disagreements.is_empty(), "{disagreements:#?}");
    }

    /// Git never ignores a file it tracks. Its untracked neighbours stay ignored,
    /// and a `.ignore` rule, which is not Git's, still applies.
    #[test]
    fn a_tracked_file_is_found_although_a_git_rule_matches_it() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let git = |args: &[&str]| {
            let run = crate::process_util::hidden_command("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("git");
            assert!(run.status.success(), "{args:?}: {run:?}");
        };
        git(&["init", "-q"]);
        create_file(root, ".gitignore", "/.*/\n*.log\n");
        create_file(root, "private/.ignore", "secret.md\n");
        create_file(root, ".ignore", "!/.open/\n!scratch.md\n");
        for path in [
            ".agent/deep/note.md",
            "kept.log",
            "private/secret.md",
            "private/open.md",
        ] {
            create_file(root, path, "needle\n");
        }
        git(&["add", "-f", "."]);
        for path in [
            ".agent/deep/scratch.md",
            ".cache/junk.md",
            ".open/untracked.md",
            "loose.log",
        ] {
            create_file(root, path, "needle\n");
        }

        let found: Vec<String> = discover_all_files(root)
            .expect("discovery")
            .into_iter()
            .map(|file| file.relative_path)
            .collect();
        for path in [
            ".agent/deep/note.md",
            ".open/untracked.md",
            "kept.log",
            "private/open.md",
        ] {
            assert!(found.iter().any(|found| found == path), "{path}: {found:?}");
        }
        for path in [
            ".agent/deep/scratch.md",
            ".cache/junk.md",
            "loose.log",
            "private/secret.md",
        ] {
            assert!(
                !found.iter().any(|found| found == path),
                "{path}: {found:?}"
            );
        }
        let rules = load_ignore_matcher(root).expect("rules");
        let ignored = |path: &str| rules.admission.lock().is_ignored(Path::new(path), false);
        assert!(
            !ignored(".agent/deep/note.md"),
            "the watcher uses the same rule"
        );
        assert!(ignored(".agent/deep/scratch.md"));
        assert!(
            discover_all_files(&root.join(".agent"))
                .expect("discovery in a subfolder")
                .iter()
                .any(|file| file.relative_path == "deep/note.md"),
            "a root inside the repository follows the same rule"
        );
        assert!(
            discover_all_files(&root.join(".cache"))
                .expect("discovery in an ignored folder")
                .iter()
                .any(|file| file.relative_path == "junk.md"),
            "a folder chosen as root is indexed although its repository ignores it"
        );
    }

    /// Git applies a nested `.gitignore` whether or not the root has one.
    #[test]
    fn nested_gitignore_applies_without_a_root_gitignore() {
        let tmp = TempDir::new().unwrap();
        create_file(tmp.path(), "sub/.gitignore", "/needle.txt\n");
        let gitignore = load_gitignore(tmp.path()).expect("the nested rules were loaded");
        assert!(
            gitignore
                .matched_path_or_any_parents("sub/needle.txt", false)
                .is_ignore()
        );
        assert!(
            !gitignore
                .matched_path_or_any_parents("needle.txt", false)
                .is_ignore()
        );
    }

    // ── Feature 020: repository-owned hidden knowledge vs hard scope ──
    mod hidden_path {
        use super::*;

        #[test]
        fn detects_only_vcs_and_runtime_state_components() {
            assert!(path_is_hard_scope_excluded(Path::new(
                ".symforge/index.bin"
            )));
            assert!(path_is_hard_scope_excluded(Path::new(
                "nested/.symforge/tee/edit.rs"
            )));
            assert!(path_is_hard_scope_excluded(Path::new(".git/objects/pack")));
            assert!(path_is_hard_scope_excluded(Path::new(
                "nested/.SYmFoRgE/state.rs"
            )));
        }

        /// The byte-exact check `resolve_repo_path` makes where realpath
        /// echoes the caller's spelling (Linux case-insensitive mounts). It is
        /// exercised here on every platform, since each directory lists the
        /// name it stores.
        #[test]
        fn listed_spelling_reports_the_name_each_directory_lists() {
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "Dir/Secret.rs", "placeholder\n");
            let listed = |spelling: &str| listed_spelling(tmp.path(), Path::new(spelling));
            assert_eq!(
                listed("Dir/Secret.rs"),
                Some(PathBuf::from("Dir/Secret.rs"))
            );
            assert_eq!(
                listed("dir/SECRET.rs"),
                Some(PathBuf::from("Dir/Secret.rs"))
            );
            assert_eq!(
                listed("Dir/\u{17F}ecret.rs"),
                Some(PathBuf::from("Dir/Secret.rs"))
            );
            assert_eq!(listed("Dir/absent.rs"), None);
        }

        /// U+017F folds with `s` on case-insensitive filesystems, so this
        /// spelling opens `.symforge` there.
        #[test]
        fn detects_unicode_case_fold_spellings() {
            assert!(path_is_hard_scope_excluded(Path::new(
                ".\u{17F}ymforge/index.bin"
            )));
            assert!(path_is_hard_scope_excluded(Path::new(".GIT/config")));
        }

        /// The embedded observer fingerprints this scout plan. A curation apply's
        /// root durability probe and policy temp must not change it, or the observer
        /// republishes mid-apply and the engine refuses its own review as stale.
        #[test]
        fn curation_engine_temps_leave_the_scout_plan_unchanged() {
            let tmp = TempDir::new().unwrap();
            create_file(
                tmp.path(),
                "src/lib.rs",
                "pub fn exact() -> bool { true }\n",
            );
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let scout = || {
                format!(
                    "{:?}",
                    scout_repository_with_exclusions_cancellable(
                        tmp.path(),
                        &SourceExclusions::default(),
                        &cancel,
                    )
                    .unwrap()
                )
            };
            let before = scout();
            create_file(
                tmp.path(),
                ".symforge-curation-probe-destination-xtA6BG",
                "before",
            );
            create_file(
                tmp.path(),
                ".symforge-curation-probe-replacement-Q1",
                "after",
            );
            create_file(tmp.path(), ".symforge-curation-policy-Z9", "[policy]\n");
            assert_eq!(scout(), before);
            assert!(!path_is_hard_scope_excluded(Path::new(
                ".symforge-knowledge.toml"
            )));
        }

        #[test]
        fn allows_repository_owned_hidden_knowledge_and_traversal_segments() {
            assert!(!path_is_hard_scope_excluded(Path::new(
                ".github/workflows/ci.yml"
            )));
            assert!(!path_is_hard_scope_excluded(Path::new(".codex/AGENTS.md")));
            assert!(!path_is_hard_scope_excluded(Path::new(".travis.yml")));
            assert!(!path_is_hard_scope_excluded(Path::new("src/main.rs")));
            assert!(!path_is_hard_scope_excluded(Path::new(
                "../sibling/main.rs"
            )));
            assert!(!path_is_hard_scope_excluded(Path::new("src/a.b.c/main.rs")));
        }

        #[test]
        fn discover_all_files_includes_hidden_knowledge_but_excludes_runtime_internals() {
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), ".github/workflows/ci.yml", "name: ci\n");
            create_file(tmp.path(), ".travis.yml", "language: rust\n");
            create_file(tmp.path(), ".symforge/tee/snapshot.rs", "fn state() {}\n");
            create_file(tmp.path(), ".git/objects/fake.rs", "fn git_state() {}\n");
            create_file(tmp.path(), "src/main.rs", "fn main() {}");

            let entries = discover_all_files(tmp.path()).unwrap();
            let paths: Vec<&str> = entries.iter().map(|e| e.relative_path.as_str()).collect();

            assert!(
                paths.contains(&".github/workflows/ci.yml"),
                "repository-owned hidden knowledge must be discovered: {paths:?}"
            );
            assert!(
                paths.contains(&".travis.yml"),
                "repository-owned hidden files must be discovered: {paths:?}"
            );
            assert!(paths.contains(&"src/main.rs"));
            assert!(
                !paths.contains(&".symforge/tee/snapshot.rs")
                    && !paths.contains(&".git/objects/fake.rs"),
                "VCS/runtime internals must be pruned independently: {paths:?}"
            );
        }

        #[test]
        fn symforge_is_hard_excluded_under_every_state_placement() {
            let tmp = TempDir::new().unwrap();
            create_file(
                tmp.path(),
                ".gitignore",
                "!/.symforge/\n!/.symforge/**\n!/.git/\n!/.git/**\n",
            );
            create_file(tmp.path(), ".github/workflows/ci.yml", "name: ci\n");
            create_file(tmp.path(), ".codex/AGENTS.md", "# instructions\n");
            create_file(tmp.path(), "src/main.rs", "fn main() {}\n");

            // Stale/on-source artifacts representing each placement outcome must
            // remain outside source scope independently of ignore configuration.
            create_file(
                tmp.path(),
                ".symforge/project-local/index.rs",
                "fn project_state() {}\n",
            );
            create_file(
                tmp.path(),
                ".symforge/user-local/projects/project-v1/state.rs",
                "fn user_state() {}\n",
            );
            create_file(
                tmp.path(),
                "nested/.symforge/memory-only/stale.rs",
                "fn stale_state() {}\n",
            );
            create_file(tmp.path(), ".git/objects/fake.rs", "fn vcs_internal() {}\n");

            let plan = scout_repository(tmp.path()).expect("scout repository");
            let paths: Vec<&str> = plan
                .entries
                .iter()
                .filter_map(|entry| entry.path.normalized_utf8.as_deref())
                .collect();

            assert!(
                paths.contains(&".github/workflows/ci.yml") && paths.contains(&".codex/AGENTS.md"),
                "repository-owned hidden knowledge is the control proving this is a hard runtime-state exclusion, not a blanket hidden-path skip: {paths:?}"
            );
            assert!(
                paths.iter().all(|path| {
                    !path.split('/').any(|component| {
                        component.eq_ignore_ascii_case(".symforge")
                            || component.eq_ignore_ascii_case(".git")
                    })
                }),
                "VCS/runtime internals must stay outside the manifest for every placement: {paths:?}"
            );
            assert!(paths.contains(&"src/main.rs"));
        }
    }

    // ── SF-012(B): build-dir heuristic rescues tracked source dirs ──
    mod build_dir_tracked_rescue {
        use super::*;

        #[test]
        fn discover_all_files_rescues_tracked_target_specs_dir() {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            let run = |args: &[&str]| {
                crate::process_util::hidden_command("git")
                    .args(args)
                    .current_dir(root)
                    .output()
                    .expect("git command");
            };
            run(&["init"]);
            run(&["config", "user.email", "test@test.com"]);
            run(&["config", "user.name", "Test"]);

            // tokio's real shape: a tracked `target-specs/` source dir whose name
            // matches the build-dir heuristic, plus a genuine `target/` build dir.
            create_file(root, "target-specs/i686.json", "{}\n");
            create_file(root, "target-specs/README.md", "# specs\n");
            create_file(root, "src/main.rs", "fn main() {}");
            // Stage+commit ONLY the source and the target-specs dir — the build
            // dir below is left untracked, exactly like real build output.
            run(&["add", "target-specs", "src"]);
            run(&["commit", "-m", "initial"]);
            // A genuine (untracked) build dir matching the heuristic.
            create_file(root, "target/debug/artifact.rs", "fn a() {}");

            let entries = discover_all_files(root).unwrap();
            let paths: Vec<&str> = entries.iter().map(|e| e.relative_path.as_str()).collect();

            assert!(
                paths.contains(&"target-specs/i686.json"),
                "tracked target-specs/ source must be rescued: {paths:?}"
            );
            assert!(
                paths.contains(&"target-specs/README.md"),
                "tracked target-specs/ source must be rescued: {paths:?}"
            );
            assert!(
                paths.contains(&"src/main.rs"),
                "normal source must be discovered: {paths:?}"
            );
            assert!(
                !paths.contains(&"target/debug/artifact.rs"),
                "untracked build output must still be skipped: {paths:?}"
            );
        }

        #[test]
        fn discover_all_files_without_git_keeps_conservative_build_dir_skip() {
            // No git repo: the rescue helper fails open to None, so the heuristic
            // decides alone and a `target-*` dir is skipped exactly as before.
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "target-wsl/debug/artifact.rs", "fn a() {}");
            create_file(tmp.path(), "src/main.rs", "fn main() {}");

            let entries = discover_all_files(tmp.path()).unwrap();
            let paths: Vec<&str> = entries.iter().map(|e| e.relative_path.as_str()).collect();

            assert!(
                !paths.contains(&"target-wsl/debug/artifact.rs"),
                "non-git tree must still skip target-* build dirs: {paths:?}"
            );
            assert!(
                paths.contains(&"src/main.rs"),
                "normal source must be discovered: {paths:?}"
            );
        }
    }

    mod generated_output_demotion {
        use super::*;

        // Serializes the opt-in test (which mutates the process-global
        // SYMFORGE_INDEX_GENERATED_OUTPUT) against the sibling tests that read it via
        // `untracked_generated_output_demotions`. Without this, parallel cargo test
        // runs let the opt-in window leak into a reader and flip its expected tier.
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

        fn init_git(root: &Path) -> impl Fn(&[&str]) + '_ {
            let run = move |args: &[&str]| {
                crate::process_util::hidden_command("git")
                    .args(args)
                    .current_dir(root)
                    .output()
                    .expect("git command");
            };
            run(&["init"]);
            run(&["config", "user.email", "test@test.com"]);
            run(&["config", "user.name", "Test"]);
            run
        }

        #[test]
        fn generated_output_dir_name_matcher_is_conservative() {
            for name in [
                "dist",
                "build",
                "out",
                "output",
                "cache",
                ".cache",
                "generated",
                "graphify-out",
                "codegen-output",
                "Dist",
            ] {
                assert!(is_generated_output_dir_name(name), "{name} should match");
            }
            for name in ["src", "docs", "outline", "scout", "distros", "builder"] {
                assert!(!is_generated_output_dir_name(name), "{name} must NOT match");
            }
        }

        #[test]
        fn untracked_cache_dir_is_demoted_tracked_dist_is_not() {
            let _lock = ENV_LOCK.lock().unwrap();
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            let run = init_git(root);

            // Tracked source + a TRACKED build-output dir (operator chose to
            // version it — SF-012(B) contract: never demote tracked files).
            create_file(root, "src/main.rs", "fn main() {}");
            create_file(root, "frontend/dist/bundle.js", "var x = 1;");
            run(&["add", "src", "frontend"]);
            run(&["commit", "-m", "initial"]);

            // The field-report shape: an UNTRACKED, non-gitignored JSON cache dump.
            create_file(root, "graphify-out/cache/a.json", "{\"k\": 1}");
            create_file(root, "graphify-out/cache/b.json", "{\"k\": 2}");
            // Untracked file in a NORMAL dir: not demoted by this policy.
            create_file(root, "src/new_module.rs", "fn newer() {}");

            let entries = discover_all_files(root).unwrap();
            let demoted = untracked_generated_output_demotions(root, &entries);

            assert!(
                demoted.contains("graphify-out/cache/a.json")
                    && demoted.contains("graphify-out/cache/b.json"),
                "untracked generated-output files must be demoted: {demoted:?}"
            );
            assert!(
                !demoted.contains("frontend/dist/bundle.js"),
                "tracked build output must NOT be demoted: {demoted:?}"
            );
            assert!(
                !demoted.contains("src/main.rs") && !demoted.contains("src/new_module.rs"),
                "normal source (tracked or not) must NOT be demoted: {demoted:?}"
            );
        }

        #[test]
        fn generated_dir_with_any_tracked_file_is_fully_admitted() {
            let _lock = ENV_LOCK.lock().unwrap();
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            let run = init_git(root);

            // One tracked file inside `out/` protects the WHOLE dir, including
            // untracked siblings — when uncertain, admit.
            create_file(root, "out/kept.json", "{}");
            run(&["add", "out"]);
            run(&["commit", "-m", "initial"]);
            create_file(root, "out/generated.json", "{\"g\": true}");

            let entries = discover_all_files(root).unwrap();
            let demoted = untracked_generated_output_demotions(root, &entries);
            assert!(
                demoted.is_empty(),
                "a generated-output dir containing a tracked file must not be demoted: {demoted:?}"
            );
        }

        #[test]
        fn non_git_tree_demotes_nothing() {
            let _lock = ENV_LOCK.lock().unwrap();
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "dist/bundle.js", "var x = 1;");
            create_file(tmp.path(), "src/main.rs", "fn main() {}");

            let entries = discover_all_files(tmp.path()).unwrap();
            let demoted = untracked_generated_output_demotions(tmp.path(), &entries);
            assert!(
                demoted.is_empty(),
                "no git evidence → fail open, admit everything: {demoted:?}"
            );
        }

        #[test]
        fn opt_in_env_restores_full_indexing() {
            let _lock = ENV_LOCK.lock().unwrap();
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            let run = init_git(root);
            create_file(root, "src/main.rs", "fn main() {}");
            run(&["add", "src"]);
            run(&["commit", "-m", "initial"]);
            create_file(root, "graphify-out/cache/a.json", "{}");

            let entries = discover_all_files(root).unwrap();

            // Env-free core demotes (proves the policy is live) …
            let tracked: std::collections::HashSet<String> =
                std::iter::once("src/main.rs".to_string()).collect();
            let demoted = untracked_generated_output_demotions_inner(&entries, &tracked);
            assert!(demoted.contains("graphify-out/cache/a.json"), "{demoted:?}");

            // … and the opt-in env gate empties the set. The module `ENV_LOCK`
            // (held above) serializes this writer against the sibling readers of
            // SYMFORGE_INDEX_GENERATED_OUTPUT; this guard restores the prior
            // value on drop, before the lock is released.
            struct EnvGuard(Option<std::ffi::OsString>);
            #[allow(unsafe_code)] // test-only env guard; sole writer of this var.
            impl Drop for EnvGuard {
                fn drop(&mut self) {
                    // SAFETY: single test mutating this var; restored on drop.
                    unsafe {
                        match &self.0 {
                            Some(v) => std::env::set_var(INDEX_GENERATED_OUTPUT_ENV, v),
                            None => std::env::remove_var(INDEX_GENERATED_OUTPUT_ENV),
                        }
                    }
                }
            }
            let _guard = EnvGuard(std::env::var_os(INDEX_GENERATED_OUTPUT_ENV));
            #[allow(unsafe_code)]
            // SAFETY: single test mutating this var; guard restores prior state.
            unsafe {
                std::env::set_var(INDEX_GENERATED_OUTPUT_ENV, "1")
            };

            let demoted = untracked_generated_output_demotions(root, &entries);
            assert!(
                demoted.is_empty(),
                "opt-in must restore full indexing: {demoted:?}"
            );
        }
    }

    #[test]
    fn test_is_forbidden_root_blocks_home_dir() {
        let home = home_dir();
        if let Some(h) = home {
            assert!(is_forbidden_root(&h), "home directory should be forbidden");
        }
    }

    #[test]
    fn test_is_forbidden_root_blocks_drive_root() {
        #[cfg(target_os = "windows")]
        assert!(is_forbidden_root(Path::new("C:\\")));
        #[cfg(not(target_os = "windows"))]
        assert!(is_forbidden_root(Path::new("/")));
    }

    #[test]
    fn test_is_forbidden_root_blocks_system_dirs() {
        assert!(is_forbidden_root(Path::new("/tmp")));
        assert!(is_forbidden_root(Path::new("/home")));
    }

    #[test]
    fn test_is_forbidden_root_allows_project_dirs() {
        let tmp = TempDir::new().unwrap();
        assert!(
            !is_forbidden_root(tmp.path()),
            "temp project dir should be allowed"
        );
    }

    #[test]
    fn test_is_forbidden_root_allows_project_named_tmp() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("projects").join("tmp");
        std::fs::create_dir_all(&project).unwrap();
        assert!(
            !is_forbidden_root(&project),
            "project at C:\\projects\\tmp must not be rejected by basename"
        );
    }

    #[test]
    fn test_is_forbidden_root_allows_project_named_var() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("workspace").join("var");
        std::fs::create_dir_all(&project).unwrap();
        assert!(
            !is_forbidden_root(&project),
            "project at workspace/var must not be rejected by basename"
        );
    }

    #[test]
    fn test_is_forbidden_root_still_blocks_top_level_tmp_on_unix() {
        // Skip on Windows where /tmp doesn't apply
        #[cfg(unix)]
        {
            // /tmp itself is a real path; canonicalize will succeed.
            let path = std::path::Path::new("/tmp");
            if path.exists() {
                assert!(
                    is_forbidden_root(path),
                    "/tmp must still be blocked as system path"
                );
            }
        }
    }

    #[test]
    fn test_is_forbidden_root_still_blocks_windows_system_paths() {
        #[cfg(target_os = "windows")]
        {
            let path = std::path::Path::new(r"C:\Windows\System32");
            if path.exists() {
                assert!(
                    is_forbidden_root(path),
                    "C:\\Windows\\System32 must remain blocked"
                );
            }
        }
    }

    #[test]
    fn test_binary_sniff_detects_null_bytes() {
        let content = b"hello\x00world";
        assert!(is_binary_content(content));
    }

    #[test]
    fn test_binary_sniff_allows_pure_utf8() {
        let content = b"fn main() { println!(\"hello\"); }";
        assert!(!is_binary_content(content));
    }

    #[test]
    fn test_binary_sniff_empty_file() {
        assert!(!is_binary_content(b""));
    }

    #[test]
    fn test_binary_sniff_detects_invalid_utf8() {
        let content: &[u8] = &[0x80, 0x81, 0x82, 0x83, 0x84];
        assert!(is_binary_content(content));
    }

    /// Dogfood 2026-07-11: the 8KB sniff window cut `src/protocol/tools.rs`
    /// (pure-UTF-8 Rust, 1.1 MB, box-drawing `─` chars) mid-multibyte
    /// sequence at byte 8190, and the resulting "unexpected end of data"
    /// decode error demoted the project's biggest source file to Tier 2 as
    /// "binary". An INCOMPLETE sequence at the truncation boundary is a
    /// sampling artifact, not binary evidence.
    #[test]
    fn test_binary_sniff_forgives_multibyte_cut_at_window_boundary() {
        let sniff = crate::domain::index::BINARY_SNIFF_BYTES;
        // Valid ASCII up to two bytes before the window edge, then a 3-byte
        // `─` (U+2500) straddling the cut, then more valid text beyond it.
        let mut content = vec![b'a'; sniff - 2];
        content.extend_from_slice("─".as_bytes());
        content.extend_from_slice(b" trailing source text beyond the sniff window");
        assert!(
            !is_binary_content(&content),
            "a multibyte char cut by the sniff window must not read as binary"
        );
    }

    /// Genuinely invalid bytes INSIDE the window (not a boundary cut) must
    /// still classify as binary — the boundary forgiveness is narrow.
    #[test]
    fn test_binary_sniff_still_detects_interior_invalid_utf8() {
        let sniff = crate::domain::index::BINARY_SNIFF_BYTES;
        let mut content = vec![b'a'; 100];
        content.push(0x80); // orphan continuation byte, interior
        content.extend(vec![b'b'; sniff]); // window extends well past it
        assert!(
            is_binary_content(&content),
            "interior invalid UTF-8 must stay classified as binary"
        );
    }

    #[test]
    fn test_binary_sniff_detects_high_control_ratio() {
        let mut content = Vec::new();
        content.extend(std::iter::repeat_n(0x01, 80)); // SOH — control char
        content.extend(std::iter::repeat_n(b'A', 20)); // printable
        // 80% control bytes > 30% threshold -> binary
        assert!(is_binary_content(&content));
    }

    #[test]
    fn test_binary_sniff_allows_low_control_ratio() {
        let content = b"line1\tvalue1\nline2\tvalue2\nline3\tvalue3\n";
        assert!(!is_binary_content(content));
    }

    #[test]
    fn test_binary_sniff_allows_common_whitespace_controls() {
        let content = b"col1\tcol2\tcol3\r\nval1\tval2\tval3\r\n";
        assert!(!is_binary_content(content));
    }

    #[test]
    fn scout_utf8_sample_boundary_uses_declared_file_size() {
        let sniff = crate::domain::index::BINARY_SNIFF_BYTES;
        let bytes = format!("// {}\npub fn item() {{}}\n", "é".repeat(sniff)).into_bytes();
        let sample = &bytes[..sniff];
        assert!(std::str::from_utf8(sample).is_err());
        assert_eq!(
            classify_admission(
                std::path::Path::new("large.rs"),
                bytes.len() as u64,
                Some(sample)
            )
            .tier,
            AdmissionTier::Normal,
        );
        assert_eq!(
            classify_admission(
                std::path::Path::new("incomplete.rs"),
                sample.len() as u64,
                Some(sample)
            )
            .tier,
            AdmissionTier::MetadataOnly,
        );
    }

    // ── classify_admission tests ──

    use crate::domain::index::{AdmissionDecision, AdmissionTier, SkipReason};

    #[test]
    fn test_huge_text_file_is_hard_skip() {
        let decision =
            classify_admission(std::path::Path::new("huge.txt"), 150 * 1024 * 1024, None);
        assert_eq!(decision.tier, AdmissionTier::HardSkip);
        assert_eq!(decision.reason, Some(SkipReason::SizeCeiling));
    }

    #[test]
    fn test_small_ckpt_is_metadata_only() {
        let decision = classify_admission(std::path::Path::new("model.ckpt"), 50 * 1024, None);
        assert_eq!(decision.tier, AdmissionTier::MetadataOnly);
        assert_eq!(decision.reason, Some(SkipReason::DenylistedExtension));
    }

    #[test]
    fn test_huge_ckpt_is_hard_skip() {
        let decision = classify_admission(std::path::Path::new("big.ckpt"), 4_200_000_000, None);
        assert_eq!(decision.tier, AdmissionTier::HardSkip);
        assert_eq!(decision.reason, Some(SkipReason::SizeCeiling));
    }

    #[test]
    fn test_large_json_is_metadata_only() {
        let decision = classify_admission(std::path::Path::new("big.json"), 2 * 1024 * 1024, None);
        assert_eq!(decision.tier, AdmissionTier::MetadataOnly);
        assert_eq!(decision.reason, Some(SkipReason::SizeThreshold));
    }

    #[test]
    fn test_small_txt_is_normal() {
        let decision = classify_admission(std::path::Path::new("readme.txt"), 50 * 1024, None);
        assert_eq!(decision, AdmissionDecision::normal());
    }

    #[test]
    fn test_medium_rust_source_is_normal() {
        let decision = classify_admission(std::path::Path::new("big_module.rs"), 500 * 1024, None);
        assert_eq!(decision, AdmissionDecision::normal());
    }

    #[test]
    fn test_oversized_code_file_under_4mb_is_normal() {
        // Dogfood #1/#7 (2026-07-06): >1MB first-party code is load-bearing
        // (a 1.2MB Rust module held the only construction site of a queried
        // type; symforge's own tools.rs crossed 1MB). Code languages get the
        // 4MB METADATA_ONLY_CODE_BYTES threshold.
        for name in ["orchestrator.rs", "big.py", "huge.ts", "large.pm"] {
            let decision = classify_admission(std::path::Path::new(name), 1_200_000, None);
            assert_eq!(
                decision,
                AdmissionDecision::normal(),
                "1.2MB code file {name} must stay Tier-1"
            );
        }
    }

    #[test]
    fn test_code_file_above_4mb_is_metadata_only() {
        let decision =
            classify_admission(std::path::Path::new("generated.rs"), 5 * 1024 * 1024, None);
        assert_eq!(decision.tier, AdmissionTier::MetadataOnly);
        assert_eq!(decision.reason, Some(SkipReason::SizeThreshold));
    }

    #[test]
    fn test_data_formats_keep_1mb_threshold() {
        // The symbol-pollution guard: machine-generated data files demote at
        // 1MB even though their language is "supported".
        for name in ["big.yaml", "big.toml", "big.md", "big.html"] {
            let decision = classify_admission(std::path::Path::new(name), 1_200_000, None);
            assert_eq!(
                decision.tier,
                AdmissionTier::MetadataOnly,
                "1.2MB data file {name} must stay Tier-2"
            );
            assert_eq!(decision.reason, Some(SkipReason::SizeThreshold));
        }
    }

    #[test]
    fn test_binary_content_is_metadata_only() {
        let content = b"ELF\x00\x00\x00binary";
        let decision =
            classify_admission(std::path::Path::new("unknown_file"), 1024, Some(content));
        assert_eq!(decision.tier, AdmissionTier::MetadataOnly);
        assert_eq!(decision.reason, Some(SkipReason::BinaryContent));
    }

    #[test]
    fn test_svg_not_denylisted() {
        let decision = classify_admission(std::path::Path::new("icon.svg"), 50 * 1024, None);
        assert_eq!(decision, AdmissionDecision::normal());
    }

    #[test]
    fn test_large_svg_is_metadata_only_by_size() {
        let decision = classify_admission(std::path::Path::new("huge.svg"), 2 * 1024 * 1024, None);
        assert_eq!(decision.tier, AdmissionTier::MetadataOnly);
        assert_eq!(decision.reason, Some(SkipReason::SizeThreshold));
    }

    // ── discover_all_files + admission gate integration tests ──

    #[test]
    fn test_discovery_skips_denylisted_extension() {
        let tmp = TempDir::new().unwrap();
        create_file(tmp.path(), "main.rs", "fn main() {}");
        // Write a fake .safetensors file (extension is on the denylist)
        fs::write(tmp.path().join("model.safetensors"), b"fake model bytes").unwrap();

        let entries = discover_all_files(tmp.path()).unwrap();

        // Classify each entry and collect skipped ones
        let mut rs_found = false;
        let mut safetensors_skipped = false;
        let mut safetensors_reason = None;

        for entry in &entries {
            let size = entry.file_size;
            let decision = classify_admission(&entry.absolute_path, size, None);
            if entry.relative_path == "main.rs" {
                assert_eq!(
                    decision.tier,
                    AdmissionTier::Normal,
                    ".rs file should be Normal"
                );
                rs_found = true;
            }
            if entry.relative_path == "model.safetensors" {
                assert_eq!(
                    decision.tier,
                    AdmissionTier::MetadataOnly,
                    ".safetensors should be MetadataOnly"
                );
                safetensors_skipped = true;
                safetensors_reason = decision.reason;
            }
        }

        assert!(rs_found, ".rs file must appear in discovered entries");
        assert!(
            safetensors_skipped,
            ".safetensors must appear in discovered entries and be skipped"
        );
        assert_eq!(
            safetensors_reason,
            Some(SkipReason::DenylistedExtension),
            ".safetensors skip reason must be DenylistedExtension"
        );
    }

    #[test]
    fn test_discovery_deferred_binary_sniff_reclassifies() {
        let tmp = TempDir::new().unwrap();
        create_file(tmp.path(), "lib.rs", "pub fn hello() {}");

        // Write a .dat file with NUL-heavy content: not on denylist, under 1MB,
        // but binary sniff (NUL bytes) should reclassify to MetadataOnly.
        let mut binary_content = vec![0u8; 512]; // NUL bytes — triggers binary sniff
        binary_content.extend_from_slice(b"some trailing text");
        fs::write(tmp.path().join("custom.dat"), &binary_content).unwrap();

        let entries = discover_all_files(tmp.path()).unwrap();

        let mut rs_normal = false;
        let mut dat_skipped = false;
        let mut dat_reason = None;

        for entry in &entries {
            let size = entry.file_size;

            // Phase 1: pre-content check
            let pre = classify_admission(&entry.absolute_path, size, None);

            if entry.relative_path == "lib.rs" {
                assert_eq!(pre.tier, AdmissionTier::Normal);
                rs_normal = true;
            }

            if entry.relative_path == "custom.dat" {
                // Pre-content: should be Normal (not denylisted, under 1MB)
                assert_eq!(
                    pre.tier,
                    AdmissionTier::Normal,
                    "custom.dat should be Normal before binary sniff"
                );

                // Phase 2: with content — binary sniff should reclassify
                let content = fs::read(&entry.absolute_path).unwrap();
                let post = classify_admission(&entry.absolute_path, size, Some(&content));
                assert_eq!(
                    post.tier,
                    AdmissionTier::MetadataOnly,
                    "custom.dat should be MetadataOnly after binary sniff"
                );
                dat_skipped = true;
                dat_reason = post.reason;
            }
        }

        assert!(rs_normal, "lib.rs must be Normal");
        assert!(
            dat_skipped,
            "custom.dat must be discovered and reclassified"
        );
        assert_eq!(
            dat_reason,
            Some(SkipReason::BinaryContent),
            "custom.dat skip reason must be BinaryContent"
        );
    }

    // ── bounded discovery (resource ceilings) ──
    //
    // These guard against OOM/panic on a huge but NON-sensitive tree: discovery
    // must refuse with a graceful, explicit error before committing the full set
    // to the in-memory index build. Env-mutating cases are serialized by a mutex
    // and restore the prior value on drop so they don't race other env readers.
    mod bounded_discovery {
        use super::*;
        use std::ffi::OsString;
        use std::sync::Mutex;

        // Serializes the env-mutating limit tests against each other. Discovery
        // env vars are process-global, so two tests setting them concurrently
        // would interfere.
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        struct LimitEnvGuard {
            files_prev: Option<OsString>,
            bytes_prev: Option<OsString>,
            catalog_metadata_bytes_prev: Option<OsString>,
        }

        #[allow(unsafe_code)] // test-only env guard; mutation is serialized by ENV_LOCK.
        impl LimitEnvGuard {
            /// Set both limit env vars (any `None` clears that var) and capture
            /// the prior values for restoration on drop.
            fn set(
                max_files: Option<&str>,
                max_bytes: Option<&str>,
                max_catalog_metadata_bytes: Option<&str>,
            ) -> Self {
                let files_prev = std::env::var_os(MAX_INDEX_FILES_ENV);
                let bytes_prev = std::env::var_os(MAX_INDEX_BYTES_ENV);
                let catalog_metadata_bytes_prev = std::env::var_os(MAX_CATALOG_METADATA_BYTES_ENV);
                // SAFETY: env mutation is serialized by ENV_LOCK held by the caller;
                // no concurrent env readers in this single-threaded test section.
                unsafe {
                    match max_files {
                        Some(v) => std::env::set_var(MAX_INDEX_FILES_ENV, v),
                        None => std::env::remove_var(MAX_INDEX_FILES_ENV),
                    }
                    match max_bytes {
                        Some(v) => std::env::set_var(MAX_INDEX_BYTES_ENV, v),
                        None => std::env::remove_var(MAX_INDEX_BYTES_ENV),
                    }
                    match max_catalog_metadata_bytes {
                        Some(v) => std::env::set_var(MAX_CATALOG_METADATA_BYTES_ENV, v),
                        None => std::env::remove_var(MAX_CATALOG_METADATA_BYTES_ENV),
                    }
                }
                Self {
                    files_prev,
                    bytes_prev,
                    catalog_metadata_bytes_prev,
                }
            }
        }

        #[allow(unsafe_code)] // test-only env guard; restores serialized env mutation.
        impl Drop for LimitEnvGuard {
            fn drop(&mut self) {
                // SAFETY: env mutation is serialized by ENV_LOCK; restore prior state.
                unsafe {
                    match &self.files_prev {
                        Some(v) => std::env::set_var(MAX_INDEX_FILES_ENV, v),
                        None => std::env::remove_var(MAX_INDEX_FILES_ENV),
                    }
                    match &self.bytes_prev {
                        Some(v) => std::env::set_var(MAX_INDEX_BYTES_ENV, v),
                        None => std::env::remove_var(MAX_INDEX_BYTES_ENV),
                    }
                    match &self.catalog_metadata_bytes_prev {
                        Some(v) => std::env::set_var(MAX_CATALOG_METADATA_BYTES_ENV, v),
                        None => std::env::remove_var(MAX_CATALOG_METADATA_BYTES_ENV),
                    }
                }
            }
        }

        #[test]
        fn default_limits_are_generous() {
            let limits = DiscoveryLimits::default();
            assert_eq!(limits.max_files, DEFAULT_MAX_INDEX_FILES);
            assert_eq!(limits.max_bytes, DEFAULT_MAX_INDEX_BYTES);
            assert_eq!(
                limits.max_catalog_metadata_bytes,
                DEFAULT_MAX_CATALOG_METADATA_BYTES
            );
            // 200k files is comfortably above a very large real monorepo.
            assert!(limits.max_files >= 200_000);
        }

        #[test]
        fn parse_positive_env_rejects_zero_empty_and_garbage() {
            let _lock = ENV_LOCK.lock().unwrap();
            let _guard = LimitEnvGuard::set(Some("0"), Some("not-a-number"), Some("0"));
            // Zero and non-numeric overrides are ignored, so the defaults stand —
            // a typo can never silently disable indexing.
            assert_eq!(parse_positive_env(MAX_INDEX_FILES_ENV), None);
            assert_eq!(parse_positive_env(MAX_INDEX_BYTES_ENV), None);
            assert_eq!(parse_positive_env(MAX_CATALOG_METADATA_BYTES_ENV), None);
            let limits = DiscoveryLimits::from_env();
            assert_eq!(limits.max_files, DEFAULT_MAX_INDEX_FILES);
            assert_eq!(limits.max_bytes, DEFAULT_MAX_INDEX_BYTES);
            assert_eq!(
                limits.max_catalog_metadata_bytes,
                DEFAULT_MAX_CATALOG_METADATA_BYTES
            );
        }

        #[test]
        fn from_env_honors_valid_override() {
            let _lock = ENV_LOCK.lock().unwrap();
            let _guard = LimitEnvGuard::set(Some("5"), Some("4096"), Some("8192"));
            let limits = DiscoveryLimits::from_env();
            assert_eq!(limits.max_files, 5);
            assert_eq!(limits.max_bytes, 4096);
            assert_eq!(limits.max_catalog_metadata_bytes, 8192);
        }

        #[test]
        fn normal_repo_indexes_under_default_cap() {
            // No env override: the generous default cap must not interfere with a
            // small, ordinary project.
            let _lock = ENV_LOCK.lock().unwrap();
            let _guard = LimitEnvGuard::set(None, None, None);
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "main.rs", "fn main() {}");
            create_file(tmp.path(), "lib.rs", "pub fn f() {}");
            create_file(tmp.path(), "README.md", "# hi");

            let files = discover_files(tmp.path()).expect("normal repo indexes fine");
            assert_eq!(files.len(), 3);

            let entries = discover_all_files(tmp.path()).expect("normal repo full-discovery fine");
            assert!(entries.len() >= 3);
        }

        #[test]
        fn over_file_cap_yields_graceful_error_not_panic() {
            let _lock = ENV_LOCK.lock().unwrap();
            // Cap at 2 files; create 5 source files to exceed it.
            let _guard = LimitEnvGuard::set(Some("2"), None, None);
            let tmp = TempDir::new().unwrap();
            for i in 0..5 {
                create_file(tmp.path(), &format!("f{i}.rs"), "fn x() {}");
            }

            let err = discover_files(tmp.path()).expect_err("over file cap must error");
            let msg = err.to_string();
            assert!(
                msg.contains("tree too large to index"),
                "error must be the graceful over-cap message: {msg}"
            );
            assert!(
                msg.contains(MAX_INDEX_FILES_ENV),
                "error must name the override knob: {msg}"
            );

            let err2 = discover_all_files(tmp.path()).expect_err("full discovery over cap errors");
            assert!(err2.to_string().contains("tree too large to index"));
        }

        #[test]
        fn over_byte_cap_yields_graceful_error() {
            let _lock = ENV_LOCK.lock().unwrap();
            // Very high file cap, tiny byte cap (8 bytes). A single non-empty file
            // exceeds the byte ceiling, exercising the cumulative-bytes path that
            // only `discover_all_files` enforces.
            let _guard = LimitEnvGuard::set(Some("1000000"), Some("8"), None);
            let tmp = TempDir::new().unwrap();
            create_file(
                tmp.path(),
                "big.rs",
                "fn this_is_more_than_eight_bytes() {}",
            );

            let err = discover_all_files(tmp.path()).expect_err("over byte cap must error");
            let msg = err.to_string();
            assert!(
                msg.contains("tree too large to index"),
                "error must be the graceful over-cap message: {msg}"
            );
            assert!(
                msg.contains(MAX_INDEX_BYTES_ENV),
                "error must name the byte override knob: {msg}"
            );
        }

        #[test]
        fn scout_sparse_hard_skip_does_not_consume_ingest_budget() {
            let _lock = ENV_LOCK.lock().unwrap();
            let _guard = LimitEnvGuard::set(Some("1000000"), Some("1024"), None);
            let tmp = TempDir::new().unwrap();

            let sparse = tmp.path().join("huge.log");
            std::fs::File::create(&sparse)
                .unwrap()
                .set_len(HARD_SKIP_BYTES + 1)
                .unwrap();
            create_file(tmp.path(), "main.rs", "fn main() {}");

            let entries = discover_all_files(tmp.path())
                .expect("metadata-terminal hard skip must not consume admitted-byte budget");
            assert_eq!(entries.len(), 2);
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.relative_path == "huge.log")
            );
            assert!(entries.iter().any(|entry| entry.relative_path == "main.rs"));
        }

        #[test]
        fn catalog_entry_ceiling_never_publishes_false_complete_manifest() {
            let _lock = ENV_LOCK.lock().unwrap();
            let _guard = LimitEnvGuard::set(Some("1"), Some("1073741824"), None);
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "main.rs", "fn main() {}");
            create_file(tmp.path(), "model.gguf", "catalog only");

            let error = scout_repository(tmp.path())
                .expect_err("an over-cap candidate must not return a partial scout plan");
            assert!(error.to_string().contains("tree too large to index"));
            assert!(error.to_string().contains(MAX_INDEX_FILES_ENV));
        }

        #[test]
        fn catalog_metadata_budget_is_independent_and_never_publishes_partial_manifest() {
            let _lock = ENV_LOCK.lock().unwrap();
            let tmp = TempDir::new().unwrap();
            let artifact = tmp.path().join("model.gguf");
            std::fs::File::create(&artifact)
                .unwrap()
                .set_len(HARD_SKIP_BYTES + 1)
                .unwrap();

            let exact_usage = {
                let _guard = LimitEnvGuard::set(Some("10"), Some("1"), Some("1048576"));
                let plan = scout_repository(tmp.path())
                    .expect("metadata-terminal payload size must not consume catalog metadata");
                assert_eq!(plan.usage.catalog_entries, 1);
                assert_eq!(plan.usage.admitted_content_bytes, 0);
                assert!(plan.usage.catalog_metadata_bytes > 0);
                plan.usage.catalog_metadata_bytes
            };

            {
                let below_exact = (exact_usage - 1).to_string();
                let _guard = LimitEnvGuard::set(Some("10"), Some("1"), Some(&below_exact));
                let error = scout_repository(tmp.path())
                    .expect_err("metadata over-cap must return no partial scout plan");
                assert!(
                    error
                        .to_string()
                        .contains("catalog metadata capacity exceeded")
                );
                assert!(error.to_string().contains(MAX_CATALOG_METADATA_BYTES_ENV));
            }

            let exact = exact_usage.to_string();
            let _guard = LimitEnvGuard::set(Some("10"), Some("1"), Some(&exact));
            let plan = scout_repository(tmp.path())
                .expect("the exact canonical metadata byte ceiling must be accepted");
            assert_eq!(plan.usage.catalog_metadata_bytes, exact_usage);
            assert_eq!(plan.entries.len(), 1);
        }

        #[test]
        fn cold_start_budget_exhaustion_yields_distinct_typed_capacity_reasons() {
            let _lock = ENV_LOCK.lock().unwrap();

            let entry_limited = TempDir::new().unwrap();
            create_file(entry_limited.path(), "main.rs", "fn main() {}");
            create_file(entry_limited.path(), "README.md", "knowledge");
            let entry_error = {
                let _guard = LimitEnvGuard::set(Some("1"), Some("1073741824"), None);
                scout_repository(entry_limited.path())
                    .expect_err("entry exhaustion must publish no partial cold-start plan")
            };
            let entry_reason = entry_error
                .downcast_ref::<ScoutCapacityError>()
                .expect("entry exhaustion must remain a typed capacity refusal")
                .reason();

            let metadata_limited = TempDir::new().unwrap();
            create_file(metadata_limited.path(), "README.md", "knowledge");
            let exact_metadata_bytes = {
                let _guard = LimitEnvGuard::set(Some("10"), Some("1073741824"), None);
                scout_repository(metadata_limited.path())
                    .expect("calibration scout must fit")
                    .usage
                    .catalog_metadata_bytes
            };
            let metadata_error = {
                let below_exact = (exact_metadata_bytes - 1).to_string();
                let _guard = LimitEnvGuard::set(Some("10"), Some("1073741824"), Some(&below_exact));
                scout_repository(metadata_limited.path())
                    .expect_err("metadata exhaustion must publish no partial cold-start plan")
            };
            let metadata_reason = metadata_error
                .downcast_ref::<ScoutCapacityError>()
                .expect("metadata exhaustion must remain a typed capacity refusal")
                .reason();

            assert_eq!(
                entry_reason,
                crate::domain::FreshnessReason::CatalogEntryCapacityExceeded
            );
            assert_eq!(
                metadata_reason,
                crate::domain::FreshnessReason::CatalogMetadataCapacityExceeded
            );
            assert_ne!(entry_reason, metadata_reason);
        }

        #[test]
        fn raised_cap_lets_a_previously_over_cap_tree_index() {
            let _lock = ENV_LOCK.lock().unwrap();
            let tmp = TempDir::new().unwrap();
            for i in 0..4 {
                create_file(tmp.path(), &format!("f{i}.rs"), "fn x() {}");
            }
            // Low cap: refused.
            {
                let _guard = LimitEnvGuard::set(Some("2"), None, None);
                assert!(discover_files(tmp.path()).is_err());
            }
            // Raised cap: accepted — the limit is genuinely configurable.
            {
                let _guard = LimitEnvGuard::set(Some("100"), None, None);
                let files = discover_files(tmp.path()).expect("raised cap indexes the tree");
                assert_eq!(files.len(), 4);
            }
        }
    }

    mod metadata_first_scout {
        use super::*;
        use crate::domain::{AccessErrorKind, CoverageStatus, ScoutIssueKind};
        use std::ffi::OsString;
        use std::io;

        #[cfg(unix)]
        fn opaque_relative_path(marker: u16) -> PathBuf {
            use std::os::unix::ffi::OsStringExt;

            let invalid = if marker & 1 == 0 { 0xff } else { 0xfe };
            PathBuf::from(OsString::from_vec(vec![
                b'o', b'p', b'a', b'q', b'u', b'e', invalid, b'.', b'r', b's',
            ]))
        }

        #[cfg(windows)]
        fn opaque_relative_path(marker: u16) -> PathBuf {
            use std::os::windows::ffi::OsStringExt;

            PathBuf::from(OsString::from_wide(&[
                b'o' as u16,
                b'p' as u16,
                b'a' as u16,
                b'q' as u16,
                b'u' as u16,
                b'e' as u16,
                marker,
                b'.' as u16,
                b'r' as u16,
                b's' as u16,
            ]))
        }

        #[test]
        fn scout_metadata_failure_retains_unavailable_entry_with_walk_stamp() {
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "main.rs", "fn main() {}");
            let expected_size = std::fs::metadata(tmp.path().join("main.rs")).unwrap().len();

            let plan = scout_repository_with_metadata(tmp.path(), |_path| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected metadata failure",
                ))
            })
            .expect("per-entry metadata failure must degrade the plan, not abort it");

            assert_eq!(plan.entries.len(), 1);
            assert_eq!(
                plan.entries[0].path.normalized_utf8.as_deref(),
                Some("main.rs")
            );
            assert_eq!(plan.entries[0].stamp.size, expected_size);
            assert!(matches!(
                plan.entries[0].decision,
                ScoutDecision::Unavailable {
                    stage: crate::domain::AccessStage::Metadata,
                    kind: AccessErrorKind::PermissionDenied
                }
            ));
            assert_eq!(plan.coverage, CoverageStatus::Degraded);
            assert_eq!(plan.issues.len(), 1);
            assert_eq!(plan.issues[0].safe_path.as_deref(), Some("main.rs"));
            assert!(matches!(
                plan.issues[0].kind,
                ScoutIssueKind::DirectoryEntryUnreadable {
                    kind: AccessErrorKind::PermissionDenied
                }
            ));
        }

        #[test]
        fn walk_failure_retains_bounded_path_issue() {
            let tmp = TempDir::new().unwrap();
            let failed_path = tmp.path().join("blocked").join("child.rs");
            let issue = walk_issue_for_error(
                tmp.path(),
                Some(&failed_path),
                Some(&io::Error::from(io::ErrorKind::PermissionDenied)),
            );

            let plan = scout_entries_with_io(
                Vec::new(),
                |_path| -> io::Result<std::fs::Metadata> { unreachable!("no discovered entries") },
                |_path, _limit| -> io::Result<Vec<u8>> { unreachable!("no discovered entries") },
                vec![issue],
                None,
            )
            .expect("walk issue must remain a bounded degraded scout result");

            assert_eq!(plan.coverage, CoverageStatus::Degraded);
            assert!(plan.entries.is_empty());
            assert_eq!(plan.issues.len(), 1);
            assert_eq!(
                plan.issues[0].safe_path.as_deref(),
                Some("blocked/child.rs")
            );
            assert!(plan.issues[0].path_id.is_some());
            assert!(matches!(
                plan.issues[0].kind,
                ScoutIssueKind::DirectoryEntryUnreadable {
                    kind: AccessErrorKind::PermissionDenied
                }
            ));
        }

        #[test]
        fn scout_manifest_is_total_and_deterministically_sorted() {
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "zeta.rs", "pub fn zeta() {}");
            create_file(tmp.path(), "README.md", "# Read me");
            create_file(tmp.path(), "model.gguf", "catalog only");

            let first = scout_repository(tmp.path()).expect("first scout must succeed");
            let second = scout_repository(tmp.path()).expect("second scout must succeed");

            assert_eq!(first.coverage, CoverageStatus::Complete);
            assert!(first.issues.is_empty());
            assert_eq!(first.usage.catalog_entries, 3);
            assert_eq!(first.entries, second.entries);

            let paths = first
                .entries
                .iter()
                .map(|entry| entry.path.normalized_utf8.as_deref().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(paths, ["model.gguf", "README.md", "zeta.rs"]);

            assert!(matches!(
                first.entries[0].decision,
                ScoutDecision::MetadataOnly { .. }
            ));
            assert!(matches!(
                first.entries[1].decision,
                ScoutDecision::Ingest {
                    targets: IndexTargets::Knowledge
                }
            ));
            assert!(matches!(
                first.entries[2].decision,
                ScoutDecision::Ingest {
                    targets: IndexTargets::Code
                }
            ));
        }

        #[test]
        fn scout_uses_authoritative_target_routing_and_text_classification() {
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "guide.rst", "Guide\n=====\n");
            create_file(tmp.path(), "settings.toml", "enabled = true\n");
            create_file(tmp.path(), "page.html", "<main>hello</main>\n");

            let plan = scout_repository(tmp.path()).expect("scout must succeed");
            let entry = |path: &str| {
                plan.entries
                    .iter()
                    .find(|entry| entry.path.normalized_utf8.as_deref() == Some(path))
                    .unwrap_or_else(|| panic!("missing routed entry {path}"))
            };

            assert!(matches!(
                entry("guide.rst").decision,
                ScoutDecision::Ingest {
                    targets: IndexTargets::Knowledge
                }
            ));
            assert!(entry("guide.rst").classification.is_text());

            assert!(matches!(
                entry("settings.toml").decision,
                ScoutDecision::Ingest {
                    targets: IndexTargets::CodeAndKnowledge
                }
            ));
            assert!(entry("settings.toml").classification.is_code());
            assert!(entry("settings.toml").classification.is_config);

            assert!(matches!(
                entry("page.html").decision,
                ScoutDecision::Ingest {
                    targets: IndexTargets::Code
                }
            ));
        }

        #[test]
        fn sensitive_path_is_ingested_like_any_text_file() {
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), ".env", "placeholder=true\n");

            let probed = std::sync::Mutex::new(Vec::new());
            let plan = scout_repository_with_io(
                tmp.path(),
                |path| std::fs::metadata(path),
                |path, _max_bytes| {
                    probed.lock().unwrap().push(path.to_path_buf());
                    Ok(Vec::new())
                },
            )
            .expect("sensitive paths must remain catalog-visible");

            let entry = plan
                .entries
                .iter()
                .find(|entry| entry.path.normalized_utf8.as_deref() == Some(".env"))
                .expect("sensitive path must remain in the scout catalog");
            assert!(
                matches!(&entry.decision, ScoutDecision::Ingest { .. }),
                "got {:?}",
                entry.decision
            );
        }

        /// The serial scout loop this module shipped before the per-file I/O
        /// moved onto the query pool, kept verbatim as the equivalence oracle.
        fn serial_scout_oracle<F, P>(
            discovered: Vec<DiscoveredEntry>,
            metadata_reader: F,
            mut probe_reader: P,
            mut issues: Vec<ScoutIssue>,
            cancel: Option<&AtomicBool>,
        ) -> Result<ScoutPlan>
        where
            F: Fn(&Path) -> std::io::Result<std::fs::Metadata>,
            P: FnMut(&Path, usize) -> std::io::Result<Vec<u8>>,
        {
            // The compatibility walk supplies path candidates only. Its metadata fallback
            // is not authoritative here: this observation either yields real metadata or a
            // typed issue, never a fabricated size.
            let mut admitted_content_bytes = 0u64;
            let limits = DiscoveryLimits::from_env();
            // Exact compact-JSON array framing for the canonical logical metadata records.
            let mut catalog_metadata_bytes = 2u64;
            let mut entries = Vec::with_capacity(discovered.len());
            let mut degraded = !issues.is_empty();

            for issue in &issues {
                catalog_metadata_bytes = account_catalog_metadata_record(
                    catalog_metadata_bytes,
                    &("issue", issue),
                    limits.max_catalog_metadata_bytes,
                )?;
            }

            // Spec 036 FR-020: one transient-retry budget for the whole scout.
            let retry_budget = os_response::current_budget();
            for mut entry in discovered {
                check_scout_cancelled(cancel)?;
                let (catalog_path, path_reason) = catalog_path_projection(&entry.relative_os_path);
                let public_id = catalog_path.public_id.clone();
                let metadata = match metadata_reader(&entry.absolute_path) {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        degraded = true;
                        let kind = crate::discovery::os_response::stored_kind_of(&error);
                        let issue = ScoutIssue {
                            path_id: Some(public_id),
                            safe_path: catalog_path.normalized_utf8.clone(),
                            kind: ScoutIssueKind::DirectoryEntryUnreadable { kind },
                            safe_message: "metadata unavailable".to_string(),
                        };
                        catalog_metadata_bytes = account_catalog_metadata_record(
                            catalog_metadata_bytes,
                            &("issue", &issue),
                            limits.max_catalog_metadata_bytes,
                        )?;
                        issues.push(issue);
                        let scouted_entry = ScoutedEntry {
                            path: catalog_path,
                            absolute_path: Some(entry.absolute_path),
                            stamp: FileStamp {
                                size: entry.file_size,
                                created_hint: None,
                                modified_hint: None,
                                platform_id: None,
                            },
                            language: entry.language,
                            classification: entry.classification,
                            decision: ScoutDecision::Unavailable {
                                stage: AccessStage::Metadata,
                                kind,
                            },
                        };
                        catalog_metadata_bytes = account_catalog_metadata_record(
                            catalog_metadata_bytes,
                            &(
                                "entry",
                                &scouted_entry.path,
                                scouted_entry.stamp.size,
                                &scouted_entry.language,
                                scouted_entry.classification,
                                &scouted_entry.decision,
                            ),
                            limits.max_catalog_metadata_bytes,
                        )?;
                        entries.push(scouted_entry);
                        continue;
                    }
                };

                entry.file_size = metadata.len();
                let decision = if let Some(reason) = path_reason {
                    ScoutDecision::MetadataOnly { reason }
                } else {
                    match scout_decision_for_discovered(&entry, entry.file_size, None) {
                        ScoutDecision::Ingest { .. } => match os_response::retry_transient(
                            &retry_budget,
                            Some(&entry.absolute_path),
                            || {
                                probe_reader(
                                    &entry.absolute_path,
                                    crate::domain::index::BINARY_SNIFF_BYTES,
                                )
                                .map_err(os_response::AccessFailure::capture)
                            },
                        ) {
                            Ok(sample) => scout_decision_for_discovered(
                                &entry,
                                entry.file_size,
                                Some(&sample),
                            ),
                            Err(cause) => {
                                degraded = true;
                                os_response::record_failure(&entry.absolute_path, &cause);
                                ScoutDecision::Unavailable {
                                    stage: AccessStage::Probe,
                                    kind: cause.stored_kind(),
                                }
                            }
                        },
                        terminal => terminal,
                    }
                };
                check_scout_cancelled(cancel)?;
                if matches!(decision, ScoutDecision::Ingest { .. }) {
                    admitted_content_bytes = admitted_content_bytes.saturating_add(entry.file_size);
                }
                let scouted_entry = ScoutedEntry {
                    path: catalog_path,
                    absolute_path: Some(entry.absolute_path),
                    stamp: FileStamp {
                        size: entry.file_size,
                        created_hint: metadata.created().ok(),
                        modified_hint: metadata.modified().ok(),
                        platform_id: None,
                    },
                    language: entry.language,
                    classification: entry.classification,
                    decision,
                };
                catalog_metadata_bytes = account_catalog_metadata_record(
                    catalog_metadata_bytes,
                    &(
                        "entry",
                        &scouted_entry.path,
                        scouted_entry.stamp.size,
                        &scouted_entry.language,
                        scouted_entry.classification,
                        &scouted_entry.decision,
                    ),
                    limits.max_catalog_metadata_bytes,
                )?;
                entries.push(scouted_entry);
            }

            entries.sort_by_cached_key(|entry| {
                scout_order_key(
                    entry.path.normalized_utf8.as_deref(),
                    Some(entry.path.public_id.as_str()),
                )
            });
            let collision_issues = path_identity_collision_issues(&entries);
            if !collision_issues.is_empty() {
                degraded = true;
                for issue in collision_issues {
                    catalog_metadata_bytes = account_catalog_metadata_record(
                        catalog_metadata_bytes,
                        &("issue", &issue),
                        limits.max_catalog_metadata_bytes,
                    )?;
                    issues.push(issue);
                }
            }
            issues.sort_by_cached_key(|issue| {
                scout_order_key(issue.safe_path.as_deref(), issue.path_id.as_deref())
            });

            Ok(ScoutPlan {
                coverage: if degraded {
                    CoverageStatus::Degraded
                } else {
                    CoverageStatus::Complete
                },
                usage: ManifestResourceUsage {
                    catalog_entries: entries.len() as u64,
                    catalog_metadata_bytes,
                    admitted_content_bytes,
                },
                entries,
                issues,
            })
        }

        /// The parallel per-file observation must produce the plan the serial
        /// loop did, verdict for verdict: ingest, binary, lockfile, sensitive
        /// path, ignored, metadata failure and probe failure, in one order.
        #[test]
        fn parallel_scout_matches_the_serial_oracle() {
            let tmp = TempDir::new().unwrap();
            for i in 0..40 {
                create_file(tmp.path(), &format!("src/m{i:02}.rs"), "fn f() {}\n");
            }
            create_file(tmp.path(), "nested/.ignore", "skipped.rs\n");
            create_file(tmp.path(), "nested/skipped.rs", "fn s() {}\n");
            create_file(tmp.path(), "nested/deep/.ignore", "*.tmp\n");
            create_file(tmp.path(), "nested/deep/kept.py", "x = 1\n");
            create_file(tmp.path(), "nested/deep/gone.tmp", "x\n");
            create_file(tmp.path(), ".env", "placeholder=true\n");
            create_file(tmp.path(), "Cargo.lock", "# lock\n");
            create_file(tmp.path(), "README.md", "# readme\n");
            create_file(tmp.path(), "no_metadata.rs", "fn n() {}\n");
            create_file(tmp.path(), "no_probe.rs", "fn p() {}\n");
            std::fs::write(tmp.path().join("blob.rs"), [0u8, 1, 2, 0, 255, 0]).unwrap();

            let metadata = |path: &Path| {
                if path.ends_with("no_metadata.rs") {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied))
                } else {
                    std::fs::metadata(path)
                }
            };
            let probe = |path: &Path, max_bytes: usize| {
                if path.ends_with("no_probe.rs") {
                    Err(io::Error::from(io::ErrorKind::NotFound))
                } else {
                    read_binary_probe(path, max_bytes)
                }
            };
            let (discovered, walk_issues) =
                discover_all_files_with_exclusions_and_issues_cancellable(
                    tmp.path(),
                    &SourceExclusions::default(),
                    None,
                )
                .expect("walk");
            let parallel = scout_entries_with_io(
                discovered.clone(),
                metadata,
                probe,
                walk_issues.clone(),
                None,
            )
            .expect("parallel scout");
            let serial = serial_scout_oracle(discovered, metadata, probe, walk_issues, None)
                .expect("serial scout");

            assert_eq!(format!("{parallel:?}"), format!("{serial:?}"));
            assert_eq!(parallel.coverage, CoverageStatus::Degraded);
            let decision_of = |name: &str| {
                parallel
                    .entries
                    .iter()
                    .find(|entry| entry.path.normalized_utf8.as_deref() == Some(name))
                    .map(|entry| entry.decision.clone())
            };
            assert!(matches!(
                decision_of("no_probe.rs"),
                Some(ScoutDecision::Unavailable {
                    stage: AccessStage::Probe,
                    ..
                })
            ));
            assert!(matches!(
                decision_of("no_metadata.rs"),
                Some(ScoutDecision::Unavailable {
                    stage: AccessStage::Metadata,
                    ..
                })
            ));
            assert!(decision_of("nested/skipped.rs").is_none());
            assert!(decision_of("nested/deep/gone.tmp").is_none());
            assert!(matches!(
                decision_of("src/m07.rs"),
                Some(ScoutDecision::Ingest { .. })
            ));
        }

        /// A root that IS `.aws` leaves the relative path `credentials`, which
        /// no anchored rule matches; the absolute path still does.
        #[test]
        fn credential_file_under_a_credential_directory_root_is_masked_by_path() {
            let parent = TempDir::new().unwrap();
            let root = parent.path().join(".aws");
            std::fs::create_dir(&root).unwrap();
            let value = ["Qm7XkR2v", "Tz9WbN4pLs8H"].concat();
            let prefix = "region = ";
            create_file(&root, "credentials", &format!("{prefix}{value}\n"));

            let plan = scout_repository_with_io(
                &root,
                |path| std::fs::metadata(path),
                |_path, _max_bytes| Ok(Vec::new()),
            )
            .expect("scout the modeled credential directory");
            let entry = plan
                .entries
                .iter()
                .find(|entry| entry.path.normalized_utf8.as_deref() == Some("credentials"))
                .expect("the credential file must stay catalog-visible");
            assert!(
                matches!(&entry.decision, ScoutDecision::Ingest { .. }),
                "got {:?}",
                entry.decision
            );
            let bytes = std::fs::read(root.join("credentials")).unwrap();
            assert!(
                crate::knowledge::masking::compute_masks(None, "credentials", &bytes).is_empty()
            );
            let masks =
                crate::knowledge::masking::compute_masks(Some(&root), "credentials", &bytes);
            assert_eq!(masks.len(), 1, "{masks:?}");
            assert_eq!(masks[0].rule_id, "path.cloud-credential-store");
            assert_eq!(
                (masks[0].start, masks[0].end),
                (prefix.len(), prefix.len() + value.len())
            );
        }

        #[test]
        fn scout_binary_probe_never_exceeds_binary_sniff_bytes() {
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "notes.txt", "plain text");
            create_file(tmp.path(), "model.gguf", "catalog only");
            std::fs::File::create(tmp.path().join("huge.log"))
                .unwrap()
                .set_len(HARD_SKIP_BYTES + 1)
                .unwrap();

            let probes = std::sync::Mutex::new(Vec::new());
            let plan = scout_repository_with_io(
                tmp.path(),
                |path| std::fs::metadata(path),
                |path, max_bytes| {
                    probes.lock().unwrap().push((
                        path.file_name().unwrap().to_string_lossy().into_owned(),
                        max_bytes,
                    ));
                    Ok(Vec::new())
                },
            )
            .expect("bounded probing must produce a scout plan");

            assert_eq!(plan.entries.len(), 3);
            assert_eq!(
                probes.into_inner().unwrap(),
                vec![(
                    "notes.txt".to_string(),
                    crate::domain::index::BINARY_SNIFF_BYTES
                )],
                "only undecided candidates may be probed, through the exact hard bound"
            );
        }

        #[test]
        fn scout_case_fold_pair_is_total_and_failure_is_per_entry() {
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "lower.rs", "pub fn lower() {}");
            create_file(tmp.path(), "upper.rs", "pub fn upper() {}");

            let lower_path = tmp.path().join("lower.rs");
            let candidates = vec![
                DiscoveredEntry {
                    relative_path: "a.rs".to_string(),
                    relative_os_path: PathBuf::from("a.rs"),
                    absolute_path: lower_path.clone(),
                    file_size: 0,
                    language: Some(LanguageId::Rust),
                    classification: FileClassification::for_code_path("a.rs"),
                },
                DiscoveredEntry {
                    relative_path: "A.rs".to_string(),
                    relative_os_path: PathBuf::from("A.rs"),
                    absolute_path: tmp.path().join("upper.rs"),
                    file_size: 0,
                    language: Some(LanguageId::Rust),
                    classification: FileClassification::for_code_path("A.rs"),
                },
            ];

            let complete = scout_entries_with_io(
                candidates.clone(),
                |path| std::fs::metadata(path),
                |_path, _max_bytes| Ok(Vec::new()),
                Vec::new(),
                None,
            )
            .expect("case-fold pair must remain scoutable");
            let ordered_paths = complete
                .entries
                .iter()
                .map(|entry| entry.path.normalized_utf8.as_deref().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(ordered_paths, ["A.rs", "a.rs"]);
            assert_ne!(
                complete.entries[0].path.public_id,
                complete.entries[1].path.public_id
            );
            assert_eq!(complete.coverage, CoverageStatus::Degraded);
            assert_eq!(complete.issues.len(), 2);
            assert!(
                complete
                    .issues
                    .iter()
                    .all(|issue| issue.kind == ScoutIssueKind::PathIdentityCollision)
            );
            assert_eq!(
                complete
                    .issues
                    .iter()
                    .filter_map(|issue| issue.safe_path.as_deref())
                    .collect::<Vec<_>>(),
                ["A.rs", "a.rs"]
            );

            let degraded = scout_entries_with_io(
                candidates,
                |path| {
                    if path == lower_path {
                        Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "injected per-entry failure",
                        ))
                    } else {
                        std::fs::metadata(path)
                    }
                },
                |_path, _max_bytes| Ok(Vec::new()),
                Vec::new(),
                None,
            )
            .expect("one failed case-fold peer must not abort the other");

            assert_eq!(degraded.coverage, CoverageStatus::Degraded);
            assert_eq!(degraded.entries.len(), 2);
            let unavailable = degraded
                .entries
                .iter()
                .find(|entry| entry.path.normalized_utf8.as_deref() == Some("a.rs"))
                .expect("metadata failure must retain the failed peer");
            assert!(matches!(
                unavailable.decision,
                ScoutDecision::Unavailable {
                    stage: crate::domain::AccessStage::Metadata,
                    kind: crate::domain::AccessErrorKind::PermissionDenied,
                }
            ));
            assert_ne!(
                degraded.entries[0].path.public_id,
                degraded.entries[1].path.public_id
            );
            assert_eq!(
                degraded
                    .issues
                    .iter()
                    .filter(|issue| matches!(
                        issue.kind,
                        ScoutIssueKind::DirectoryEntryUnreadable { .. }
                    ))
                    .count(),
                1
            );
            assert_eq!(
                degraded
                    .issues
                    .iter()
                    .filter(|issue| issue.kind == ScoutIssueKind::PathIdentityCollision)
                    .count(),
                2
            );
        }

        #[test]
        fn non_utf8_path_is_opaque_catalog_only_without_lossy_collision() {
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "first.rs", "pub fn first() {}");
            create_file(tmp.path(), "second.rs", "pub fn second() {}");

            let first_opaque = opaque_relative_path(0xd800);
            let second_opaque = opaque_relative_path(0xd801);
            assert_eq!(
                first_opaque.to_string_lossy(),
                second_opaque.to_string_lossy(),
                "fixture must prove two native identities collide under lossy conversion"
            );

            let candidates = vec![
                DiscoveredEntry {
                    relative_path: first_opaque.to_string_lossy().into_owned(),
                    relative_os_path: first_opaque,
                    absolute_path: tmp.path().join("first.rs"),
                    file_size: 0,
                    language: Some(LanguageId::Rust),
                    classification: FileClassification::for_code_path("first.rs"),
                },
                DiscoveredEntry {
                    relative_path: second_opaque.to_string_lossy().into_owned(),
                    relative_os_path: second_opaque,
                    absolute_path: tmp.path().join("second.rs"),
                    file_size: 0,
                    language: Some(LanguageId::Rust),
                    classification: FileClassification::for_code_path("second.rs"),
                },
            ];

            let probe_count = std::sync::atomic::AtomicUsize::new(0);
            let plan = scout_entries_with_io(
                candidates,
                |path| std::fs::metadata(path),
                |_path, _max_bytes| {
                    probe_count.fetch_add(1, Ordering::Relaxed);
                    Ok(Vec::new())
                },
                Vec::new(),
                None,
            )
            .expect("opaque paths must remain catalogable");

            assert_eq!(plan.entries.len(), 2);
            assert_eq!(probe_count.load(Ordering::Relaxed), 0);
            assert!(
                plan.entries
                    .iter()
                    .all(|entry| entry.path.normalized_utf8.is_none())
            );
            assert_ne!(
                plan.entries[0].path.public_id,
                plan.entries[1].path.public_id
            );
            assert!(plan.entries.iter().all(|entry| matches!(
                entry.decision,
                ScoutDecision::MetadataOnly {
                    reason: MetadataOnlyReason::UnsupportedPathEncoding
                }
            )));
        }

        #[test]
        fn unsafe_or_oversized_path_is_opaque_without_retaining_spelling() {
            let tmp = TempDir::new().unwrap();
            create_file(tmp.path(), "payload.md", "# safe payload");
            let absolute_path = tmp.path().join("payload.md");
            let oversized = "x".repeat(MAX_CATALOG_SAFE_PATH_BYTES + 1);
            let candidates = vec![
                DiscoveredEntry {
                    relative_path: "unsafe".to_string(),
                    relative_os_path: PathBuf::from("line\nbreak.md"),
                    absolute_path: absolute_path.clone(),
                    file_size: 0,
                    language: None,
                    classification: FileClassification::for_code_path("payload.md"),
                },
                DiscoveredEntry {
                    relative_path: "oversized".to_string(),
                    relative_os_path: PathBuf::from(&oversized),
                    absolute_path,
                    file_size: 0,
                    language: None,
                    classification: FileClassification::for_code_path("payload.md"),
                },
            ];

            let probe_count = std::sync::atomic::AtomicUsize::new(0);
            let plan = scout_entries_with_io(
                candidates,
                |path| std::fs::metadata(path),
                |_path, _max_bytes| {
                    probe_count.fetch_add(1, Ordering::Relaxed);
                    Ok(Vec::new())
                },
                Vec::new(),
                None,
            )
            .expect("unsafe path metadata must remain catalogable by opaque ID");

            assert_eq!(probe_count.load(Ordering::Relaxed), 0);
            assert_eq!(plan.entries.len(), 2);
            assert!(
                plan.entries
                    .iter()
                    .all(|entry| entry.path.normalized_utf8.is_none())
            );
            assert_ne!(
                plan.entries[0].path.public_id,
                plan.entries[1].path.public_id
            );
            assert!(plan.entries.iter().any(|entry| matches!(
                entry.decision,
                ScoutDecision::MetadataOnly {
                    reason: MetadataOnlyReason::UnsupportedPathEncoding
                }
            )));
            assert!(plan.entries.iter().any(|entry| matches!(
                entry.decision,
                ScoutDecision::MetadataOnly {
                    reason: MetadataOnlyReason::PathMetadataTooLarge
                }
            )));
            assert!(plan.entries.iter().all(|entry| {
                entry.path.normalized_utf8.as_deref() != Some(oversized.as_str())
            }));
        }
    }

    // ── `.git` fast-path sensitive-root guard (find_project_root) ──
    //
    // A `.git` planted under a forbidden/sensitive ancestor must NOT be selected
    // as the project root; a genuine project `.git` still is. We exercise the
    // guard helper `is_forbidden_root` that the fast-path now consults, on
    // synthetic sensitive shapes, plus a positive case for an ordinary repo.
    mod git_fast_path_guard {
        use super::*;

        #[test]
        fn ordinary_project_with_git_is_not_forbidden() {
            // A normal temp project dir is not sensitive/forbidden, so a `.git`
            // there would be selected by the fast-path.
            let tmp = TempDir::new().unwrap();
            fs::create_dir_all(tmp.path().join(".git")).unwrap();
            assert!(
                !is_forbidden_root(tmp.path()),
                "an ordinary project dir must remain selectable as a git root"
            );
        }

        #[cfg(not(target_os = "windows"))]
        #[test]
        fn sensitive_unix_root_with_git_is_forbidden() {
            // `/etc` is sensitive; a planted `/etc/.git` must NOT be selected.
            // We assert the guard the fast-path consults rejects the root itself,
            // independent of whether the path exists on the test host.
            assert!(
                is_forbidden_root(Path::new("/etc")),
                "/etc must be forbidden even if a `.git` is planted there"
            );
            assert!(crate::paths::is_sensitive_path(Path::new("/etc")));
        }

        #[cfg(target_os = "windows")]
        #[test]
        fn sensitive_windows_root_with_git_is_forbidden() {
            // A bare drive root and the Windows user container are sensitive; a
            // planted `.git` there must NOT be selected by the fast-path.
            assert!(is_forbidden_root(Path::new("C:\\Windows")));
            assert!(crate::paths::is_sensitive_path(Path::new("C:\\Windows")));
        }
    }

    // WSL DrvFs Windows-profile / drive-root guard (rule 4c).
    //
    // These exercise the pure path-shape helper `is_wsl_windows_container_path`,
    // which is independent of the WSL probe and therefore deterministic on any
    // non-Windows host (CI, macOS, native Linux). The helper only exists on
    // non-Windows targets, so the whole group is gated to match.
    #[cfg(not(target_os = "windows"))]
    mod wsl_drvfs {
        use super::*;

        // --- forbidden: the broad container roots that caused the hang ---

        #[test]
        fn blocks_bare_drive_root() {
            assert!(is_wsl_windows_container_path(Path::new("/mnt/c")));
            assert!(is_wsl_windows_container_path(Path::new("/mnt/d")));
        }

        #[test]
        fn blocks_users_container() {
            assert!(is_wsl_windows_container_path(Path::new("/mnt/c/Users")));
        }

        #[test]
        fn blocks_bare_profile_root() {
            // The exact reported hang path.
            assert!(is_wsl_windows_container_path(Path::new(
                "/mnt/c/Users/poslj"
            )));
        }

        #[test]
        fn blocks_other_drive_profile() {
            assert!(is_wsl_windows_container_path(Path::new(
                "/mnt/d/Users/alice"
            )));
        }

        #[test]
        fn blocks_case_insensitive_users_segment() {
            // DrvFs is case-insensitive but canonicalize is case-preserving, so
            // `cd /mnt/c/users/...` reaches the identical Windows tree. All
            // casings of the profile container/root must be caught.
            assert!(is_wsl_windows_container_path(Path::new("/mnt/c/users")));
            assert!(is_wsl_windows_container_path(Path::new(
                "/mnt/c/USERS/poslj"
            )));
            assert!(is_wsl_windows_container_path(Path::new(
                "/mnt/c/UsErS/poslj"
            )));
        }

        // --- allowed: deep projects and lookalikes must stay indexable ---

        #[test]
        fn allows_deep_project_under_profile() {
            // A non-git project kept under the profile must NOT be forbidden;
            // the .git fast-path handles real repos, and deep dirs are scoped.
            assert!(!is_wsl_windows_container_path(Path::new(
                "/mnt/c/Users/poslj/dev/my-lib"
            )));
            assert!(!is_wsl_windows_container_path(Path::new(
                "/mnt/c/Users/poslj/Documents/project"
            )));
        }

        #[test]
        fn allows_non_users_mount_project() {
            assert!(!is_wsl_windows_container_path(Path::new(
                "/mnt/c/code/proj"
            )));
        }

        #[test]
        fn allows_users_named_deeper() {
            // A dir literally named Users but NOT at the /mnt/<drive>/Users
            // position must stay allowed (guards against over-broad matching).
            assert!(!is_wsl_windows_container_path(Path::new(
                "/mnt/c/code/Users"
            )));
        }

        #[test]
        fn allows_non_mnt_paths() {
            // Genuine Linux paths with a Users dir are not under /mnt.
            assert!(!is_wsl_windows_container_path(Path::new("/srv/Users/bob")));
            assert!(!is_wsl_windows_container_path(Path::new("/home/robert")));
        }

        #[test]
        fn allows_multichar_second_segment() {
            // comps[1] must be a single ASCII letter; multi-char (a real mount
            // name, not a drive) is allowed.
            assert!(!is_wsl_windows_container_path(Path::new("/mnt/cc/Users/x")));
            assert!(!is_wsl_windows_container_path(Path::new(
                "/mnt/wsl/Users/x"
            )));
        }

        #[test]
        fn allows_lookalike_prefixes() {
            // Substring/prefix lookalikes must not collide with `Users`.
            assert!(!is_wsl_windows_container_path(Path::new(
                "/mnt/c/Users-data/proj"
            )));
            assert!(!is_wsl_windows_container_path(Path::new(
                "/mnt/c/UserStuff/proj"
            )));
        }

        #[test]
        fn allows_bare_mnt() {
            assert!(!is_wsl_windows_container_path(Path::new("/mnt")));
        }

        #[test]
        fn parent_dir_escape_does_not_misfire() {
            // `..` is popped lexically rather than dropped, so a path whose real
            // target is a non-Users dir is not falsely forbidden.
            assert!(!is_wsl_windows_container_path(Path::new(
                "/mnt/c/Users/../code/proj"
            )));
            // `..` popping past the root yields no match (not a panic / false true).
            assert!(!is_wsl_windows_container_path(Path::new("/mnt/c/../..")));
        }
    }

    /// TR-03 / FR-013: the `SYMFORGE_WORKSPACE_ROOT` cold-start override is
    /// honored for a real directory and rejected (via the shared trust-boundary
    /// guard) for a sensitive/broad one — it can never widen what is auto-indexed.
    mod workspace_root_override {
        use super::*;
        use std::ffi::{OsStr, OsString};
        use std::sync::Mutex;

        // Serializes env mutation; `SYMFORGE_WORKSPACE_ROOT` is process-global.
        static ENV_LOCK: Mutex<()> = Mutex::new(());

        struct RootEnvGuard {
            prev: Option<OsString>,
            claude_prev: Option<OsString>,
        }

        #[allow(unsafe_code)] // test-only env guard; mutation serialized by ENV_LOCK.
        impl RootEnvGuard {
            fn set(value: Option<&str>) -> Self {
                Self::set_os(value.map(OsStr::new))
            }

            fn set_os(value: Option<&OsStr>) -> Self {
                let prev = std::env::var_os(WORKSPACE_ROOT_ENV);
                // Discovery reads `CLAUDE_PROJECT_DIR` too, and a test run from
                // inside Claude Code inherits it: clear it so the CWD-based
                // expectations below hold. Restored on drop.
                let claude_prev = std::env::var_os(CLAUDE_PROJECT_DIR_ENV);
                // SAFETY: serialized by ENV_LOCK held by the caller.
                unsafe {
                    match value {
                        Some(v) => std::env::set_var(WORKSPACE_ROOT_ENV, v),
                        None => std::env::remove_var(WORKSPACE_ROOT_ENV),
                    }
                    std::env::remove_var(CLAUDE_PROJECT_DIR_ENV);
                }
                Self { prev, claude_prev }
            }
        }

        #[allow(unsafe_code)] // test-only env guard; restores serialized state.
        impl Drop for RootEnvGuard {
            fn drop(&mut self) {
                // SAFETY: serialized by ENV_LOCK.
                unsafe {
                    match &self.prev {
                        Some(v) => std::env::set_var(WORKSPACE_ROOT_ENV, v),
                        None => std::env::remove_var(WORKSPACE_ROOT_ENV),
                    }
                    match &self.claude_prev {
                        Some(v) => std::env::set_var(CLAUDE_PROJECT_DIR_ENV, v),
                        None => std::env::remove_var(CLAUDE_PROJECT_DIR_ENV),
                    }
                }
            }
        }

        #[test]
        fn honors_a_real_workspace_directory() {
            let _lock = ENV_LOCK.lock().unwrap();
            let workspace = TempDir::new().unwrap();
            let _guard = RootEnvGuard::set(Some(&workspace.path().display().to_string()));

            let resolved = workspace_root_env_override().expect("real dir must resolve");
            let resolved = resolved.canonicalize().unwrap_or(resolved);
            let expected = workspace.path().canonicalize().unwrap();
            assert_eq!(resolved, expected);
        }

        #[cfg(unix)]
        #[test]
        fn workspace_override_preserves_trailing_space_path_identity() {
            let _lock = ENV_LOCK.lock().unwrap();
            let parent = TempDir::new().unwrap();
            let plain = parent.path().join("repo");
            let spaced = parent.path().join("repo ");
            std::fs::create_dir(&plain).unwrap();
            std::fs::create_dir(&spaced).unwrap();
            let spaced_text = spaced.to_str().expect("UTF-8 fixture");
            let _guard = RootEnvGuard::set(Some(spaced_text));

            let resolved = workspace_root_env_override().expect("spaced root must resolve");
            assert_eq!(resolved, spaced.canonicalize().unwrap());
            assert_ne!(resolved, plain.canonicalize().unwrap());
        }

        #[cfg(unix)]
        #[test]
        fn non_utf8_workspace_override_never_falls_back_to_cwd() {
            use std::os::unix::ffi::OsStringExt;

            let _lock = ENV_LOCK.lock().unwrap();
            let unset = RootEnvGuard::set(None);
            assert!(
                find_project_root().is_some(),
                "anti-vacuity: the test CWD must provide a fallback workspace"
            );
            drop(unset);

            let parent = TempDir::new().unwrap();
            let opaque = parent
                .path()
                .join(OsString::from_vec(vec![b'r', b'e', b'p', b'o', 0xff]));
            std::fs::create_dir(&opaque).unwrap();
            let _guard = RootEnvGuard::set_os(Some(opaque.as_os_str()));

            assert!(workspace_root_env_override().is_none());
            assert!(workspace_root_env_is_authoritative());
            assert!(
                find_project_root().is_none(),
                "an explicit non-UTF-8 root must refuse instead of selecting the CWD repository"
            );
        }

        #[test]
        fn ignores_empty_and_missing_paths() {
            let _lock = ENV_LOCK.lock().unwrap();
            let _empty = RootEnvGuard::set(Some("   "));
            assert!(workspace_root_env_override().is_none());

            let _missing = RootEnvGuard::set(Some("/no/such/symforge/workspace/xyzzy"));
            assert!(workspace_root_env_override().is_none());

            let _unset = RootEnvGuard::set(None);
            assert!(workspace_root_env_override().is_none());
        }

        /// Sets `CLAUDE_PROJECT_DIR` for one test and restores it on drop.
        /// Mutation is serialized by the `ENV_LOCK` the caller holds.
        /// Holds [`ClaudeProjectDirTestPermit`] so discovery consults the env
        /// despite suite-wide inheritance isolation under `__test-internals`.
        #[allow(unsafe_code)] // test-only env guard; mutation serialized by ENV_LOCK.
        struct ClaudeDirGuard {
            prev: Option<OsString>,
            _permit: ClaudeProjectDirTestPermit,
        }

        #[allow(unsafe_code)] // test-only env guard; mutation serialized by ENV_LOCK.
        impl ClaudeDirGuard {
            fn set(value: Option<&str>) -> Self {
                // Enter the permit BEFORE mutating so a concurrent/earlier
                // blanking Once cannot clear what we are about to set.
                let permit = ClaudeProjectDirTestPermit::enter();
                let prev = std::env::var_os(CLAUDE_PROJECT_DIR_ENV);
                // SAFETY: serialized by ENV_LOCK held by the caller.
                unsafe {
                    match value {
                        Some(v) => std::env::set_var(CLAUDE_PROJECT_DIR_ENV, v),
                        None => std::env::remove_var(CLAUDE_PROJECT_DIR_ENV),
                    }
                }
                Self {
                    prev,
                    _permit: permit,
                }
            }
        }

        #[allow(unsafe_code)] // test-only env guard; restores serialized state.
        impl Drop for ClaudeDirGuard {
            fn drop(&mut self) {
                // SAFETY: serialized by ENV_LOCK.
                unsafe {
                    match &self.prev {
                        Some(v) => std::env::set_var(CLAUDE_PROJECT_DIR_ENV, v),
                        None => std::env::remove_var(CLAUDE_PROJECT_DIR_ENV),
                    }
                }
            }
        }

        fn canonical(dir: &TempDir) -> PathBuf {
            dir.path().canonicalize().unwrap()
        }

        /// `<tmp>/repo` holding a `.git` directory, plus its `src` subdirectory.
        fn repo_with_src() -> (TempDir, PathBuf) {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            std::fs::create_dir_all(repo.join("src")).unwrap();
            (tmp, repo)
        }

        /// What discovery answers from the CWD alone, with the overrides cleared.
        fn cwd_only_root() -> Option<PathBuf> {
            let _ws = RootEnvGuard::set(None);
            find_project_root()
        }

        #[test]
        fn cwd_walk_requires_a_git_checkout_root() {
            let plain = TempDir::new().unwrap();
            assert_eq!(
                root_from_walk(plain.path(), RootCandidateSource::LaunchCwd, false),
                None,
                "a plain folder (no .git) must not be auto-bound as launch cwd"
            );

            let (_tmp, repo) = repo_with_src();
            assert_eq!(
                root_from_walk(&repo.join("src"), RootCandidateSource::LaunchCwd, false),
                Some(repo.canonicalize().unwrap()),
                "a nested cwd inside a git checkout still binds the checkout root"
            );
        }

        #[test]
        fn claude_project_dir_starts_the_git_walk() {
            let _lock = ENV_LOCK.lock().unwrap();
            let (_tmp, repo) = repo_with_src();
            let _ws = RootEnvGuard::set(None);
            let _claude = ClaudeDirGuard::set(Some(&repo.join("src").display().to_string()));

            assert_eq!(
                find_project_root(),
                Some(repo.canonicalize().unwrap()),
                "a session opened in repo/src must still bind repo, not repo/src"
            );
            assert!(
                !workspace_root_env_is_authoritative(),
                "CLAUDE_PROJECT_DIR must not become an authoritative override"
            );
        }

        #[test]
        fn claude_project_dir_without_a_git_root_binds_itself() {
            let _lock = ENV_LOCK.lock().unwrap();
            let project = TempDir::new().unwrap();
            let _ws = RootEnvGuard::set(None);
            let _claude = ClaudeDirGuard::set(Some(&project.path().display().to_string()));

            assert_eq!(find_project_root(), Some(canonical(&project)));
        }

        #[test]
        fn workspace_env_outranks_claude_project_dir() {
            let _lock = ENV_LOCK.lock().unwrap();
            let explicit = TempDir::new().unwrap();
            let (_tmp, repo) = repo_with_src();
            let _ws = RootEnvGuard::set(Some(&explicit.path().display().to_string()));
            let _claude = ClaudeDirGuard::set(Some(&repo.display().to_string()));

            assert_eq!(find_project_root(), Some(canonical(&explicit)));
        }

        #[test]
        fn unexpanded_workspace_placeholder_falls_through_to_claude_project_dir() {
            let _lock = ENV_LOCK.lock().unwrap();
            let (_tmp, repo) = repo_with_src();
            let _ws = RootEnvGuard::set(Some("${workspaceFolder}"));
            let _claude = ClaudeDirGuard::set(Some(&repo.join("src").display().to_string()));

            assert_eq!(find_project_root(), Some(repo.canonicalize().unwrap()));
        }

        #[test]
        fn unusable_claude_project_dir_falls_through_to_the_cwd_walk() {
            let _lock = ENV_LOCK.lock().unwrap();
            let baseline = cwd_only_root();
            assert!(
                baseline.is_some(),
                "anti-vacuity: the test CWD must resolve"
            );
            let home = dirs::home_dir().expect("a home directory to refuse");
            for unusable in [
                "/no/such/symforge/claude/dir".to_string(),
                "   ".to_string(),
                home.display().to_string(),
            ] {
                let _ws = RootEnvGuard::set(None);
                let _claude = ClaudeDirGuard::set(Some(&unusable));
                assert_eq!(
                    find_project_root(),
                    baseline,
                    "CLAUDE_PROJECT_DIR={unusable:?}"
                );
            }
        }

        #[cfg(unix)]
        #[allow(unsafe_code)] // test-only env mutation; serialized by ENV_LOCK.
        #[test]
        fn non_utf8_claude_project_dir_falls_through_instead_of_refusing() {
            use std::os::unix::ffi::OsStringExt;

            let _lock = ENV_LOCK.lock().unwrap();
            let baseline = cwd_only_root();
            assert!(
                baseline.is_some(),
                "anti-vacuity: the test CWD must resolve"
            );
            let _ws = RootEnvGuard::set(None);
            let opaque = OsString::from_vec(vec![b'/', b't', b'm', b'p', b'/', 0xff]);
            // Hold the consultation permit so isolation does not blank this
            // deliberate non-UTF-8 value before we read it.
            let _permit = ClaudeProjectDirTestPermit::enter();
            // SAFETY: serialized by ENV_LOCK held above.
            unsafe {
                std::env::set_var(CLAUDE_PROJECT_DIR_ENV, &opaque);
            }
            let found = find_project_root();
            // SAFETY: as above.
            unsafe {
                std::env::remove_var(CLAUDE_PROJECT_DIR_ENV);
            }
            assert_eq!(
                found, baseline,
                "a hint that cannot be read must fall through, unlike the explicit override"
            );
        }

        /// RED→GREEN canary: an inherited `CLAUDE_PROJECT_DIR` must not bind the
        /// canary as the project root and must leave the canary directory byte-
        /// identical (no `.symforge/` ledger writes, no new entries).
        #[allow(unsafe_code)] // test-only env mutation; serialized by ENV_LOCK.
        #[test]
        fn inherited_claude_project_dir_does_not_bind_or_mutate_canary() {
            let _lock = ENV_LOCK.lock().unwrap();
            let canary = TempDir::new().unwrap();
            let marker = canary.path().join("CANARY_MARKER");
            std::fs::write(&marker, b"keep").unwrap();
            let entries_before: Vec<_> = std::fs::read_dir(canary.path())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();

            // Clear workspace override so CLAUDE_PROJECT_DIR would otherwise win.
            let _ws = RootEnvGuard::set(None);
            // Simulate inheritance WITHOUT a deliberate-test permit.
            // SAFETY: ENV_LOCK held.
            unsafe {
                std::env::set_var(CLAUDE_PROJECT_DIR_ENV, canary.path().as_os_str());
            }

            let resolved = find_project_root();
            let canary_canon = canary.path().canonicalize().unwrap();
            let resolved_canon = resolved
                .as_ref()
                .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()));

            // SAFETY: ENV_LOCK held; leave the var blank for subsequent tests.
            unsafe {
                std::env::remove_var(CLAUDE_PROJECT_DIR_ENV);
            }

            assert_ne!(
                resolved_canon,
                Some(canary_canon),
                "inherited CLAUDE_PROJECT_DIR must not bind the canary as project root; got {resolved:?}"
            );
            assert!(
                marker.exists() && std::fs::read(&marker).unwrap() == b"keep",
                "canary marker must be untouched"
            );
            assert!(
                !canary.path().join(".symforge").exists(),
                "canary must not receive a .symforge directory from the suite"
            );
            let entries_after: Vec<_> = std::fs::read_dir(canary.path())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(
                entries_before, entries_after,
                "canary directory entries must be unchanged"
            );
        }

        #[test]
        fn rejects_a_forbidden_home_dir_override() {
            let _lock = ENV_LOCK.lock().unwrap();
            let Some(home) = home_dir() else {
                return; // no home dir in this environment; nothing to assert
            };
            let _guard = RootEnvGuard::set(Some(&home.display().to_string()));
            assert!(
                workspace_root_env_override().is_none(),
                "the forbidden home dir must be rejected by the shared trust-boundary guard"
            );
        }
    }

    // ── MCP-roots workspace resolution: pure precedence + URI parsing ──
    //
    // These exercise `resolve_workspace_root`/`parse_root_uri` with explicit
    // arguments (no process global state), so they need neither the env lock
    // nor a real launch CWD. The keystone case — no usable CWD and no env, a
    // client root resolving the workspace — is asserted directly.
    mod roots_workspace_resolution {
        use super::*;

        /// Build a `file://` URI for a real path in the host-native form so the
        /// assertion holds on both Windows (`file:///C:/...`) and Unix
        /// (`file:///home/...`). Percent-encoding is not applied; a dedicated
        /// test covers decode.
        fn file_uri(path: &std::path::Path) -> String {
            let s = path.display().to_string().replace('\\', "/");
            if s.starts_with('/') {
                format!("file://{s}")
            } else {
                // Windows drive path: `C:/proj` -> `file:///C:/proj`.
                format!("file:///{s}")
            }
        }

        #[test]
        fn client_root_wins_over_forbidden_cwd_and_no_env() {
            // The keystone: launch CWD is the forbidden home dir (so the CWD
            // walk yields None via find_project_root), no env override, and the
            // MCP client declares its open workspace folder. The client root
            // MUST resolve the workspace.
            let workspace = TempDir::new().unwrap();
            let uri = file_uri(workspace.path());

            // `cwd_root` is None exactly as `find_project_root` returns for a
            // forbidden home/system CWD — the bug condition.
            let resolved = resolve_workspace_root(None, std::slice::from_ref(&uri), None)
                .expect("a valid client root must resolve the workspace with no env and no CWD");
            let resolved = resolved.canonicalize().unwrap_or(resolved);
            let expected = workspace.path().canonicalize().unwrap();
            assert_eq!(
                resolved, expected,
                "client root must drive workspace resolution when CWD is unusable"
            );
        }

        #[test]
        fn env_override_beats_client_roots() {
            // Precedence rule 1: an explicit env-root candidate wins after the
            // shared resolver binds it to its canonical identity
            // over any client root, even a valid one.
            let env_ws = TempDir::new().unwrap();
            let client_ws = TempDir::new().unwrap();
            let client_uri = file_uri(client_ws.path());

            let resolved = resolve_workspace_root(
                Some(env_ws.path().to_path_buf()),
                std::slice::from_ref(&client_uri),
                None,
            )
            .expect("env override must resolve");
            assert_eq!(
                resolved,
                env_ws.path().canonicalize().unwrap(),
                "SYMFORGE_WORKSPACE_ROOT must take precedence over client roots"
            );
        }

        #[test]
        fn cwd_used_only_when_env_and_roots_absent() {
            // Precedence rule 3: with no env and no usable client roots, fall
            // back to the CWD candidate after the shared resolver binds it.
            let cwd_ws = TempDir::new().unwrap();
            let resolved = resolve_workspace_root(None, &[], Some(cwd_ws.path().to_path_buf()))
                .expect("CWD fallback must resolve");
            assert_eq!(resolved, cwd_ws.path().canonicalize().unwrap());
        }

        #[test]
        fn forbidden_client_root_is_skipped_not_fatal() {
            // A forbidden client root (home dir) must be skipped; a later valid
            // root in the same list still wins. Trust boundary holds: a client
            // cannot push a forbidden root past the guard.
            let Some(home) = home_dir() else {
                return; // no home dir in this environment
            };
            let valid = TempDir::new().unwrap();
            let roots = vec![file_uri(&home), file_uri(valid.path())];

            let resolved = resolve_workspace_root(None, &roots, None)
                .expect("a valid later root must resolve after a forbidden one is skipped");
            let resolved = resolved.canonicalize().unwrap_or(resolved);
            let expected = valid.path().canonicalize().unwrap();
            assert_eq!(resolved, expected);
        }

        #[test]
        fn all_forbidden_roots_yield_none_when_no_other_source() {
            let Some(home) = home_dir() else {
                return;
            };
            let roots = vec![file_uri(&home)];
            assert!(
                resolve_workspace_root(None, &roots, None).is_none(),
                "no env, all-forbidden roots, no CWD -> no workspace (must not widen trust)"
            );
        }

        #[test]
        fn automatic_protected_roots_stay_unbound_before_source_or_project_state_io() {
            let tmp = TempDir::new().unwrap();
            let protected = tmp.path().join("System32");
            std::fs::create_dir(&protected).unwrap();
            let protected_uri = file_uri(&protected);

            assert!(
                resolve_workspace_root(Some(protected.clone()), &[], None).is_none(),
                "workspace environment candidates must pass the shared root gate"
            );
            assert!(
                resolve_workspace_root(None, &[protected_uri], None).is_none(),
                "MCP client candidates must pass the shared root gate"
            );
            assert!(
                resolve_workspace_root(None, &[], Some(protected.clone())).is_none(),
                "launch-CWD candidates must pass the shared root gate"
            );
            assert!(
                !protected.join(".symforge").exists(),
                "rejected automatic roots must not receive per-project state"
            );
        }

        #[cfg(windows)]
        #[test]
        fn network_root_is_refused_before_any_filesystem_call() {
            for raw in [
                r"\\nonexistent-host.invalid\share",
                "//nonexistent-host.invalid/share",
                r"\\?\UNC\nonexistent-host.invalid\share",
                r"\\.\UNC\nonexistent-host.invalid\share",
                "//./UNC/nonexistent-host.invalid/share",
                r"\??\UNC\nonexistent-host.invalid\share",
                r"\\?\GLOBALROOT\Device\Mup\nonexistent-host.invalid\share",
                "//?/GLOBALROOT/Device/Mup/nonexistent-host.invalid/share",
                r"\\?\Global\UNC\nonexistent-host.invalid\share",
            ] {
                let started = std::time::Instant::now();
                let resolution = resolve_root_candidate_with(
                    Path::new(raw),
                    RootCandidateSource::ExplicitIndexFolder,
                    RootRequestMode::ExplicitIndexFolder {
                        allow_protected_root: true,
                    },
                    |_| panic!("filesystem probe for {raw}"),
                    |_| panic!("canonicalize for {raw}"),
                );
                assert!(
                    matches!(
                        resolution,
                        RootResolution::Unbound {
                            reason: UnboundReason::Refused(RootRefusalReason::NetworkPath),
                            ..
                        }
                    ),
                    "{raw}: {resolution:?}"
                );
                assert!(
                    started.elapsed() < std::time::Duration::from_millis(250),
                    "{raw}"
                );
            }
            let local = TempDir::new().unwrap();
            // Real canonicalize yields `\\?\X:\...`; the post-canonical check must
            // accept it.
            let verbatim = format!(r"\\?\{}", local.path().display());
            let accepted = resolve_root_candidate(
                Path::new(&verbatim),
                RootCandidateSource::ExplicitIndexFolder,
                RootRequestMode::ExplicitIndexFolder {
                    allow_protected_root: true,
                },
            );
            assert!(matches!(accepted, RootResolution::Bound(_)), "{accepted:?}");
        }

        #[cfg(windows)]
        #[test]
        fn root_canonicalizing_to_network_path_is_refused() {
            let local = TempDir::new().unwrap();
            let resolution = resolve_root_candidate_with(
                local.path(),
                RootCandidateSource::ExplicitIndexFolder,
                RootRequestMode::ExplicitIndexFolder {
                    allow_protected_root: false,
                },
                |_| true,
                |_| {
                    Ok(PathBuf::from(
                        r"\\?\UNC\nonexistent-host.invalid\share\repo",
                    ))
                },
            );
            assert!(
                matches!(
                    resolution,
                    RootResolution::Unbound {
                        reason: UnboundReason::Refused(RootRefusalReason::NetworkPath),
                        ..
                    }
                ),
                "{resolution:?}"
            );
        }
        #[test]
        fn device_or_uncanonicalizable_root_remains_nonindexable_with_override() {
            let override_mode = RootRequestMode::ExplicitIndexFolder {
                allow_protected_root: true,
            };
            // On Windows `\\.\` paths are refused by the earlier network check.
            let (device_namespace, expected) = if cfg!(windows) {
                (PathBuf::from(r"\\.\NUL"), RootRefusalReason::NetworkPath)
            } else {
                (
                    PathBuf::from("/dev/null"),
                    RootRefusalReason::DeviceOrSpecialNamespace,
                )
            };

            let device = resolve_root_candidate(
                &device_namespace,
                RootCandidateSource::ExplicitIndexFolder,
                override_mode,
            );
            assert!(
                matches!(
                    &device,
                    RootResolution::Unbound {
                        reason: UnboundReason::Refused(reason),
                        ..
                    } if *reason == expected
                ),
                "explicit protected-root authority must never authorize a device namespace: {device:?}"
            );

            let ordinary = TempDir::new().unwrap();
            let uncanonicalizable = resolve_root_candidate_with(
                ordinary.path(),
                RootCandidateSource::ExplicitIndexFolder,
                override_mode,
                |_| true,
                |_| Err(std::io::Error::other("injected canonicalization failure")),
            );
            assert!(
                matches!(
                    uncanonicalizable,
                    RootResolution::Unbound {
                        reason: UnboundReason::Refused(RootRefusalReason::CanonicalizationFailed),
                        ..
                    }
                ),
                "override must not turn an unknown canonical identity into a binding: {uncanonicalizable:?}"
            );
        }

        #[cfg(unix)]
        #[test]
        fn non_utf8_canonical_root_is_never_indexable() {
            use std::os::unix::ffi::OsStringExt;

            let canonical_root = PathBuf::from(std::ffi::OsString::from_vec(vec![
                b'/', b'w', b'o', b'r', b'k', b'/', b'a', 0xff, b'b',
            ]));
            let resolution = resolve_root_candidate_with(
                Path::new("utf8-alias"),
                RootCandidateSource::ExplicitIndexFolder,
                RootRequestMode::ExplicitIndexFolder {
                    allow_protected_root: true,
                },
                |_| true,
                |_| Ok(canonical_root.clone()),
            );

            assert!(matches!(
                resolution,
                RootResolution::Unbound {
                    reason: UnboundReason::Refused(RootRefusalReason::UnsupportedPathEncoding),
                    ..
                }
            ));
        }

        #[cfg(windows)]
        #[test]
        fn windows_verbatim_and_simplified_roots_share_project_id() {
            let root = TempDir::new().unwrap();
            let verbatim = root.path().canonicalize().unwrap();
            let simplified = dunce::canonicalize(root.path()).unwrap();

            assert_eq!(
                project_id_for_canonical_root(&verbatim),
                project_id_for_canonical_root(&simplified),
                "equivalent Windows canonical path spellings must select one user-local state identity"
            );
        }

        #[test]
        fn explicit_protected_root_uses_user_local_then_memory_only() {
            let tmp = TempDir::new().unwrap();
            let protected = tmp.path().join("System32");
            std::fs::create_dir(&protected).unwrap();
            let RootResolution::Bound(binding) = resolve_root_candidate(
                &protected,
                RootCandidateSource::ExplicitIndexFolder,
                RootRequestMode::ExplicitIndexFolder {
                    allow_protected_root: true,
                },
            ) else {
                panic!("the modeled protected root should bind with direct authority");
            };
            let user_state = tmp.path().join("private-user-state");

            let placement =
                resolve_state_placement_with(&binding, Some(user_state.clone()), |candidate| {
                    assert_eq!(candidate, user_state);
                    std::fs::create_dir_all(candidate)
                        .map_err(|error| crate::discovery::os_response::stored_kind_of(&error))
                });
            match placement {
                crate::domain::StatePlacement::UserLocal {
                    directory,
                    root_id,
                    reason: crate::domain::UserLocalPlacementReason::ExplicitProtected,
                } => {
                    assert_eq!(directory.as_path(), user_state);
                    assert_eq!(root_id, binding.root_id);
                }
                other => panic!("expected user-local placement, got {other:?}"),
            }
            assert!(!protected.join(".symforge").exists());

            let placement = resolve_state_placement_with(&binding, Some(user_state), |_| {
                Err(AccessErrorKind::PermissionDenied)
            });
            match placement {
                crate::domain::StatePlacement::MemoryOnly { failures } => {
                    assert_eq!(failures.len(), 1);
                    assert_eq!(
                        failures[0].location,
                        crate::domain::StateLocationKind::UserLocal
                    );
                    assert_eq!(failures[0].safe_reason, AccessErrorKind::PermissionDenied);
                }
                other => panic!("expected memory-only placement, got {other:?}"),
            }
            assert!(!protected.join(".symforge").exists());
        }

        #[test]
        fn readable_unwritable_project_relocates_state_without_retargeting_source() {
            let project = TempDir::new().unwrap();
            std::fs::write(project.path().join("lib.rs"), "pub fn readable() {}\n").unwrap();
            let RootResolution::Bound(binding) = resolve_root_candidate(
                project.path(),
                RootCandidateSource::ExplicitIndexFolder,
                RootRequestMode::ExplicitIndexFolder {
                    allow_protected_root: false,
                },
            ) else {
                panic!("ordinary readable project should bind");
            };
            let bound_source = binding.canonical_root.clone();
            let bound_id = binding.root_id.clone();
            let project_state = bound_source.join(".symforge");
            let user_base = TempDir::new().unwrap();
            let user_state = user_base.path().join("projects").join(&bound_id.0);
            let mut attempts = Vec::new();

            let placement =
                resolve_state_placement_with(&binding, Some(user_state.clone()), |candidate| {
                    attempts.push(candidate.to_path_buf());
                    if candidate == project_state {
                        Err(AccessErrorKind::PermissionDenied)
                    } else {
                        std::fs::create_dir_all(candidate)
                            .map_err(|error| crate::discovery::os_response::stored_kind_of(&error))
                    }
                });

            assert_eq!(attempts, vec![project_state.clone(), user_state.clone()]);
            assert_eq!(binding.canonical_root, bound_source);
            assert_eq!(binding.root_id, bound_id);
            assert!(std::fs::read_to_string(bound_source.join("lib.rs")).is_ok());
            assert!(!project_state.exists());
            match placement {
                StatePlacement::UserLocal {
                    directory,
                    root_id,
                    reason:
                        UserLocalPlacementReason::ProjectLocalUnavailable {
                            safe_reason: AccessErrorKind::PermissionDenied,
                        },
                } => {
                    assert_eq!(directory.as_path(), user_state);
                    assert_eq!(root_id, binding.root_id);
                }
                other => panic!("expected user-local fallback, got {other:?}"),
            }
        }

        #[test]
        fn project_symforge_symlink_or_reparse_point_uses_global_without_following() {
            let project = TempDir::new().unwrap();
            std::fs::write(project.path().join("lib.rs"), "pub fn readable() {}\n").unwrap();
            let RootResolution::Bound(binding) = resolve_root_candidate(
                project.path(),
                RootCandidateSource::ExplicitIndexFolder,
                RootRequestMode::ExplicitIndexFolder {
                    allow_protected_root: false,
                },
            ) else {
                panic!("ordinary readable project should bind");
            };

            let outside = TempDir::new().unwrap();
            let sentinel = outside.path().join("sentinel");
            std::fs::write(&sentinel, b"outside state remains untouched\n").unwrap();
            let project_state = binding.canonical_root.join(".symforge");
            #[cfg(unix)]
            let link_result = std::os::unix::fs::symlink(outside.path(), &project_state);
            #[cfg(windows)]
            let link_result = std::os::windows::fs::symlink_dir(outside.path(), &project_state);
            let linked = if let Err(error) = link_result {
                #[cfg(windows)]
                {
                    assert_eq!(error.raw_os_error(), Some(1314));
                    std::fs::write(&project_state, b"unsafe state entry\n").unwrap();
                    false
                }
                #[cfg(not(windows))]
                panic!("test host must support directory symlinks: {error}");
            } else {
                true
            };

            let user_base = TempDir::new().unwrap();
            let user_state = user_base.path().join("projects").join(&binding.root_id.0);
            let placement =
                resolve_state_placement_with(&binding, Some(user_state.clone()), |candidate| {
                    std::fs::create_dir_all(candidate)
                        .map_err(|error| crate::discovery::os_response::stored_kind_of(&error))?;
                    std::fs::write(candidate.join("prepared"), b"prepared\n")
                        .map_err(|error| crate::discovery::os_response::stored_kind_of(&error))
                });

            assert_eq!(
                std::fs::read(&sentinel).unwrap(),
                b"outside state remains untouched\n"
            );
            assert!(!outside.path().join("prepared").exists());
            if !linked {
                assert!(crate::paths::state_directory_entry_type_is_unsafe(
                    true, false, true
                ));
                assert_eq!(
                    std::fs::read(&project_state).unwrap(),
                    b"unsafe state entry\n"
                );
            }
            assert_eq!(
                std::fs::read(user_state.join("prepared")).unwrap(),
                b"prepared\n"
            );
            match placement {
                StatePlacement::UserLocal {
                    directory,
                    root_id,
                    reason:
                        UserLocalPlacementReason::ProjectLocalUnavailable {
                            safe_reason: AccessErrorKind::InvalidData,
                        },
                } => {
                    assert_eq!(directory.as_path(), user_state);
                    assert_eq!(root_id, binding.root_id);
                }
                other => panic!("expected user-local fallback, got {other:?}"),
            }
        }

        #[test]
        fn root_state_key_coalesces_aliases_and_isolates_repos_and_worktrees() {
            fn bind(root: &Path) -> RootBinding {
                let RootResolution::Bound(binding) = resolve_root_candidate(
                    root,
                    RootCandidateSource::ExplicitIndexFolder,
                    RootRequestMode::ExplicitIndexFolder {
                        allow_protected_root: false,
                    },
                ) else {
                    panic!("ordinary root should bind: {}", root.display());
                };
                binding
            }

            let parent_a = TempDir::new().unwrap();
            let parent_b = TempDir::new().unwrap();
            let repo_a = parent_a.path().join("same-name");
            let repo_b = parent_b.path().join("same-name");
            let linked_worktree = parent_a.path().join("linked-worktree");
            for root in [&repo_a, &repo_b, &linked_worktree] {
                std::fs::create_dir(root).unwrap();
            }
            std::fs::write(
                linked_worktree.join(".git"),
                format!("gitdir: {}/.git/worktrees/linked\n", repo_a.display()),
            )
            .unwrap();

            let primary = bind(&repo_a);
            let alias = bind(&repo_a.join("."));
            let same_basename_other_repo = bind(&repo_b);
            let worktree = bind(&linked_worktree);

            assert_eq!(primary.canonical_root, alias.canonical_root);
            assert_eq!(primary.root_id, alias.root_id);
            assert_ne!(primary.root_id, same_basename_other_repo.root_id);
            assert_ne!(primary.root_id, worktree.root_id);
            assert!(primary.root_id.0.starts_with("project-v1-"));
            assert_eq!(primary.root_id.0.len(), "project-v1-".len() + 64);
            assert!(!primary.root_id.0.contains("same-name"));
        }

        #[test]
        fn parse_root_uri_handles_file_scheme_and_raw_path() {
            let ws = TempDir::new().unwrap();
            let native = ws.path().to_path_buf();

            // file:// form round-trips to the same directory.
            let from_uri = parse_root_uri(&file_uri(ws.path())).expect("file:// URI must parse");
            assert_eq!(
                from_uri.canonicalize().unwrap(),
                native.canonicalize().unwrap()
            );

            // Raw (non-URI) path passes through verbatim for lenient clients.
            let raw = native.display().to_string();
            assert_eq!(parse_root_uri(&raw), Some(native.clone()));

            // Empty / whitespace -> None.
            assert_eq!(parse_root_uri("   "), None);
        }

        #[test]
        fn parse_root_uri_rejects_non_file_scheme() {
            assert_eq!(parse_root_uri("http://example.com/repo"), None);
            assert_eq!(parse_root_uri("https://example.com/repo"), None);
        }

        #[test]
        fn parse_root_uri_percent_decodes() {
            // `file:///tmp/a%20b` -> `/tmp/a b`. Use a Unix-style path literal so
            // the decode is asserted independent of the host filesystem.
            let decoded = parse_root_uri("file:///tmp/a%20b/c%2Bd").expect("must parse");
            // On Windows the leading-slash-before-drive rule does not apply here
            // (no drive letter), so the path keeps its leading slash.
            assert_eq!(
                decoded.to_string_lossy().replace('\\', "/"),
                "/tmp/a b/c+d",
                "percent escapes must decode to literal bytes"
            );
        }
    }

    #[test]
    fn outbound_link_scout_single_path_refuses_link_and_accepts_regular_file() {
        const SECRET: &str = "OUTBOUND_LINK_SECRET_7f3a9c2e";
        const PLAIN: &str = "OUTBOUND_LINK_PLAIN_ok";
        let dir = TempDir::new().unwrap();
        create_file(
            dir.path(),
            "plain.rs",
            &format!("fn plain() {{ let _ = \"{PLAIN}\"; }}\n"),
        );
        let regular = scout_single_path("plain.rs", &dir.path().join("plain.rs")).expect("plain");
        assert!(
            matches!(regular.decision, ScoutDecision::Ingest { .. }),
            "ordinary file must still be scouted, got {:?}",
            regular.decision
        );

        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret.txt"), format!("{SECRET}\n")).unwrap();
        #[cfg(unix)]
        {
            let link = dir.path().join("outbound_link.txt");
            std::os::unix::fs::symlink(outside.path().join("secret.txt"), &link).unwrap();
            let entry = scout_single_path("outbound_link.txt", &link)
                .expect("symlink scout stays catalogued");
            assert!(
                matches!(entry.decision, ScoutDecision::Unavailable { .. }),
                "a file symlink must not be ingested, got {:?}",
                entry.decision
            );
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
            let entry = scout_single_path("junc", &junction).expect("junction scout");
            assert!(
                !matches!(entry.decision, ScoutDecision::Ingest { .. }),
                "a junction must not be ingested, got {:?}",
                entry.decision
            );
        }
    }
}

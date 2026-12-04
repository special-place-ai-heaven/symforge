use crate::domain::{AccessErrorKind, GitignoreHygiene};
use ignore::gitignore::GitignoreBuilder;
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const CANONICAL_RULE: &[u8] = b"/.symforge/";
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
static GITIGNORE_WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitignoreHygieneAuthority {
    ObserveOnly,
    ExplicitNormalBinding,
    ProjectAwareInit,
    ExplicitProtected,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitignoreHygieneReport {
    pub status: GitignoreHygiene,
    pub changed: bool,
}

impl GitignoreHygieneReport {
    fn new(status: GitignoreHygiene, changed: bool) -> Self {
        Self { status, changed }
    }

    /// Bounded status word (no path/secret), reused by the receipt and the
    /// health `gitignore_hygiene=` field.
    pub fn status_label(&self) -> &'static str {
        match &self.status {
            GitignoreHygiene::Effective => "effective",
            GitignoreHygiene::MissingRule => "missing_rule",
            GitignoreHygiene::NoRootGitignore => "no_root_gitignore",
            GitignoreHygiene::Unverifiable { .. } => "unverifiable",
            GitignoreHygiene::NotApplicableExplicitProtected => "not_applicable_explicit_protected",
        }
    }

    pub fn receipt(&self) -> String {
        format!(
            "gitignore_hygiene={} changed={}",
            self.status_label(),
            self.changed
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GitVisibilityRefusal {
    #[error("refusing to persist raw file bytes at Git-stageable path {path}")]
    Stageable { path: PathBuf },
    #[error(
        "refusing to persist raw file bytes: Git visibility unavailable: {reason} destination={destination}"
    )]
    Unavailable {
        reason: &'static str,
        destination: &'static str,
    },
}

pub(crate) struct RawWriteGitVisibility {
    repository: git2::Repository,
    workdir: PathBuf,
    index: RefCell<Option<git2::Index>>,
}

impl RawWriteGitVisibility {
    pub(crate) fn discover(directory: &Path) -> Result<Option<Self>, GitVisibilityRefusal> {
        let canonical_directory =
            dunce::canonicalize(directory).map_err(|_| GitVisibilityRefusal::Unavailable {
                reason: "destination_directory_unavailable",
                destination: "directory",
            })?;
        let repository = match git2::Repository::discover(&canonical_directory) {
            Ok(repository) => repository,
            Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(None),
            Err(_) => {
                return Err(GitVisibilityRefusal::Unavailable {
                    reason: "repository_discovery_failed",
                    destination: "directory",
                });
            }
        };
        let Some(workdir) = repository.workdir() else {
            return Ok(None);
        };
        let workdir =
            dunce::canonicalize(workdir).map_err(|_| GitVisibilityRefusal::Unavailable {
                reason: "repository_worktree_unavailable",
                destination: "directory",
            })?;
        Ok(Some(Self {
            repository,
            workdir,
            index: RefCell::new(None),
        }))
    }

    fn worktree_relative_destination(&self, path: &Path) -> Result<PathBuf, GitVisibilityRefusal> {
        let parent = path.parent().ok_or(GitVisibilityRefusal::Unavailable {
            reason: "destination_parent_missing",
            destination: "file",
        })?;
        let file_name = path.file_name().ok_or(GitVisibilityRefusal::Unavailable {
            reason: "destination_name_missing",
            destination: "file",
        })?;
        let canonical_path = dunce::canonicalize(parent)
            .map_err(|_| GitVisibilityRefusal::Unavailable {
                reason: "destination_parent_unavailable",
                destination: "file",
            })?
            .join(file_name);
        let relative_path = canonical_path.strip_prefix(&self.workdir).map_err(|_| {
            GitVisibilityRefusal::Unavailable {
                reason: "destination_outside_worktree",
                destination: "file",
            }
        })?;
        #[cfg(test)]
        track_test_write_destination(&self.repository, &canonical_path, relative_path);
        Ok(relative_path.to_path_buf())
    }

    pub(crate) fn refuse_if_any_stageable(
        &self,
        paths: &[&Path],
    ) -> Result<(), GitVisibilityRefusal> {
        let relative_paths = paths
            .iter()
            .map(|path| self.worktree_relative_destination(path))
            .collect::<Result<Vec<_>, _>>()?;
        let mut index = self.index.borrow_mut();
        if let Some(index) = index.as_mut() {
            index
                .read(true)
                .map_err(|_| GitVisibilityRefusal::Unavailable {
                    reason: "index_read_failed",
                    destination: "file",
                })?;
        } else {
            *index =
                Some(
                    self.repository
                        .index()
                        .map_err(|_| GitVisibilityRefusal::Unavailable {
                            reason: "index_open_failed",
                            destination: "file",
                        })?,
                );
        }
        #[cfg(test)]
        TEST_INDEX_LOADS.update(|count| count + 1);
        let index = index.as_ref().expect("Git index is loaded");
        for (&path, relative) in paths.iter().zip(relative_paths) {
            let tracked = (0..=3).any(|stage| index.get_path(&relative, stage).is_some());
            if tracked
                || !self
                    .repository
                    .status_should_ignore(&relative)
                    .map_err(|_| GitVisibilityRefusal::Unavailable {
                        reason: "ignore_check_failed",
                        destination: "file",
                    })?
            {
                return Err(GitVisibilityRefusal::Stageable {
                    path: path.to_path_buf(),
                });
            }
        }
        Ok(())
    }
}

pub(crate) fn refuse_git_visible_raw_write(path: &Path) -> Result<(), GitVisibilityRefusal> {
    let parent = path.parent().ok_or(GitVisibilityRefusal::Unavailable {
        reason: "destination_parent_missing",
        destination: "file",
    })?;
    if let Some(visibility) = RawWriteGitVisibility::discover(parent)? {
        visibility.refuse_if_any_stageable(&[path])?;
    }
    Ok(())
}

pub(crate) fn write_git_hidden_copy(
    path: &Path,
    mut source: impl std::io::Read,
) -> anyhow::Result<()> {
    refuse_git_visible_raw_write(path)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let copied = std::io::copy(&mut source, &mut file).and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = copied {
        let _ = fs::remove_file(path);
        return Err(error.into());
    }
    #[cfg(unix)]
    fs::File::open(path.parent().expect("raw copy path has a parent"))?.sync_all()?;
    Ok(())
}

#[cfg(test)]
type TestWriteDestination = fn(&Path) -> bool;

#[cfg(test)]
thread_local! {
    static TEST_TRACKED_WRITE_DESTINATION: std::cell::Cell<Option<TestWriteDestination>> = const {
        std::cell::Cell::new(None)
    };
    static TEST_INDEX_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn count_raw_write_index_loads<T>(run: impl FnOnce() -> T) -> (T, usize) {
    TEST_INDEX_LOADS.set(0);
    let result = run();
    (result, TEST_INDEX_LOADS.get())
}

#[cfg(test)]
pub(crate) fn with_tracked_write_destination<T>(
    matches: TestWriteDestination,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_TRACKED_WRITE_DESTINATION.set(None);
        }
    }
    assert!(
        TEST_TRACKED_WRITE_DESTINATION
            .replace(Some(matches))
            .is_none()
    );
    let _reset = Reset;
    let result = run();
    assert!(TEST_TRACKED_WRITE_DESTINATION.get().is_none());
    result
}

#[cfg(test)]
fn track_test_write_destination(repository: &git2::Repository, path: &Path, relative_path: &Path) {
    let Some(matches) = TEST_TRACKED_WRITE_DESTINATION.get() else {
        return;
    };
    if matches(path) {
        TEST_TRACKED_WRITE_DESTINATION.set(None);
        let absent = !path.exists();
        if absent {
            fs::write(path, b"tracked fixture").unwrap();
        }
        let mut index = repository.index().unwrap();
        index.add_path(relative_path).unwrap();
        index.write().unwrap();
        if absent {
            fs::remove_file(path).unwrap();
        }
    }
}

pub fn state_dir_ignore_gap(project_root: &Path) -> Option<String> {
    let state_dir = project_root.join(".symforge");
    if !state_dir.is_dir() {
        return None;
    }
    let unverifiable = || {
        Some(
            "state_dir_gitignore: unverifiable (git could not say whether .symforge is ignored)"
                .to_string(),
        )
    };
    let repository = match git2::Repository::discover(project_root) {
        Ok(repository) => repository,
        Err(error) if error.code() == git2::ErrorCode::NotFound => return None,
        Err(_) => return unverifiable(),
    };
    let workdir = repository.workdir()?;
    let (Ok(workdir), Ok(state_dir)) = (
        dunce::canonicalize(workdir),
        dunce::canonicalize(&state_dir),
    ) else {
        return unverifiable();
    };
    let Ok(relative) = state_dir.strip_prefix(&workdir) else {
        return unverifiable();
    };
    let relative = relative.to_string_lossy().replace('\\', "/");
    let Ok(git_index) = repository.index() else {
        return unverifiable();
    };
    let committed: Vec<String> = ["index.bin", "tee/", "quarantine/"]
        .into_iter()
        .map(|name| format!("{relative}/{name}"))
        .filter(|path| {
            git_index.iter().any(|entry| {
                entry.path == path.as_bytes()
                    || (path.ends_with('/') && entry.path.starts_with(path.as_bytes()))
            })
        })
        .collect();
    if !committed.is_empty() {
        return Some(
            committed
                .iter()
                .map(|path| {
                    format!(
                        "state_dir_gitignore: {path} is tracked by git and holds real file \
                         bytes; run git rm --cached -r {path}"
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    let mut tracked = Vec::new();
    for (name, probe) in [
        ("index.bin", "index.bin"),
        ("tee/", "tee/copy"),
        ("quarantine/", "quarantine/index-snapshots/copy"),
    ] {
        match repository.status_should_ignore(Path::new(&format!("{relative}/{probe}"))) {
            Ok(true) => {}
            Ok(false) => tracked.push(name),
            Err(_) => return unverifiable(),
        }
    }
    (!tracked.is_empty()).then(|| {
        format!(
            "state_dir_gitignore: git does not ignore {}, which hold real file bytes; add {} \
             to .symforge/.gitignore",
            tracked
                .iter()
                .map(|name| format!(".symforge/{name}"))
                .collect::<Vec<_>>()
                .join(" and "),
            tracked.join(" and ")
        )
    })
}

pub fn find_repository_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .and_then(|candidate| candidate.canonicalize().ok())
}

/// Reconcile the root `.gitignore` for the repository/worktree containing
/// `project_root`. A non-repository directory is always a no-op: hygiene must
/// never promote an arbitrary ancestor or create a new `.gitignore`.
pub fn reconcile_project_gitignore(
    project_root: &Path,
    authority: GitignoreHygieneAuthority,
) -> GitignoreHygieneReport {
    if authority == GitignoreHygieneAuthority::ExplicitProtected {
        return reconcile_root_gitignore(project_root, authority);
    }
    let Some(repository_root) = find_repository_root(project_root) else {
        return GitignoreHygieneReport::new(GitignoreHygiene::NoRootGitignore, false);
    };
    reconcile_root_gitignore(&repository_root, authority)
}

pub fn reconcile_root_gitignore(
    repository_root: &Path,
    authority: GitignoreHygieneAuthority,
) -> GitignoreHygieneReport {
    reconcile_root_gitignore_with_before_commit(repository_root, authority, |_| {})
}

fn reconcile_root_gitignore_with_before_commit<F>(
    repository_root: &Path,
    authority: GitignoreHygieneAuthority,
    before_commit: F,
) -> GitignoreHygieneReport
where
    F: FnOnce(&Path),
{
    if authority == GitignoreHygieneAuthority::ExplicitProtected {
        return GitignoreHygieneReport::new(
            GitignoreHygiene::NotApplicableExplicitProtected,
            false,
        );
    }

    let _write_guard = match GITIGNORE_WRITE_LOCK.lock() {
        Ok(guard) => guard,
        Err(_) => {
            return GitignoreHygieneReport::new(
                GitignoreHygiene::Unverifiable {
                    safe_reason: AccessErrorKind::Other,
                },
                false,
            );
        }
    };
    let path = repository_root.join(".gitignore");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return GitignoreHygieneReport::new(GitignoreHygiene::NoRootGitignore, false);
        }
        Err(error) => return unverifiable(error_kind(&error)),
    };
    if is_unsafe_gitignore_entry(&metadata) {
        return unverifiable(AccessErrorKind::InvalidData);
    }
    let original = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => return unverifiable(error_kind(&error)),
    };
    match root_rule_is_effective(repository_root, &path, &original) {
        Ok(true) => {
            return GitignoreHygieneReport::new(GitignoreHygiene::Effective, false);
        }
        Ok(false) => {}
        Err(reason) => return unverifiable(reason),
    }
    if authority == GitignoreHygieneAuthority::ObserveOnly {
        return GitignoreHygieneReport::new(GitignoreHygiene::MissingRule, false);
    }

    let updated = append_canonical_rule(&original);
    before_commit(&path);
    let current_metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) => return unverifiable(error_kind(&error)),
    };
    if is_unsafe_gitignore_entry(&current_metadata) {
        return unverifiable(AccessErrorKind::InvalidData);
    }
    match fs::read(&path) {
        Ok(current) if current == original => {}
        Ok(_) => return unverifiable(AccessErrorKind::Other),
        Err(error) => return unverifiable(error_kind(&error)),
    }
    // V11 writer lane (Feature 020 Slice 4, T064): the hygiene append is
    // source-authorized per the frozen retirement contract, so the bytes go
    // through a SourceMutationPermit and land beneath the root lease. Every
    // refusal collapses to the bounded `Other` reason: no gate distinguishes
    // write-path causes, and the report deliberately carries no path or
    // message. Mid-cut residual (execution map, C2b): the leased write does
    // not re-apply the original file's permission bits the way the retired
    // `atomic_replace` did; nothing pins that behavior.
    let authority =
        crate::live_index::index_lifecycle::activation::project_source_authority(repository_root);
    let mut write = match authority.acquire_write_serialized() {
        Ok(write) => write,
        Err(_) => return unverifiable(AccessErrorKind::Other),
    };
    let receipt = match write.write(Path::new(".gitignore"), &updated) {
        Ok(receipt) => receipt,
        // Dropping `write` here strands the source non-`Current` — the
        // honest outcome until the C3 re-scout recovery lane lands.
        Err(_) => return unverifiable(AccessErrorKind::Other),
    };
    match write.finish_committed(receipt) {
        Ok(_) => GitignoreHygieneReport::new(GitignoreHygiene::Effective, true),
        Err(_) => unverifiable(AccessErrorKind::Other),
    }
}

fn root_rule_is_effective(
    repository_root: &Path,
    gitignore_path: &Path,
    bytes: &[u8],
) -> Result<bool, AccessErrorKind> {
    let body = bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes);
    let text = std::str::from_utf8(body).map_err(|_| AccessErrorKind::InvalidData)?;
    let mut builder = GitignoreBuilder::new(repository_root);
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        builder
            .add_line(Some(gitignore_path.to_path_buf()), line)
            .map_err(|_| AccessErrorKind::InvalidData)?;
    }
    let matcher = builder.build().map_err(|_| AccessErrorKind::InvalidData)?;
    Ok(matcher
        .matched_path_or_any_parents(".symforge", true)
        .is_ignore())
}

fn append_canonical_rule(original: &[u8]) -> Vec<u8> {
    let body = original.strip_prefix(UTF8_BOM).unwrap_or(original);
    let mut updated = Vec::with_capacity(original.len() + CANONICAL_RULE.len() + 4);
    updated.extend_from_slice(original);
    if body.is_empty() {
        updated.extend_from_slice(CANONICAL_RULE);
        return updated;
    }

    let newline = first_newline(body);
    let ended_with_newline = body.ends_with(b"\n");
    if !ended_with_newline {
        updated.extend_from_slice(newline);
    }
    updated.extend_from_slice(CANONICAL_RULE);
    if ended_with_newline {
        updated.extend_from_slice(newline);
    }
    updated
}

fn first_newline(bytes: &[u8]) -> &'static [u8] {
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            return if index > 0 && bytes[index - 1] == b'\r' {
                b"\r\n"
            } else {
                b"\n"
            };
        }
    }
    b"\n"
}

fn is_unsafe_gitignore_entry(metadata: &fs::Metadata) -> bool {
    gitignore_entry_type_is_unsafe(
        metadata.file_type().is_file(),
        metadata.file_type().is_symlink(),
        crate::paths::metadata_is_reparse_point(metadata),
    )
}

fn gitignore_entry_type_is_unsafe(is_file: bool, is_symlink: bool, is_reparse: bool) -> bool {
    !is_file || is_symlink || is_reparse
}

fn error_kind(error: &std::io::Error) -> AccessErrorKind {
    match error.kind() {
        std::io::ErrorKind::NotFound => AccessErrorKind::NotFound,
        std::io::ErrorKind::PermissionDenied => AccessErrorKind::PermissionDenied,
        std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput => {
            AccessErrorKind::InvalidData
        }
        std::io::ErrorKind::OutOfMemory | std::io::ErrorKind::StorageFull => {
            AccessErrorKind::ResourceExhausted
        }
        _ => AccessErrorKind::Other,
    }
}

fn unverifiable(safe_reason: AccessErrorKind) -> GitignoreHygieneReport {
    GitignoreHygieneReport::new(GitignoreHygiene::Unverifiable { safe_reason }, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{AccessErrorKind, GitignoreHygiene};
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    const RULE: &[u8] = b"/.symforge/";

    fn repository() -> TempDir {
        let repository = TempDir::new().unwrap();
        fs::create_dir(repository.path().join(".git")).unwrap();
        repository
    }

    fn assert_rewrite(authority: GitignoreHygieneAuthority, original: &[u8], expected: &[u8]) {
        let repository = repository();
        let gitignore = repository.path().join(".gitignore");
        fs::write(&gitignore, original).unwrap();

        let first = reconcile_root_gitignore(repository.path(), authority);
        assert_eq!(first.status, GitignoreHygiene::Effective);
        assert!(first.changed);
        assert_eq!(fs::read(&gitignore).unwrap(), expected);

        let second = reconcile_root_gitignore(repository.path(), authority);
        assert_eq!(second.status, GitignoreHygiene::Effective);
        assert!(!second.changed);
        assert_eq!(fs::read(&gitignore).unwrap(), expected);
    }

    #[test]
    fn existing_gitignore_append_preserves_bytes_and_line_endings_matrix() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"", RULE),
            (b"\xEF\xBB\xBF", b"\xEF\xBB\xBF/.symforge/"),
            (b"target/\n", b"target/\n/.symforge/\n"),
            (b"target/", b"target/\n/.symforge/"),
            (b"target/\r\n", b"target/\r\n/.symforge/\r\n"),
            (b"target/\r\nother/", b"target/\r\nother/\r\n/.symforge/"),
            (
                b"first/\r\nsecond/\n",
                b"first/\r\nsecond/\n/.symforge/\r\n",
            ),
        ];
        for authority in [
            GitignoreHygieneAuthority::ExplicitNormalBinding,
            GitignoreHygieneAuthority::ProjectAwareInit,
        ] {
            for (original, expected) in cases {
                assert_rewrite(authority, original, expected);
            }
        }
    }

    #[test]
    fn absent_equivalent_ordered_negation_and_external_exclude_matrix() {
        let absent = repository();
        let absent_report = reconcile_root_gitignore(
            absent.path(),
            GitignoreHygieneAuthority::ExplicitNormalBinding,
        );
        assert_eq!(absent_report.status, GitignoreHygiene::NoRootGitignore);
        assert!(!absent_report.changed);
        assert!(!absent.path().join(".gitignore").exists());

        for effective in [b"/.symforge/\n".as_slice(), b"/.symforge\n".as_slice()] {
            let repository = repository();
            let gitignore = repository.path().join(".gitignore");
            fs::write(&gitignore, effective).unwrap();
            let report = reconcile_root_gitignore(
                repository.path(),
                GitignoreHygieneAuthority::ExplicitNormalBinding,
            );
            assert_eq!(report.status, GitignoreHygiene::Effective);
            assert!(!report.changed);
            assert_eq!(fs::read(gitignore).unwrap(), effective);
        }

        assert_rewrite(
            GitignoreHygieneAuthority::ExplicitNormalBinding,
            b"/.symforge/\n!/.symforge/\n",
            b"/.symforge/\n!/.symforge/\n/.symforge/\n",
        );

        let effective_order = repository();
        let effective_order_path = effective_order.path().join(".gitignore");
        let effective_order_bytes = b"!/.symforge/\n/.symforge/\n";
        fs::write(&effective_order_path, effective_order_bytes).unwrap();
        let report = reconcile_root_gitignore(
            effective_order.path(),
            GitignoreHygieneAuthority::ExplicitNormalBinding,
        );
        assert_eq!(report.status, GitignoreHygiene::Effective);
        assert!(!report.changed);
        assert_eq!(
            fs::read(effective_order_path).unwrap(),
            effective_order_bytes
        );

        let external_only = repository();
        fs::create_dir_all(external_only.path().join(".git/info")).unwrap();
        fs::write(
            external_only.path().join(".git/info/exclude"),
            b"/.symforge/\n",
        )
        .unwrap();
        fs::write(
            external_only.path().join("global-excludes"),
            b"/.symforge/\n",
        )
        .unwrap();
        let root_ignore = external_only.path().join(".gitignore");
        fs::write(&root_ignore, b"target/\n").unwrap();
        let report = reconcile_root_gitignore(
            external_only.path(),
            GitignoreHygieneAuthority::ProjectAwareInit,
        );
        assert_eq!(report.status, GitignoreHygiene::Effective);
        assert!(report.changed);
        assert_eq!(fs::read(root_ignore).unwrap(), b"target/\n/.symforge/\n");
    }

    #[test]
    fn automatic_and_explicit_protected_authority_are_read_only() {
        let repository = repository();
        let gitignore = repository.path().join(".gitignore");
        let original = b"target/\n";
        fs::write(&gitignore, original).unwrap();

        let observed =
            reconcile_root_gitignore(repository.path(), GitignoreHygieneAuthority::ObserveOnly);
        assert_eq!(observed.status, GitignoreHygiene::MissingRule);
        assert!(!observed.changed);
        assert_eq!(fs::read(&gitignore).unwrap(), original);

        let protected = reconcile_root_gitignore(
            repository.path(),
            GitignoreHygieneAuthority::ExplicitProtected,
        );
        assert_eq!(
            protected.status,
            GitignoreHygiene::NotApplicableExplicitProtected
        );
        assert!(!protected.changed);
        assert_eq!(fs::read(gitignore).unwrap(), original);
    }

    #[test]
    fn concurrent_hash_change_is_reported_without_clobbering() {
        let repository = repository();
        let gitignore = repository.path().join(".gitignore");
        fs::write(&gitignore, b"target/\n").unwrap();

        let report = reconcile_root_gitignore_with_before_commit(
            repository.path(),
            GitignoreHygieneAuthority::ExplicitNormalBinding,
            |path| fs::write(path, b"concurrent/\n").unwrap(),
        );
        assert_eq!(
            report.status,
            GitignoreHygiene::Unverifiable {
                safe_reason: AccessErrorKind::Other,
            }
        );
        assert!(!report.changed);
        assert_eq!(fs::read(gitignore).unwrap(), b"concurrent/\n");
    }

    #[cfg(unix)]
    fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(target, link)
    }

    #[test]
    fn symlink_or_reparse_gitignore_is_refused_without_following() {
        let repository = repository();
        let target_dir = TempDir::new().unwrap();
        let target = target_dir.path().join("outside-ignore");
        fs::write(&target, b"outside/\n").unwrap();
        let link = repository.path().join(".gitignore");
        if let Err(error) = symlink_file(&target, &link) {
            #[cfg(windows)]
            {
                assert_eq!(error.raw_os_error(), Some(1314));
                assert!(gitignore_entry_type_is_unsafe(true, false, true));
                assert_eq!(fs::read(target).unwrap(), b"outside/\n");
                return;
            }
            #[cfg(not(windows))]
            panic!("test host must support file symlinks: {error}");
        }

        let report = reconcile_root_gitignore(
            repository.path(),
            GitignoreHygieneAuthority::ExplicitNormalBinding,
        );
        assert_eq!(
            report.status,
            GitignoreHygiene::Unverifiable {
                safe_reason: AccessErrorKind::InvalidData,
            }
        );
        assert!(!report.changed);
        assert_eq!(fs::read(target).unwrap(), b"outside/\n");
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    }

    /// Feature 020 Slice 4, T064 (writers lane): the hygiene append is
    /// source-authorized — it must route through the source mutation permit,
    /// not write the repository byte-for-byte itself. Pinned on the grant
    /// counter: a write that bypassed the permit lane leaves it unmoved.
    #[test]
    fn reconcile_routes_through_the_source_mutation_permit() {
        let repository = repository();
        let gitignore = repository.path().join(".gitignore");
        fs::write(&gitignore, b"target/\n").unwrap();
        let authority = crate::live_index::index_lifecycle::activation::project_source_authority(
            repository.path(),
        );
        let before = authority.grants_issued();

        let report = reconcile_root_gitignore(
            repository.path(),
            GitignoreHygieneAuthority::ExplicitNormalBinding,
        );

        assert_eq!(report.status, GitignoreHygiene::Effective);
        assert!(report.changed);
        assert_eq!(fs::read(&gitignore).unwrap(), b"target/\n/.symforge/\n");
        assert_eq!(
            authority.grants_issued(),
            before + 1,
            "the hygiene append must obtain a SourceMutationPermit"
        );
        assert!(authority.is_current());

        // The read-only outcomes never touch the permit lane: an already
        // effective rule issues no grant.
        let second = reconcile_root_gitignore(
            repository.path(),
            GitignoreHygieneAuthority::ExplicitNormalBinding,
        );
        assert_eq!(second.status, GitignoreHygiene::Effective);
        assert!(!second.changed);
        assert_eq!(authority.grants_issued(), before + 1);
    }
}

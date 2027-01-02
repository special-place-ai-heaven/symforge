use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Atomic file write
// ---------------------------------------------------------------------------

/// Write content to a file atomically: write to a unique temp file in the same directory,
/// then rename over the target. Using a `NamedTempFile` in the same directory ensures the
/// rename is within a single filesystem (no cross-device move) and avoids collisions between
/// concurrent callers that would occur with a fixed `.symforge_tmp` extension.
#[derive(Debug, Clone)]
pub(crate) struct AtomicWriteReport {
    pub tee_snapshot: crate::edit_safety::tee::TeeSnapshot,
}

/// Wrap an authority refusal for this module's `io::Result` writers.
fn authority_refused(
    refusal: crate::live_index::index_lifecycle::authority::AuthorityRefusal,
) -> std::io::Error {
    std::io::Error::other(format!("source mutation authority refused: {refusal:?}"))
}

#[derive(Debug)]
struct ChangedBeforeWrite;

impl std::fmt::Display for ChangedBeforeWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "the file changed on disk while this write waited for its turn; nothing was written",
        )
    }
}

impl std::error::Error for ChangedBeforeWrite {}

fn mask_scope(repo_root: &Path, path: &Path, relative: Option<&Path>) -> Option<(PathBuf, String)> {
    let normalized = |relative: &Path| {
        let text = relative.to_string_lossy();
        if cfg!(windows) {
            text.replace('\\', "/")
        } else {
            text.into_owned()
        }
    };
    let relative: Option<PathBuf> = relative.map(|relative| {
        relative
            .components()
            .filter(|part| !matches!(part, std::path::Component::CurDir))
            .collect()
    });
    if let Some(relative) =
        relative.filter(|relative| relative.is_relative() && path.ends_with(relative))
        && let Some(root) = path.ancestors().nth(relative.components().count())
    {
        return Some((root.to_path_buf(), normalized(&relative)));
    }
    path.strip_prefix(repo_root)
        .ok()
        .map(|relative| (repo_root.to_path_buf(), normalized(relative)))
}

fn unrestorable<'a>(
    content: &'a [u8],
    message: String,
) -> std::io::Result<std::borrow::Cow<'a, [u8]>> {
    if crate::knowledge::masking::holds_mask_run(content) {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            message,
        ))
    } else {
        Ok(std::borrow::Cow::Borrowed(content))
    }
}

pub(crate) fn restore_masked_runs<'a>(
    repo_root: &Path,
    path: &Path,
    relative: Option<&Path>,
    content: &'a [u8],
) -> std::io::Result<std::borrow::Cow<'a, [u8]>> {
    let borrowed = std::borrow::Cow::Borrowed(content);
    let Some((root, relative)) = mask_scope(repo_root, path, relative) else {
        return unrestorable(
            content,
            format!(
                "{}: the new text holds a run of '*' that may stand for a masked secret value, \
                 and this file lies outside the project root, so the real value cannot be put \
                 back. Nothing was written. Replace the run with the text you mean.",
                path.display()
            ),
        );
    };
    let current = match crate::index_lifecycle::guidance::read_gate::read_regular_file(path) {
        Ok(current) => current,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(borrowed),
        Err(error) => {
            return unrestorable(
                content,
                format!(
                    "{relative}: the new text holds a run of '*' that may stand for a masked \
                     secret value, and the file could not be read as a regular file ({error}) \
                     to put the real value back. Nothing was written."
                ),
            );
        }
    };
    let masks = crate::knowledge::masking::compute_restore_masks(Some(&root), &relative, &current);
    if masks.is_empty() {
        return Ok(borrowed);
    }
    match crate::knowledge::masking::restore_masked_runs(&current, &masks, content) {
        Ok(Some(restored)) => match crate::knowledge::masking::undetected_restore(
            Some(&root),
            &relative,
            &current,
            &masks,
            content,
            &restored,
        ) {
            Some(refusal) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                refusal.render(&relative),
            )),
            None => Ok(std::borrow::Cow::Owned(restored)),
        },
        Ok(None) => Ok(borrowed),
        Err(refusal) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            refusal.render(&relative),
        )),
    }
}

pub(crate) fn base_matches_disk(
    repo_root: &Path,
    path: &Path,
    relative: Option<&Path>,
    on_disk: &[u8],
    base: &[u8],
) -> bool {
    on_disk == base
        || mask_scope(repo_root, path, relative).is_some_and(|(root, relative)| {
            crate::knowledge::masking::masked_image_eq(Some(&root), &relative, on_disk, base)
        })
}

#[cfg(test)]
pub(crate) fn atomic_write_file(
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    path: &Path,
    content: &[u8],
) -> std::io::Result<AtomicWriteReport> {
    atomic_write_file_expected(
        repo_root,
        project_state_dir,
        path,
        None,
        None,
        content,
        None,
    )
}

/// `before` is the disk image the caller planned from. It is compared again
/// once the write permit is held, because another program can change the file
/// while this writer waits for it. `None` writes without that compare.
pub(crate) fn atomic_write_file_expected(
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    path: &Path,
    relative: Option<&Path>,
    before: Option<&[u8]>,
    content: &[u8],
    expected_publication: Option<crate::lifecycle_identity::PublicationIdentity>,
) -> std::io::Result<AtomicWriteReport> {
    let content = &*restore_masked_runs(repo_root, path, relative, content)?;
    atomic_write_real_bytes(
        repo_root,
        project_state_dir,
        path,
        before,
        content,
        expected_publication,
    )
}

pub(crate) fn atomic_write_real_bytes(
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    path: &Path,
    before: Option<&[u8]>,
    content: &[u8],
    expected_publication: Option<crate::lifecycle_identity::PublicationIdentity>,
) -> std::io::Result<AtomicWriteReport> {
    // The tee snapshot is a ProjectStateDir state write and stays permit-free
    // per the frozen writers-category assertion; only the repository-source
    // byte write below carries mutation authority.
    let tee_snapshot = match project_state_dir {
        Some(state_dir) => crate::edit_safety::tee::Tee::for_repo(repo_root, state_dir)
            .snapshot(path)
            .unwrap_or_else(|err| crate::edit_safety::tee::TeeSnapshot::Warning {
                original_path: path.to_path_buf(),
                message: format!("unexpected tee snapshot error: {err}"),
            }),
        None => crate::edit_safety::tee::TeeSnapshot::Warning {
            original_path: path.to_path_buf(),
            message: "project state unavailable; tee snapshot disabled".to_string(),
        },
    };
    match path.strip_prefix(repo_root) {
        Ok(relative) => {
            // The lease's staged replacement deliberately creates missing
            // parents beneath the confined root (physical_root.rs); this
            // seam preserves the V10 refusal instead — pinned by
            // test_atomic_write_error_path_no_orphan — so an edit-tool
            // write into a nonexistent directory stays an error, checked
            // before any grant is spent.
            match path.parent() {
                None => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "path has no parent directory",
                    ));
                }
                Some(parent) if !parent.exists() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "target parent directory does not exist",
                    ));
                }
                Some(_) => {}
            }
            // T064: the repository-source byte write obtains a current
            // SourceMutationPermit BEFORE I/O, writes beneath the permit's
            // own confined lease, and returns to Current only through a
            // fresh publication. A sibling writer holds the source
            // non-Current for the length of one write cycle, so a brief
            // bounded wait stands in for the daemon-level serialization the
            // C4 root commit makes structural.
            let authority =
                crate::live_index::index_lifecycle::activation::project_source_authority(repo_root);
            let mut write = match expected_publication {
                Some(expected) => authority.acquire_write_expected(expected),
                None => authority.acquire_write_serialized(),
            }
            .map_err(authority_refused)?;
            if let Some(before) = before
                && !std::fs::read(path).is_ok_and(|now| now == before)
            {
                write.finish_no_side_effect().map_err(authority_refused)?;
                return Err(std::io::Error::other(ChangedBeforeWrite));
            }
            let receipt = write.write(relative, content).map_err(authority_refused)?;
            write.finish_committed(receipt).map_err(authority_refused)?;
        }
        Err(_) => {
            if expected_publication.is_some() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "expected-publication writes cannot leave their source root",
                ));
            }
            // Resolve-hook reroute outside the project root (worktree lane).
            // Recorded C2 residual: this lane keeps the legacy tempfile
            // write until the per-root authorities of C3/C4 attach to
            // resolved targets (execution map, seal section).
            use std::io::Write;
            let parent = path.parent().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "path has no parent directory",
                )
            })?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            tmp.write_all(content)?;
            tmp.flush()?;
            tmp.as_file().sync_all()?;
            // persist() uses rename(2) on Unix and
            // MoveFileExW(MOVEFILE_REPLACE_EXISTING) on Windows, atomically
            // replacing any existing target file.
            tmp.persist(path).map_err(|e| e.error)?;
        }
    }
    Ok(AtomicWriteReport { tee_snapshot })
}

/// Outcome of a write-time `if_match` guard check (TR-06 / FR-009).
///
/// `Rejected` means the on-disk bytes diverged from the base the splice was
/// computed against AFTER the caller's read, so the guarded apply is refused
/// and NOTHING is written — the divergent on-disk content is left intact.
pub(crate) enum GuardedWriteOutcome {
    /// The write committed; carries the atomic-write report for the response.
    Written(AtomicWriteReport),
    /// The guard rejected the write; the on-disk content is unchanged.
    Rejected,
}

/// Test-only interleave hook for the TR-06 regression test.
///
/// Installed by the concurrent-change test to simulate a writer that lands
/// inside the guarded window: it fires INSIDE [`guarded_atomic_write_file`],
/// strictly BEFORE the write-time on-disk re-read, so the subsequent re-read
/// observes the injected divergence deterministically (no sleep, no extra
/// thread). It is compiled out of release builds.
#[cfg(all(test, feature = "server"))]
pub(crate) use write_interleave::install as install_write_interleave_hook;

/// Process-global registry of per-path write locks (TR-06 / FR-009, design D1).
///
/// Each distinct target file maps to one `Arc<Mutex<()>>`; [`lock_for_path`]
/// hands out the same mutex for every write to that path so the
/// re-read → rename critical section in [`guarded_atomic_write_file`] is
/// serialized PER FILE — unrelated files never contend. `std::sync::Mutex` is
/// deliberate: the guarded write runs in sync / `spawn_blocking` context and
/// holds NO `.await` across the lock, so a tokio mutex would be both wrong
/// (cannot be held across the blocking rename without an async runtime) and
/// unnecessary.
///
/// Memory: the map is never evicted. It is keyed by canonical path, so its
/// size is bounded by the number of distinct files ever written in the
/// process — i.e. the repo's file count. That is acceptable; deliberately not
/// GC'd to keep the lock identity stable for the process lifetime.
static PATH_WRITE_LOCKS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<std::sync::Mutex<()>>>>,
> = std::sync::OnceLock::new();

/// Return the process-global write lock for `key`, creating it on first use.
///
/// `key` MUST be a canonicalized path (see [`guarded_atomic_write_file`]) so
/// symlink / relative / `.`-segment variants of the same file all map to a
/// single lock and cannot race each other.
pub(crate) fn lock_for_path(key: &Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    let map =
        PATH_WRITE_LOCKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().expect("path write-lock map poisoned");
    std::sync::Arc::clone(
        guard
            .entry(key.to_path_buf())
            .or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(()))),
    )
}

/// Hold the project's write lock against other SymForge processes until the
/// returned handle drops. Processes that share a daemon never contend here; it
/// covers clients that edit one project without a daemon. `None` means there is
/// no usable state directory, and the caller's compare is the only protection.
pub(crate) fn lock_project_writes(
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
) -> std::io::Result<Option<std::fs::File>> {
    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    let Some(state_dir) = project_state_dir.map(crate::domain::ProjectStateDir::as_path) else {
        return Ok(None);
    };
    let Ok(file) = std::fs::create_dir_all(state_dir).and_then(|()| {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(state_dir.join("edit.lock"))
    }) else {
        return Ok(None);
    };
    let started = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(std::fs::TryLockError::Error(_)) => return Ok(None),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < WAIT => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "another SymForge process is still writing to this project; nothing was written",
                ));
            }
        }
    }
}

/// Atomic write that refuses when the file no longer holds `base`.
///
/// `base` is the exact byte image the splice in `new_content` was computed
/// against (the index snapshot, or the rebased worktree target). The re-read,
/// the compare and the rename run under a process-global per-path mutex
/// ([`lock_for_path`], keyed by the canonical path) and the project's write
/// lock ([`lock_project_writes`]), so of two SymForge writers planned from the
/// same bytes the second is rejected with no write (#1156).
///
/// A program other than SymForge can still write between the last compare,
/// made once the write permit is held, and the rename; neither lock covers it.
#[cfg(test)]
pub(crate) fn guarded_atomic_write_file(
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    path: &Path,
    base: &[u8],
    new_content: &[u8],
) -> std::io::Result<GuardedWriteOutcome> {
    guarded_atomic_write_file_expected(
        repo_root,
        project_state_dir,
        path,
        None,
        base,
        new_content,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn guarded_atomic_write_file_expected(
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    path: &Path,
    relative: Option<&Path>,
    base: &[u8],
    new_content: &[u8],
    expected_publication: Option<crate::lifecycle_identity::PublicationIdentity>,
) -> std::io::Result<GuardedWriteOutcome> {
    // Pin the path once: canonicalize so symlink / relative variants resolve to
    // the same lock key AND so the re-read and the write operate on the same
    // resolved path (mitigates symlink TOCTOU on the re-read). Fall back to the
    // caller's path if canonicalize fails (e.g. parent dir not yet canonical on
    // some platforms); the lock map then keys on the non-canonical path, which
    // is still consistent within the process for that exact path value.
    // Symlink assumption: the canonical key collapses symlink aliases to one
    // lock, so concurrent SymForge writers cannot race through different aliases
    // of the same file.
    let pinned = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());

    // Acquire the per-path lock and HOLD it across BOTH the on-disk re-read and
    // the atomic rename. `_write_lock` lives to the end of the function, so the
    // whole critical section is serialized against any other in-process write to
    // this path. No `.await` exists in this function — the std mutex is correct.
    let lock = lock_for_path(&pinned);
    let _write_lock = lock.lock().expect("per-path write lock poisoned");

    // Deterministic test interleave point: a concurrent writer "lands" here,
    // strictly before the on-disk re-read below (no-op in release). It fires
    // INSIDE the lock by design — the T022 hook simulates a writer that already
    // committed before this writer entered the critical section.
    #[cfg(test)]
    write_interleave::fire();

    let _project_lock = lock_project_writes(project_state_dir)?;
    // Re-read via the pinned (canonical) path so we compare the same file we
    // are about to write.
    let on_disk = std::fs::read(&pinned)?;
    if !base_matches_disk(repo_root, path, relative, &on_disk, base) {
        return Ok(GuardedWriteOutcome::Rejected);
    }

    match atomic_write_file_expected(
        repo_root,
        project_state_dir,
        path,
        relative,
        Some(&on_disk),
        new_content,
        expected_publication,
    ) {
        Err(error)
            if error
                .get_ref()
                .is_some_and(|inner| inner.is::<ChangedBeforeWrite>()) =>
        {
            Ok(GuardedWriteOutcome::Rejected)
        }
        written => written.map(GuardedWriteOutcome::Written),
    }
}

pub(crate) fn format_tee_snapshot_suffix(report: &AtomicWriteReport) -> String {
    report
        .tee_snapshot
        .response_hint()
        .map(|hint| format!("\n{hint}"))
        .unwrap_or_default()
}

#[cfg(test)]
mod write_interleave {
    use std::cell::RefCell;

    type Hook = Box<dyn Fn()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// RAII guard that uninstalls the hook on drop so tests cannot leak it
    /// across the thread-local into a sibling test on the same thread.
    #[cfg(feature = "server")]
    pub(crate) struct InterleaveGuard;

    #[cfg(feature = "server")]
    impl Drop for InterleaveGuard {
        fn drop(&mut self) {
            HOOK.with(|h| *h.borrow_mut() = None);
        }
    }

    /// Install a callback fired at the next guarded-write interleave point.
    ///
    /// The hook is consumed on first fire (see [`fire`]), so it runs at most
    /// once per `install` — a second guarded write on the same thread does not
    /// re-trigger it. This keeps the T022 interleave deterministic: exactly one
    /// simulated concurrent write lands in the guarded window.
    #[cfg(feature = "server")]
    pub(crate) fn install(hook: impl Fn() + 'static) -> InterleaveGuard {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
        InterleaveGuard
    }

    /// Fire the installed hook if one is present, consuming it so it fires at
    /// most once. Called from the guarded write path before the on-disk
    /// re-read. `take()` removes the hook before invoking it so a re-entrant or
    /// subsequent guarded write does not fire it again.
    pub(crate) fn fire() {
        let hook = HOOK.with(|h| h.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }
}

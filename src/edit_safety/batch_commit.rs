//! Shared staged multi-file commit and rollback ordering for MCP and Embed.
//! Callers own source authority and receipts; this kernel never claims an
//! all-or-nothing result when a write or rollback cannot be attested.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use super::atomic_write::lock_for_path;

pub(crate) struct StagedImage {
    pub relative: PathBuf,
    pub absolute: PathBuf,
    /// `None` means the target must still be absent when the source permit is acquired.
    pub original: Option<Vec<u8>>,
    pub replacement: Vec<u8>,
    /// Plaintext targets require a private temp before any bytes are written.
    pub owner_only: bool,
}

pub(crate) trait BatchIo {
    type Report;

    /// Held from the first compare to the last write.
    fn lock_writes(&self) -> std::io::Result<Option<std::fs::File>> {
        Ok(None)
    }

    fn matches(&mut self, image: &StagedImage, expected: Option<&[u8]>) -> Result<bool, String>;
    /// `before` holds the real bytes read when the batch was checked.
    fn write(
        &mut self,
        image: &StagedImage,
        before: Option<&[u8]>,
        bytes: &[u8],
    ) -> Result<Self::Report, String>;
    fn read_real(&mut self, image: &StagedImage) -> Result<Vec<u8>, String>;
    fn write_real(&mut self, image: &StagedImage, bytes: &[u8]) -> Result<(), String>;
}

#[derive(Debug)]
pub(crate) enum BatchAbort {
    Conflict {
        index: usize,
    },
    PreflightUnavailable {
        index: usize,
    },
    Cancelled {
        #[cfg_attr(not(feature = "embed"), allow(dead_code))] // read only by embed_* consumers
        attempted: usize,
        #[cfg_attr(not(feature = "embed"), allow(dead_code))] // read only by embed_* consumers
        restored: usize,
        #[cfg_attr(not(feature = "embed"), allow(dead_code))] // read only by embed_* consumers
        uncertain: Vec<usize>,
    },
    WriteFailed {
        index: usize,
        reason: String,
        restored: usize,
        uncertain: Vec<usize>,
    },
}

#[cfg(feature = "embed")]
impl BatchAbort {
    pub(crate) fn no_source_write(&self) -> bool {
        matches!(
            self,
            Self::Conflict { .. } | Self::PreflightUnavailable { .. }
        ) || matches!(
            self,
            Self::Cancelled {
                attempted: 0,
                restored: 0,
                uncertain,
            } if uncertain.is_empty()
        )
    }

    pub(crate) fn rollback_uncertain(&self) -> bool {
        matches!(
            self,
            Self::Cancelled { uncertain, .. } | Self::WriteFailed { uncertain, .. }
                if !uncertain.is_empty()
        )
    }
}

/// Lock every canonical target in sorted order, verify all base images, then
/// write. On any later failure, inspect each attempted path before rollback:
/// an unexpected third image is left untouched and reported uncertain.
pub(crate) fn commit_staged<I: BatchIo>(
    images: &[StagedImage],
    io: &mut I,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<(usize, I::Report)>, BatchAbort> {
    with_staged_locks(images, |order| {
        commit_staged_locked(images, order, io, cancel)
    })?
}

/// Run a staged operation while holding every target mutex in canonical order.
/// The caller may acquire the source mutation permit within this closure,
/// matching the single-file writer's path-lock-before-permit order.
pub(crate) fn with_staged_locks<R>(
    images: &[StagedImage],
    operation: impl FnOnce(&[(PathBuf, usize)]) -> R,
) -> Result<R, BatchAbort> {
    let mut order = images
        .iter()
        .enumerate()
        .map(|(index, image)| {
            canonical_lock_key(&image.absolute)
                .map(|path| (path, index))
                .map_err(|_| BatchAbort::PreflightUnavailable { index })
        })
        .collect::<Result<Vec<_>, _>>()?;
    order.sort_by(|left, right| left.0.cmp(&right.0));
    if let Some(pair) = order.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(BatchAbort::Conflict { index: pair[1].1 });
    }
    let locks = order
        .iter()
        .map(|(path, _)| lock_for_path(path))
        .collect::<Vec<_>>();
    let _guards = locks
        .iter()
        .map(|lock| lock.lock().expect("batch path lock poisoned"))
        .collect::<Vec<_>>();
    Ok(operation(&order))
}

/// Canonicalize the nearest existing ancestor, then append every absent path
/// component. This only chooses an in-process mutex key; the pinned source
/// lease still verifies all components and creates missing parents at write.
fn canonical_lock_key(absolute: &std::path::Path) -> std::io::Result<PathBuf> {
    let mut cursor = absolute;
    let mut absent = Vec::new();
    loop {
        match dunce::canonicalize(cursor) {
            Ok(mut canonical) => {
                for component in absent.iter().rev() {
                    canonical.push(component);
                }
                return Ok(canonical);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let component = cursor.file_name().ok_or(error)?;
                absent.push(component.to_os_string());
                cursor = cursor.parent().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "no canonical ancestor")
                })?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Must only be called from `with_staged_locks` for these exact images.
pub(crate) fn commit_staged_locked<I: BatchIo>(
    images: &[StagedImage],
    order: &[(PathBuf, usize)],
    io: &mut I,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<(usize, I::Report)>, BatchAbort> {
    let _project_lock = match (order.first(), io.lock_writes()) {
        (Some((_, index)), Err(error)) => {
            return Err(BatchAbort::WriteFailed {
                index: *index,
                reason: error.to_string(),
                restored: 0,
                uncertain: Vec::new(),
            });
        }
        (_, lock) => lock.ok().flatten(),
    };
    let mut reals = vec![None; images.len()];
    for (_, index) in order {
        let image = &images[*index];
        match io.matches(image, image.original.as_deref()) {
            Ok(true) => {}
            Ok(false) => return Err(BatchAbort::Conflict { index: *index }),
            Err(_) => return Err(BatchAbort::PreflightUnavailable { index: *index }),
        }
        if image.original.is_some() {
            reals[*index] = Some(
                io.read_real(image)
                    .map_err(|_| BatchAbort::PreflightUnavailable { index: *index })?,
            );
        }
    }
    let mut reports = Vec::with_capacity(images.len());
    let mut attempted = Vec::new();
    for (_, index) in order {
        if cancel.is_some_and(|signal| signal.load(Ordering::Acquire)) {
            let (restored, uncertain) = rollback(images, &reals, io, &attempted);
            return Err(BatchAbort::Cancelled {
                attempted: attempted.len(),
                restored,
                uncertain,
            });
        }
        attempted.push(*index);
        match io.write(
            &images[*index],
            reals[*index].as_deref(),
            &images[*index].replacement,
        ) {
            Ok(report) => {
                reports.push((*index, report));
                if !matches!(
                    io.matches(&images[*index], Some(&images[*index].replacement)),
                    Ok(true)
                ) {
                    let (restored, uncertain) = rollback(images, &reals, io, &attempted);
                    return Err(BatchAbort::WriteFailed {
                        index: *index,
                        reason: "post_image_unverified".to_string(),
                        restored,
                        uncertain,
                    });
                }
            }
            Err(reason) => {
                let (restored, uncertain) = rollback(images, &reals, io, &attempted);
                return Err(BatchAbort::WriteFailed {
                    index: *index,
                    reason,
                    restored,
                    uncertain,
                });
            }
        }
    }
    // A later write or an external actor can change an earlier target after its
    // per-write check. Re-attest the complete postimage set before committing.
    for (_, index) in order {
        if !matches!(
            io.matches(&images[*index], Some(&images[*index].replacement)),
            Ok(true)
        ) {
            let (restored, uncertain) = rollback(images, &reals, io, &attempted);
            return Err(BatchAbort::WriteFailed {
                index: *index,
                reason: "batch_post_image_unverified".to_string(),
                restored,
                uncertain,
            });
        }
    }
    Ok(reports)
}

fn rollback<I: BatchIo>(
    images: &[StagedImage],
    reals: &[Option<Vec<u8>>],
    io: &mut I,
    attempted: &[usize],
) -> (usize, Vec<usize>) {
    let mut restored = 0;
    let mut uncertain = Vec::new();
    for index in attempted.iter().rev() {
        let image = &images[*index];
        if matches!(io.matches(image, image.original.as_deref()), Ok(true)) {
            continue;
        }
        if !matches!(io.matches(image, Some(&image.replacement)), Ok(true)) {
            uncertain.push(*index);
            continue;
        }
        let Some(real) = reals[*index].as_deref() else {
            // A created file cannot be restored with a replacement write. Keep
            // the known postimage and report an explicit partial outcome.
            uncertain.push(*index);
            continue;
        };
        let _ = io.write_real(image, real);
        if matches!(io.matches(image, Some(real)), Ok(true)) {
            restored += 1;
        } else {
            uncertain.push(*index);
        }
    }
    (restored, uncertain)
}

#[cfg(feature = "server")]
pub(crate) struct ProtocolBatchIo<'a> {
    pub repo_root: &'a std::path::Path,
    pub project_state_dir: Option<&'a crate::domain::ProjectStateDir>,
}

#[cfg(feature = "server")]
impl BatchIo for ProtocolBatchIo<'_> {
    type Report = super::atomic_write::AtomicWriteReport;

    fn lock_writes(&self) -> std::io::Result<Option<std::fs::File>> {
        super::atomic_write::lock_project_writes(self.project_state_dir)
    }

    fn matches(&mut self, image: &StagedImage, expected: Option<&[u8]>) -> Result<bool, String> {
        let expected = expected.ok_or_else(|| "batch_absent_target_unsupported".to_string())?;
        std::fs::read(&image.absolute)
            .map(|bytes| {
                super::atomic_write::base_matches_disk(
                    self.repo_root,
                    &image.absolute,
                    Some(image.relative.as_path()),
                    &bytes,
                    expected,
                )
            })
            .map_err(|_| "batch_preimage_unreadable".to_string())
    }

    fn write(
        &mut self,
        image: &StagedImage,
        before: Option<&[u8]>,
        bytes: &[u8],
    ) -> Result<Self::Report, String> {
        super::atomic_write::atomic_write_file_expected(
            self.repo_root,
            self.project_state_dir,
            &image.absolute,
            Some(image.relative.as_path()),
            before,
            bytes,
            None,
        )
        .map_err(|error| error.to_string())
    }

    fn read_real(&mut self, image: &StagedImage) -> Result<Vec<u8>, String> {
        std::fs::read(&image.absolute).map_err(|_| "batch_preimage_unreadable".to_string())
    }

    fn write_real(&mut self, image: &StagedImage, bytes: &[u8]) -> Result<(), String> {
        let before = self.read_real(image)?;
        super::atomic_write::atomic_write_real_bytes(
            self.repo_root,
            self.project_state_dir,
            &image.absolute,
            Some(&before),
            bytes,
            None,
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }
}

pub(crate) fn refuse_unrestorable_masked_runs(images: &[StagedImage]) -> Result<(), String> {
    images.iter().try_for_each(|image| {
        super::atomic_write::restore_masked_runs(
            &staged_root(image),
            &image.absolute,
            Some(image.relative.as_path()),
            &image.replacement,
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    })
}

fn staged_root(image: &StagedImage) -> PathBuf {
    image
        .absolute
        .ancestors()
        .nth(image.relative.components().count())
        .unwrap_or(&image.absolute)
        .to_path_buf()
}

pub(crate) struct EmbeddedBatchIo {
    write: crate::live_index::index_lifecycle::activation::WriteAuthority,
    last_receipt: Option<crate::live_index::index_lifecycle::physical_root::WriteReceipt>,
    /// The pre-write snapshot `ProtocolBatchIo` takes through
    /// `atomic_write_file`, for the lanes whose MCP twin reports it.
    tee: Option<super::tee::Tee>,
}

impl EmbeddedBatchIo {
    pub(crate) fn new(
        write: crate::live_index::index_lifecycle::activation::WriteAuthority,
    ) -> Self {
        Self {
            write,
            last_receipt: None,
            tee: None,
        }
    }

    /// Snapshot each target into the tee before writing it, as MCP's batch
    /// writer does.
    #[cfg(feature = "embed")]
    pub(crate) fn with_tee(mut self, tee: super::tee::Tee) -> Self {
        self.tee = Some(tee);
        self
    }

    pub(crate) fn finish(mut self) -> Result<(), String> {
        match self.last_receipt.take() {
            Some(receipt) => self.write.finish_committed(receipt),
            None => self.write.finish_no_side_effect(),
        }
        .map(|_| ())
        .map_err(|_| "batch_source_publication_uncertain".to_string())
    }
}

impl BatchIo for EmbeddedBatchIo {
    type Report = Option<super::tee::TeeSnapshot>;

    fn matches(&mut self, image: &StagedImage, expected: Option<&[u8]>) -> Result<bool, String> {
        let exact = self
            .write
            .matches_optional_beneath(&image.relative, expected)
            .map_err(|_| "batch_source_image_unavailable".to_string())?;
        Ok(exact
            || expected.is_some_and(|expected| {
                crate::index_lifecycle::guidance::read_gate::read_regular_file(&image.absolute)
                    .is_ok_and(|on_disk| {
                        super::atomic_write::base_matches_disk(
                            &staged_root(image),
                            &image.absolute,
                            Some(image.relative.as_path()),
                            &on_disk,
                            expected,
                        )
                    })
            }))
    }

    fn write(
        &mut self,
        image: &StagedImage,
        _before: Option<&[u8]>,
        bytes: &[u8],
    ) -> Result<Self::Report, String> {
        let bytes = &*super::atomic_write::restore_masked_runs(
            &staged_root(image),
            &image.absolute,
            Some(image.relative.as_path()),
            bytes,
        )
        .map_err(|error| error.to_string())?;
        self.write_bytes(image, bytes)
    }

    fn read_real(&mut self, image: &StagedImage) -> Result<Vec<u8>, String> {
        crate::index_lifecycle::guidance::read_gate::read_regular_file(&image.absolute)
            .map_err(|_| "batch_source_image_unavailable".to_string())
    }

    fn write_real(&mut self, image: &StagedImage, bytes: &[u8]) -> Result<(), String> {
        self.write_bytes(image, bytes).map(|_| ())
    }
}

impl EmbeddedBatchIo {
    fn write_bytes(
        &mut self,
        image: &StagedImage,
        bytes: &[u8],
    ) -> Result<Option<super::tee::TeeSnapshot>, String> {
        let tee = self.tee.as_ref().map(|tee| {
            tee.snapshot(&image.absolute)
                .unwrap_or_else(|err| super::tee::TeeSnapshot::Warning {
                    original_path: image.absolute.clone(),
                    message: format!("unexpected tee snapshot error: {err}"),
                })
        });
        let receipt = if image.owner_only {
            self.write.write_owner_only(&image.relative, bytes)
        } else {
            self.write.write(&image.relative, bytes)
        }
        .map_err(|_| "batch_source_write_uncertain".to_string())?;
        self.last_receipt = Some(receipt);
        Ok(tee)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::*;

    struct MemoryIo {
        files: BTreeMap<PathBuf, Vec<u8>>,
        fail_on: PathBuf,
        leave_third_image: bool,
    }

    impl BatchIo for MemoryIo {
        type Report = ();

        fn matches(
            &mut self,
            image: &StagedImage,
            expected: Option<&[u8]>,
        ) -> Result<bool, String> {
            Ok(self.files.get(&image.absolute).map(Vec::as_slice) == expected)
        }

        fn write(
            &mut self,
            image: &StagedImage,
            _before: Option<&[u8]>,
            bytes: &[u8],
        ) -> Result<Self::Report, String> {
            if image.absolute == self.fail_on && bytes == image.replacement {
                if self.leave_third_image {
                    self.files
                        .insert(image.absolute.clone(), b"third image".to_vec());
                }
                return Err("injected failure".to_string());
            }
            self.files.insert(image.absolute.clone(), bytes.to_vec());
            Ok(())
        }

        fn read_real(&mut self, image: &StagedImage) -> Result<Vec<u8>, String> {
            self.files
                .get(&image.absolute)
                .cloned()
                .ok_or_else(|| "absent".to_string())
        }

        fn write_real(&mut self, image: &StagedImage, bytes: &[u8]) -> Result<(), String> {
            self.files.insert(image.absolute.clone(), bytes.to_vec());
            Ok(())
        }
    }

    fn image(root: &Path, name: &str) -> StagedImage {
        let absolute = root.join(name);
        std::fs::write(&absolute, b"original").expect("create canonical target");
        StagedImage {
            relative: PathBuf::from(name),
            absolute,
            original: Some(b"original".to_vec()),
            replacement: b"replacement".to_vec(),
            owner_only: false,
        }
    }

    #[test]
    fn second_write_failure_rolls_back_first_without_claiming_commit() {
        let root = tempfile::tempdir().expect("temporary root");
        let first = image(root.path(), "first.rs");
        let second = image(root.path(), "second.rs");
        let mut io = MemoryIo {
            files: [
                (first.absolute.clone(), first.original.clone().unwrap()),
                (second.absolute.clone(), second.original.clone().unwrap()),
            ]
            .into(),
            fail_on: second.absolute.clone(),
            leave_third_image: false,
        };
        let result =
            commit_staged(&[first, second], &mut io, None).expect_err("second write must fail");
        assert!(
            matches!(result, BatchAbort::WriteFailed { restored: 1, ref uncertain, .. } if uncertain.is_empty())
        );
        assert!(
            io.files
                .values()
                .all(|bytes| bytes.as_slice() == b"original")
        );
    }

    #[cfg(feature = "embed")]
    #[test]
    fn third_image_is_never_overwritten_during_rollback() {
        let root = tempfile::tempdir().expect("temporary root");
        let first = image(root.path(), "first.rs");
        let second = image(root.path(), "second.rs");
        let mut io = MemoryIo {
            files: [
                (first.absolute.clone(), first.original.clone().unwrap()),
                (second.absolute.clone(), second.original.clone().unwrap()),
            ]
            .into(),
            fail_on: second.absolute.clone(),
            leave_third_image: true,
        };
        let second_path = second.absolute.clone();
        let result =
            commit_staged(&[first, second], &mut io, None).expect_err("second write must fail");
        assert!(result.rollback_uncertain());
        assert_eq!(
            io.files.get(&second_path).expect("second image").as_slice(),
            b"third image"
        );
    }

    #[test]
    fn created_target_is_preflighted_and_partial_creation_is_reported_uncertain() {
        let root = tempfile::tempdir().expect("temporary root");
        let created = StagedImage {
            relative: PathBuf::from("a-new-dir/a-new-file"),
            absolute: root.path().join("a-new-dir/a-new-file"),
            original: None,
            replacement: b"created".to_vec(),
            owner_only: false,
        };
        let failing = image(root.path(), "z-existing-file");
        let mut io = MemoryIo {
            files: [(failing.absolute.clone(), failing.original.clone().unwrap())].into(),
            fail_on: failing.absolute.clone(),
            leave_third_image: false,
        };
        let created_path = created.absolute.clone();
        let error = commit_staged(&[created, failing], &mut io, None)
            .expect_err("second write fails after creating absent target");
        assert!(
            matches!(error, BatchAbort::WriteFailed { ref uncertain, .. } if uncertain == &[0])
        );
        assert_eq!(
            io.files.get(&created_path).map(Vec::as_slice),
            Some(b"created".as_slice())
        );
        assert_eq!(
            canonical_lock_key(&created_path).expect("absent parent lock key"),
            dunce::canonicalize(root.path())
                .expect("canonical root")
                .join("a-new-dir")
                .join("a-new-file")
        );
    }

    #[cfg(feature = "server")]
    #[test]
    fn disk_write_leaf_refuses_unspliced_marker_run() {
        let root = tempfile::tempdir().expect("temporary root");
        let value = ["Qz7Xk", "R2vTm", "9WbN4", "pLs8H", "dJ3cY", "w6Ft"].concat();
        let key = ["api", "_key"].concat();
        let real = format!("{key} = \"{value}\"\nx = 1\n");
        let absolute = root.path().join("app.py");
        std::fs::write(&absolute, &real).expect("write source");
        let masked = format!("{key} = \"{}\"\nx = 1\n", "*".repeat(value.len()));
        let staged = |replacement: String| StagedImage {
            relative: PathBuf::from("app.py"),
            absolute: absolute.clone(),
            original: Some(masked.clone().into_bytes()),
            replacement: replacement.into_bytes(),
            owner_only: false,
        };
        let mut io = ProtocolBatchIo {
            repo_root: root.path(),
            project_state_dir: None,
        };
        let cut = format!("{key} = \"abc{}\"\nx = 2\n", "*".repeat(value.len() - 3));
        let error = commit_staged(&[staged(cut)], &mut io, None)
            .expect_err("a cut masked run never reaches disk");
        match error {
            BatchAbort::WriteFailed {
                reason,
                restored: 0,
                ref uncertain,
                ..
            } if uncertain.is_empty() => {
                assert!(reason.contains("app.py:1"), "{reason}");
                assert!(reason.contains("Nothing was written"), "{reason}");
                assert!(!reason.contains(&value[..8]), "{reason}");
            }
            other => panic!("unexpected abort: {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&absolute).unwrap(), real);

        let kept = format!("{key} = \"{}\"\nx = 2\n", "*".repeat(value.len()));
        commit_staged(&[staged(kept)], &mut io, None).expect("a kept masked run commits");
        assert_eq!(
            std::fs::read_to_string(&absolute).unwrap(),
            format!("{key} = \"{value}\"\nx = 2\n")
        );
    }

    #[cfg(feature = "server")]
    #[test]
    fn an_outside_edit_to_a_later_file_is_kept_and_fails_the_batch() {
        struct EditsLaterFile<'a> {
            inner: ProtocolBatchIo<'a>,
            later: PathBuf,
        }

        impl BatchIo for EditsLaterFile<'_> {
            type Report = ();

            fn matches(
                &mut self,
                image: &StagedImage,
                expected: Option<&[u8]>,
            ) -> Result<bool, String> {
                self.inner.matches(image, expected)
            }

            fn write(
                &mut self,
                image: &StagedImage,
                before: Option<&[u8]>,
                bytes: &[u8],
            ) -> Result<(), String> {
                self.inner.write(image, before, bytes)?;
                std::fs::write(&self.later, b"outside edit").map_err(|error| error.to_string())
            }

            fn read_real(&mut self, image: &StagedImage) -> Result<Vec<u8>, String> {
                self.inner.read_real(image)
            }

            fn write_real(&mut self, image: &StagedImage, bytes: &[u8]) -> Result<(), String> {
                self.inner.write_real(image, bytes)
            }
        }

        let root = tempfile::tempdir().expect("temporary root");
        let staged = |name: &str| {
            let absolute = root.path().join(name);
            std::fs::write(&absolute, b"old").expect("write source");
            StagedImage {
                relative: PathBuf::from(name),
                absolute,
                original: Some(b"old".to_vec()),
                replacement: b"new".to_vec(),
                owner_only: false,
            }
        };
        let images = [staged("a.txt"), staged("b.txt")];
        let mut io = EditsLaterFile {
            inner: ProtocolBatchIo {
                repo_root: root.path(),
                project_state_dir: None,
            },
            later: images[1].absolute.clone(),
        };
        let error = commit_staged(&images, &mut io, None).expect_err("the later file changed");
        assert!(
            matches!(
                error,
                BatchAbort::WriteFailed {
                    index: 1,
                    restored: 1,
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(std::fs::read(&images[0].absolute).unwrap(), b"old");
        assert_eq!(std::fs::read(&images[1].absolute).unwrap(), b"outside edit");
    }

    #[cfg(feature = "server")]
    #[test]
    fn rollback_over_a_replaced_masked_value_writes_the_real_bytes_back() {
        let root = tempfile::tempdir().expect("temporary root");
        let key = ["api", "_key"].concat();
        let first_value = ["Qz7Xk", "R2vTm", "9WbN4", "pLs8H", "dJ3cY", "w6Ft"].concat();
        let second_value = ["Hn4Pw", "T8sLq", "2VxZr", "6KmYc", "bG9Fd", "j3Ra"].concat();
        let masked_line = |value: &str| format!("{key} = \"{}\"\n", "*".repeat(value.len()));
        let first_real = format!("{key} = \"{first_value}\"\nx = 1\n");
        let second_real = format!("{key} = \"{second_value}\"\ny = 1\n");
        let first_path = root.path().join("a.py");
        let second_path = root.path().join("b.py");
        std::fs::write(&first_path, &first_real).expect("write first source");
        std::fs::write(&second_path, &second_real).expect("write second source");
        let first = StagedImage {
            relative: PathBuf::from("a.py"),
            absolute: first_path.clone(),
            original: Some(format!("{}x = 1\n", masked_line(&first_value)).into_bytes()),
            replacement: format!("{key} = os.environ[\"APP_KEY\"]\nx = 1\n").into_bytes(),
            owner_only: false,
        };
        let second = StagedImage {
            relative: PathBuf::from("b.py"),
            absolute: second_path.clone(),
            original: Some(format!("{}y = 1\n", masked_line(&second_value)).into_bytes()),
            replacement: format!(
                "{key} = \"abc{}\"\ny = 2\n",
                "*".repeat(second_value.len() - 3)
            )
            .into_bytes(),
            owner_only: false,
        };
        let mut io = ProtocolBatchIo {
            repo_root: root.path(),
            project_state_dir: None,
        };
        let error = commit_staged(&[first, second], &mut io, None)
            .expect_err("the cut run in the second file fails the batch");
        let on_disk = std::fs::read(&first_path).expect("read first source");
        assert!(
            !crate::knowledge::masking::holds_mask_run(&on_disk),
            "rollback put a run of '*' on disk"
        );
        assert_eq!(on_disk, first_real.as_bytes());
        assert!(
            matches!(error, BatchAbort::WriteFailed { restored: 1, ref uncertain, .. } if uncertain.is_empty()),
            "{error:?}"
        );
        assert_eq!(std::fs::read_to_string(&second_path).unwrap(), second_real);
    }
}

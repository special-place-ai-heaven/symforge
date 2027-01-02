// V11 write classification (Feature 020 Slice 4, T064): every censused
// writer tool in this file (`replace_symbol_body`, `insert_symbol`,
// `delete_symbol`, `edit_within_symbol`, `batch_edit`, `batch_rename`,
// `batch_insert`) performs no disk I/O of its own — all repository-source
// bytes land through `edit.rs::atomic_write_file`, the permit-gated
// chokepoint, so the SourceMutationPermit is acquired there exactly once
// per write cycle.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use serde::Serialize;

use crate::edit_safety::trust::ProjectConfigTrust;
use crate::index_lifecycle::guidance::edit_body;
use crate::live_index::store::IndexState;
use crate::protocol::result_status::{
    OutcomeClass, RESULT_STATUS_CONTRACT_VERSION, RESULT_STATUS_META_KEY,
};
use crate::protocol::{edit, edit_format, edit_hooks, format};
use crate::watcher;

use super::SymForgeServer;
use super::tools::{is_error_output, is_index_unavailable_output, safe_repo_path_for_freshen};

/// Why an edit target is absent from the index. A file withheld by admission
/// policy is refused with the same message a read gets — naming the rule —
/// rather than "not found", which sent callers looking for a file that exists.
/// `refuse_by_policy` fixes the precedence: path rule, then content admission,
/// then a row the snapshot verify withheld since restore.
fn missing_file_refusal(live: &crate::live_index::LiveIndex, path: &str) -> String {
    crate::protocol::read_gate::refuse_by_policy(live, path)
        .unwrap_or_else(|| format::not_found_file(path))
}

macro_rules! loading_guard {
    ($guard:expr) => {
        match $guard.index_state() {
            IndexState::Ready => {}
            IndexState::Empty => return format::empty_guard_message(),
            IndexState::Loading => {
                return format::loading_guard_message_for(
                    &$guard.snapshot_verify_state(),
                    $guard.load_source() == crate::live_index::IndexLoadSource::EmptyBootstrap,
                );
            }
            IndexState::CircuitBreakerTripped { summary } => {
                return format!("Index degraded: {summary}");
            }
        }
    };
}

#[cfg(test)]
#[cfg(test)]
mod tests {
    use super::{EditResultStatus, classify_edit_output, session_stale_recovery};
    use crate::protocol::surface_probe::{SurfaceProfile, with_connection_surface};
    use std::ffi::OsString;

    #[cfg(windows)]
    #[tokio::test]
    async fn batch_edit_with_idempotency_key_refuses_network_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src/lib.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let original = "fn foo() {}\nfn bar() {}\n";
        std::fs::write(&file, original).unwrap();
        let server = crate::protocol::SymForgeServer::new(
            crate::live_index::LiveIndex::load(dir.path()).unwrap(),
            "network_wd_test".to_string(),
            std::sync::Arc::new(parking_lot::Mutex::new(
                crate::watcher::WatcherInfo::default(),
            )),
            Some(dir.path().to_path_buf()),
            None,
        );
        let root = dir.path().to_string_lossy().to_string();
        let input: crate::protocol::edit::BatchEditInput =
            serde_json::from_value(serde_json::json!({
                "idempotency_key": "network-wd-key",
                "edits": [
                    {"path": "src/lib.rs", "name": "foo", "operation": {"type": "delete"},
                     "working_directory": root},
                    {"path": "src/lib.rs", "name": "bar", "operation": {"type": "delete"},
                     "working_directory": r"\\nonexistent-host.invalid\share"},
                ],
            }))
            .unwrap();
        let output = server
            .batch_edit(rmcp::handler::server::wrapper::Parameters(input))
            .await;
        assert!(output.contains("NetworkPathRefused"), "{output}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    }

    /// Successful outputs echo source lines and agent-provided content. A
    /// refusal phrase inside that echo is data, not a status: the envelope
    /// (or the rename header) proves the apply path was reached and must win
    /// over prose matching, or a successful write reports `isError:true`.
    #[test]
    fn refusals_that_wrote_nothing_are_never_a_success() {
        for text in [
            "Idempotency conflict: existing request a, incoming request b",
            "Write conflict for src/lib.rs; on-disk bytes changed after staging. No batch edit was applied.",
            &super::write_conflict_message("target", "src/lib.rs"),
        ] {
            assert!(
                super::classify_edit_output(text, false).is_terminal_failure(),
                "{text}"
            );
        }
    }

    #[test]
    fn echoed_refusal_phrases_never_downgrade_a_reached_apply_path() {
        use super::{EditResultStatus as S, classify_edit_output as c};
        let rename = "Renamed `old` -> `new` - 2 site(s) across 1 file(s)\n\n                      -- Uncertain matches (NOT applied - review manually) - 1 site(s) --\n                        src/lib.rs\n    L3: let m = \"symbol not found: {name} in {path}\";\n";
        assert_eq!(c(rename, false), S::Success);
        let applied = "Edit safety: structural-edit-safe\nPath authority: repository-bound\n                       Source authority: disk-refreshed\nWrite semantics: atomic write + reindex\n                       Evidence: symbol anchor `src/lib.rs:1`\nReplaced `f`.\n                       Symbol not found: this is the NEW BODY text, echoed back\n";
        assert_eq!(c(applied, false), S::Success);
        let preview = "Edit safety: structural-edit-safe\nPath authority: repository-bound\n                       Source authority: disk-refreshed\nWrite semantics: dry run (no writes)\n                       Evidence: symbol anchor `src/lib.rs:1`\n[DRY RUN] Would replace `f`\n                       Ambiguous: quoted from the preview body\n";
        assert_eq!(c(preview, true), S::DryRunSuccess);
        // A genuine failure sentinel after the envelope still fails.
        let torn = "Edit safety: structural-edit-safe\nWrite semantics: transactional write + rollback + reindex\n                    ROLLBACK INCOMPLETE: src/lib.rs left modified\n";
        assert_eq!(c(torn, false), S::InternalFailure);
    }

    #[test]
    fn edit_output_shapes_that_applied_nothing_never_classify_as_success() {
        use super::{EditResultStatus as S, classify_edit_output as c};
        assert_eq!(
            c("Error: file not found at /repo/src/gone.rs", false),
            S::NotFound
        );
        assert_eq!(
            c("`old` not found within symbol `present`", false),
            S::NotFound
        );
        assert_eq!(
            c("symbol not found: missing in src/lib.rs", false),
            S::NotFound
        );
        assert_eq!(
            c("file not found in index: src/gone.rs", false),
            S::NotFound
        );
        assert_eq!(
            c(
                "replace_symbol_body: edit safety blocked
Required safety: structural",
                false
            ),
            S::InternalFailure
        );
    }

    #[test]
    fn batch_insert_target_failures_name_the_failed_operation() {
        let statuses = super::failed_batch_operation_statuses(
            "Target 2: Symbol not found: beta",
            super::EditResultStatus::NotFound,
        );
        assert_eq!(statuses, vec![(2, super::EditResultStatus::NotFound)]);
    }

    #[test]
    fn daemon_wrapped_edit_errors_classify_as_invalid_request() {
        assert_eq!(
            classify_edit_output(
                "Error in replace_symbol_body: projects must not be empty",
                false
            ),
            EditResultStatus::InvalidRequest
        );
    }

    #[test]
    fn rejected_index_publications_classify_as_retryable_internal_failures() {
        for output in [
            "Error: index refresh for 'src/lib.rs' did not publish; retry the edit.",
            "Error: index refresh for 'src/lib.rs' did not publish; retry the batch edit.",
        ] {
            assert_eq!(
                classify_edit_output(output, false),
                EditResultStatus::InternalFailure,
                "output was: {output}"
            );
        }
    }

    /// Test-only RAII guard serializing `SYMFORGE_SURFACE` mutation so the D23
    /// stale-session regressions can prove the CONNECTION surface overrides the
    /// daemon's own env. Single-threaded test context (`--test-threads=1`).
    struct SurfaceEnvGuard {
        previous: Option<OsString>,
    }

    #[allow(unsafe_code)] // test-only env guard; no concurrent env readers under --test-threads=1.
    impl SurfaceEnvGuard {
        fn set(value: &str) -> Self {
            let previous = std::env::var_os("SYMFORGE_SURFACE");
            // SAFETY: single-threaded test context; no concurrent env readers.
            unsafe { std::env::set_var("SYMFORGE_SURFACE", value) };
            Self { previous }
        }
    }

    #[allow(unsafe_code)] // test-only env guard restores the serialized mutation.
    impl Drop for SurfaceEnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                // SAFETY: single-threaded test context; no concurrent env readers.
                Some(previous) => unsafe { std::env::set_var("SYMFORGE_SURFACE", previous) },
                // SAFETY: single-threaded test context; no concurrent env readers.
                None => unsafe { std::env::remove_var("SYMFORGE_SURFACE") },
            }
        }
    }

    #[tokio::test]
    async fn stale_session_recovery_names_compact_over_full_env() {
        // D23 sibling on the EDIT path: the daemon env is `full`, but the proxied
        // edit is served on a `compact` connection. The stale-session recovery
        // clause the daemon renders and returns verbatim through the proxy MUST
        // name only compact-callable recovery — NEVER `index_folder`, whose compact
        // gate would then refuse the retry (the P0-1 loop this clause prevents).
        // Drives the real `session_stale_recovery` under the same
        // `with_connection_surface` binding the daemon dispatch composes.
        let _surface = SurfaceEnvGuard::set("full");
        let recovery = with_connection_surface(Some(SurfaceProfile::Compact), async {
            session_stale_recovery()
        })
        .await;
        assert!(
            !recovery.contains("index_folder"),
            "compact-connection stale recovery must never name the gated index_folder: {recovery}"
        );
        assert!(
            recovery.contains("SYMFORGE_WORKSPACE_ROOT"),
            "compact-connection stale recovery must name a compact-callable path: {recovery}"
        );
    }

    #[tokio::test]
    async fn stale_session_recovery_names_index_folder_over_compact_env() {
        // Inverse skew: daemon env `compact`, connection `full`. `index_folder` IS
        // callable on the full connection, so the clause MAY (and does) name it —
        // proving the recovery follows the CONNECTION surface, not the daemon env.
        let _surface = SurfaceEnvGuard::set("compact");
        let recovery = with_connection_surface(Some(SurfaceProfile::Full), async {
            session_stale_recovery()
        })
        .await;
        assert!(
            recovery.contains("index_folder"),
            "full-connection stale recovery must name index_folder (callable there): {recovery}"
        );
    }

    #[tokio::test]
    async fn stale_code_session_guides_reindexing_within_connection_policy() {
        use crate::protocol::surface_probe::{connection_tools_from_header, with_connection_tools};

        with_connection_surface(Some(SurfaceProfile::Code), async {
            let hint = with_connection_tools(None, async { session_stale_recovery() }).await;
            assert!(
                hint.contains("add=True") && hint.contains("project_id"),
                "{hint}"
            );
            let restricted = connection_tools_from_header(Some(b"code_execute,search_symbols"));
            let hint = with_connection_tools(restricted, async { session_stale_recovery() }).await;
            assert!(!hint.contains("index_folder"), "{hint}");
        })
        .await;
    }
}

fn project_config_trust_response_suffix(repo_root: &Path) -> Result<Option<String>, String> {
    edit_body::project_config_trust_response_suffix(
        repo_root,
        ProjectConfigTrust::default_store,
        |trust| trust.evaluate(repo_root),
        edit_body::ProjectConfigTrustMode::current,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditResultStatus {
    Success,
    DryRunSuccess,
    NotFound,
    Ambiguous,
    InvalidRequest,
    InternalFailure,
}

impl EditResultStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::DryRunSuccess => "dry_run_success",
            Self::NotFound => "not_found",
            Self::Ambiguous => "ambiguous",
            Self::InvalidRequest => "invalid_request",
            Self::InternalFailure => "internal_failure",
        }
    }

    const fn outcome_class(self) -> OutcomeClass {
        match self {
            Self::Success | Self::DryRunSuccess => OutcomeClass::Found,
            Self::NotFound => OutcomeClass::NotFound,
            Self::Ambiguous => OutcomeClass::Ambiguous,
            Self::InvalidRequest => OutcomeClass::InvalidRequest,
            Self::InternalFailure => OutcomeClass::InternalFailure,
        }
    }

    /// The mutation rule: anything that did not apply (or preview) a change is
    /// a host-visible failure. This is deliberately stricter than the read-side
    /// [`OutcomeClass::is_error`]: an empty or not-found READ is a successful
    /// query, but a not-found or ambiguous WRITE performed no write, and some
    /// hosts keep only `isError` + content, so `_meta` alone cannot say so.
    const fn is_terminal_failure(self) -> bool {
        !matches!(self.outcome_class(), OutcomeClass::Found)
    }
}

fn statused_edit_tool_result(
    text: String,
    status: EditResultStatus,
    operation_statuses: Vec<(usize, EditResultStatus)>,
) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
    let mut status_payload = serde_json::json!({
        "contract_version": RESULT_STATUS_CONTRACT_VERSION,
        "outcome_class": status.outcome_class().as_str(),
        "status": status.as_str(),
    });
    if !operation_statuses.is_empty() {
        status_payload["operations"] = serde_json::Value::Array(
            operation_statuses
                .into_iter()
                .map(|(operation_index, operation_status)| {
                    serde_json::json!({
                        "operation_index": operation_index,
                        "status": operation_status.as_str(),
                        "outcome_class": operation_status.outcome_class().as_str(),
                    })
                })
                .collect(),
        );
    }

    let mut meta = rmcp::model::JsonObject::new();
    meta.insert(RESULT_STATUS_META_KEY.to_string(), status_payload);

    let content = vec![rmcp::model::ContentBlock::text(text)];
    let result = if status.is_terminal_failure() {
        rmcp::model::CallToolResult::error(content)
    } else {
        rmcp::model::CallToolResult::success(content)
    };
    Ok(result.with_meta(Some(rmcp::model::MetaObject(meta))))
}

/// Classify one structural-edit tool's output body.
///
/// Both error-shape predicates are the SHARED ones from `super::tools`, not
/// local copies: this file used to keep byte-identical private duplicates, and
/// when the project-refusal shapes were taught to the read-side copy, the write
/// side silently kept classifying a refused edit as `Success` — `isError: false`
/// for a write that never happened. One predicate, one place to teach a shape.
fn classify_edit_output(text: &str, dry_run: bool) -> EditResultStatus {
    if is_index_unavailable_output(text) {
        return EditResultStatus::InternalFailure;
    }
    // Envelope first. Successful outputs echo source lines (`L3: ...`) and
    // agent-provided bodies, and the repository being edited may itself
    // contain this classifier's refusal phrases as string literals. The edit
    // envelope (`Write semantics:`) and the rename header are emitted only
    // once the apply/preview path was reached, so they are evidence and the
    // prose below is not. Only a genuine post-envelope failure sentinel may
    // still override them.
    let reached_apply_path = text.contains("Write semantics: ") || text.starts_with("Renamed `");
    let torn_after_envelope = text.contains("ROLLBACK INCOMPLETE")
        || text.contains("Write failed")
        || text.starts_with("Error writing ")
        || text.contains("File disappeared:");
    if reached_apply_path && !torn_after_envelope {
        return if dry_run
            || text.contains("[DRY RUN]")
            || text.contains("Write semantics: dry run (no writes)")
        {
            EditResultStatus::DryRunSuccess
        } else {
            EditResultStatus::Success
        };
    }
    if text.contains("Ambiguous:") || text.starts_with("Ambiguous:") {
        EditResultStatus::Ambiguous
    } else if text.starts_with("File not found:")
        || text.starts_with("Symbol not found:")
        || text.contains("Symbol not found:")
        || text.contains("File not indexed:")
        // `EditError::PathNotFound` renders with an `Error:` prefix, which the
        // InvalidRequest arm below would otherwise claim first.
        || text.starts_with("Error: file not found at ")
        // `edit_within_symbol` resolved the symbol but not the old text.
        || text.contains(" not found within symbol ")
        // STEL planner/apply spell the same refusals in lowercase.
        || text.contains("symbol not found:")
        || text.contains("file not found in index:")
    {
        EditResultStatus::NotFound
    } else if text.contains("no repository root configured")
        || text.contains("still loading")
        || text.contains("unavailable")
        || text.starts_with("Error writing ")
        || text.contains("Write failed")
        || text.starts_with(edit_format::WRITE_MODE_FAILED_SENTINEL)
        || text.starts_with("Write conflict for ")
        || text.contains("ROLLBACK INCOMPLETE")
        // A safety refusal applied nothing; the compact facade already treats
        // it as an apply failure (`symforge_edit_internal_failure`).
        || text.contains(": edit safety blocked")
        || text.contains("File disappeared:")
        || text.contains("byte range")
        || text.contains("Session stale")
        || (text.starts_with("Error: index refresh for '")
            && text.contains(" did not publish; retry the "))
    {
        EditResultStatus::InternalFailure
    } else if is_error_output(text)
        || text.starts_with("ProjectConfigTrustEnforced:")
        || text.starts_with("Idempotency conflict:")
        || text.starts_with("Overlapping edits")
        || text.contains("path escapes repo root")
        || text.contains("Path containment error")
        || text.contains("Path resolution error")
    {
        EditResultStatus::InvalidRequest
    } else if dry_run
        || text.contains("[DRY RUN]")
        || text.contains("Write semantics: dry run (no writes)")
    {
        EditResultStatus::DryRunSuccess
    } else {
        EditResultStatus::Success
    }
}

fn success_operation_statuses(
    count: usize,
    status: EditResultStatus,
) -> Vec<(usize, EditResultStatus)> {
    (1..=count).map(|index| (index, status)).collect()
}

fn failed_batch_operation_statuses(
    text: &str,
    status: EditResultStatus,
) -> Vec<(usize, EditResultStatus)> {
    // `batch_edit` reports `Edit N: ...`; `batch_insert` reports
    // `Target N (path): ...`. Both carry the 1-based operation index first.
    let Some(rest) = text
        .strip_prefix("Edit ")
        .or_else(|| text.strip_prefix("Target "))
    else {
        return Vec::new();
    };
    let digits = rest
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect::<String>();
    if digits.is_empty() || !matches!(rest.chars().nth(digits.len()), Some(':' | ' ')) {
        return Vec::new();
    }
    match digits.parse::<usize>() {
        Ok(index) => vec![(index, status)],
        Err(_) => Vec::new(),
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum EditError {
    #[error("Error: file not found at {path}")]
    PathNotFound { path: std::path::PathBuf },
    #[error("Error: session stale at {path} — {recovery}")]
    SessionStale {
        path: std::path::PathBuf,
        recovery: String,
    },
}

/// Surface-aware recovery clause for a stale edit session (TR-02 / FR-012).
///
/// "Refresh repo_root" maps to `index_folder` on the full surface, but that tool
/// is dispatch-gated on the compact surface (`symforge_edit` is reachable there,
/// `index_folder` is not). Computed from the active surface so the message never
/// names a forbidden capability.
fn session_stale_recovery() -> String {
    match crate::protocol::surface_probe::connection_surface_or_env() {
        crate::protocol::surface_probe::SurfaceProfile::Compact => {
            "set SYMFORGE_WORKSPACE_ROOT to the project path and reconnect to refresh repo_root"
                .to_string()
        }
        crate::protocol::surface_probe::SurfaceProfile::Code => {
            format!(
                "{} Check the target project and preview the edit again.",
                super::code_mode_tools::index_recovery_hint(None)
            )
        }
        crate::protocol::surface_probe::SurfaceProfile::Core
        | crate::protocol::surface_probe::SurfaceProfile::Full
        | crate::protocol::surface_probe::SurfaceProfile::Meta => {
            super::code_mode_tools::index_access_hint(None)
                .unwrap_or("call index_folder to refresh repo_root")
                .to_owned()
        }
    }
}

fn edit_capability_label(
    capability: crate::parsing::config_extractors::EditCapability,
) -> &'static str {
    use crate::parsing::config_extractors::EditCapability;

    match capability {
        EditCapability::IndexOnly => "index-only",
        EditCapability::TextEditSafe => "text-edit-safe",
        EditCapability::StructuralEditSafe => "structural-edit-safe",
    }
}

pub(crate) fn prepare_exact_path_for_edit(
    server: &SymForgeServer,
    relative_path: &str,
) -> Result<(PathBuf, edit_format::EditSourceAuthority), String> {
    let expected_gen = server.index.data_plane().current_project_generation();
    let repo_root = server
        .capture_repo_root()
        .ok_or_else(|| "Error: no repository root configured.".to_string())?;
    let abs_path =
        safe_repo_path_for_freshen(&repo_root, relative_path).map_err(|e| format!("Error: {e}"))?;
    // V11 observation lane (C4c): a request-path freshen re-admission
    // observes under the incarnation current at call time — the edit path
    // holds no id across time, so it cannot be a late callback.
    let lane_authority =
        crate::live_index::index_lifecycle::activation::project_source_authority(&repo_root);
    let lane_observer = lane_authority.active_observer();
    // Round 3 item 7: the stat, hash and retry sleeps leave the async worker.
    let freshened = super::tools::off_async_worker(|| {
        watcher::freshen_file_if_stale(
            relative_path,
            &abs_path,
            server.index.data_plane(),
            expected_gen,
            &lane_authority,
            lane_observer,
        )
    });
    let source_authority = match freshened {
        watcher::FreshenResult::Fresh | watcher::FreshenResult::UnstampedAbsent => {
            edit_format::EditSourceAuthority::CurrentIndex
        }
        watcher::FreshenResult::StaleReindexed => edit_format::EditSourceAuthority::DiskRefreshed,
        watcher::FreshenResult::StaleRemoved => {
            return Err(format!("{}", EditError::PathNotFound { path: abs_path }));
        }
        watcher::FreshenResult::GenerationMismatch => {
            return Err(format!(
                "{}",
                EditError::SessionStale {
                    path: abs_path,
                    recovery: session_stale_recovery(),
                }
            ));
        }
        watcher::FreshenResult::PublicationRejected => {
            return Err(format!(
                "Error: index refresh for '{}' did not publish; retry the edit.",
                relative_path
            ));
        }
        watcher::FreshenResult::Unconfirmed(cause) => {
            return Err(format!(
                "Error: '{relative_path}' could not be compared with the disk ({}){}",
                cause.describe(),
                cause.remedy_suffix()
            ));
        }
    };
    Ok((abs_path, source_authority))
}

pub(super) fn prepare_batch_paths_for_edit(
    server: &SymForgeServer,
    relative_paths: &[String],
) -> Result<(PathBuf, edit_format::EditSourceAuthority), String> {
    let expected_gen = server.index.data_plane().current_project_generation();
    let repo_root = server
        .capture_repo_root()
        .ok_or_else(|| "Error: no repository root configured.".to_string())?;
    let mut unique_paths = relative_paths.to_vec();
    unique_paths.sort();
    unique_paths.dedup();

    // V11 observation lane (C4c): request-path freshens observe under the
    // incarnation current at call time (the C3b synchronous-facade ruling).
    let lane_authority =
        crate::live_index::index_lifecycle::activation::project_source_authority(&repo_root);
    let lane_observer = lane_authority.active_observer();
    let mut refreshed = false;
    // Review M10: one transient-retry budget for the whole batch.
    let _retry_budget = crate::discovery::os_response::enter_call_budget();
    for relative_path in unique_paths {
        let abs_path = safe_repo_path_for_freshen(&repo_root, &relative_path)
            .map_err(|e| format!("Error: {e}"))?;
        let freshened = super::tools::off_async_worker(|| {
            watcher::freshen_file_if_stale(
                &relative_path,
                &abs_path,
                server.index.data_plane(),
                expected_gen,
                &lane_authority,
                lane_observer,
            )
        });
        match freshened {
            watcher::FreshenResult::Fresh | watcher::FreshenResult::UnstampedAbsent => {}
            watcher::FreshenResult::StaleReindexed => {
                refreshed = true;
            }
            watcher::FreshenResult::StaleRemoved => {
                tracing::warn!(
                    path = %abs_path.display(),
                    "skipping missing path during batch edit preparation"
                );
            }
            watcher::FreshenResult::GenerationMismatch => {
                return Err(format!(
                    "{}",
                    EditError::SessionStale {
                        path: abs_path,
                        recovery: session_stale_recovery(),
                    }
                ));
            }
            watcher::FreshenResult::PublicationRejected => {
                return Err(format!(
                    "Error: index refresh for '{}' did not publish; retry the batch edit.",
                    relative_path
                ));
            }
            watcher::FreshenResult::Unconfirmed(cause) => {
                return Err(format!(
                    "Error: '{relative_path}' could not be compared with the disk ({}){}",
                    cause.describe(),
                    cause.remedy_suffix()
                ));
            }
        }
    }

    let source_authority = if refreshed {
        edit_format::EditSourceAuthority::DiskRefreshed
    } else {
        edit_format::EditSourceAuthority::CurrentIndex
    };
    Ok((repo_root, source_authority))
}

fn prepare_project_wide_rename(
    server: &SymForgeServer,
    repo_root: &std::path::Path,
) -> edit_format::EditSourceAuthority {
    if watcher::reconcile_stale_files(repo_root, server.index.data_plane()) > 0 {
        edit_format::EditSourceAuthority::DiskRefreshed
    } else {
        edit_format::EditSourceAuthority::CurrentIndex
    }
}

struct BoundMutationReplay {
    active: crate::idempotency::ActiveReplay,
    source: Arc<crate::index_lifecycle::activation::ProjectSourceAuthority>,
}

fn begin_mutation_replay<T: Serialize>(
    server: &SymForgeServer,
    tool_name: &str,
    input: &T,
    idempotency_key: Option<&str>,
    dry_run: bool,
) -> Result<Option<BoundMutationReplay>, String> {
    if dry_run {
        return Ok(None);
    }
    let Some(raw_key) = idempotency_key else {
        return Ok(None);
    };

    let mut request = serde_json::to_value(input)
        .map_err(|error| crate::idempotency::format_tool_error(&error.into()))?;
    if let serde_json::Value::Object(map) = &mut request {
        map.remove("idempotency_key");
    }

    server
        .index
        .with_admitted_replay_source(|root, project_state, source| {
            let project_state = super::secret_remediate::admitted_replay_state(
                server,
                root,
                project_state,
                source,
                "edit",
            )?
            .ok_or_else(|| {
                "Error: durable project-state replay is unavailable for this binding.".to_string()
            })?;
            match crate::idempotency::begin_tool_replay_verified_bound(
                &project_state,
                tool_name,
                raw_key,
                &request,
                source,
            ) {
                Ok(crate::idempotency::ReplayStart::FirstExecution(active)) => {
                    Ok(Some(BoundMutationReplay {
                        active,
                        source: Arc::clone(source),
                    }))
                }
                Ok(crate::idempotency::ReplayStart::Replay(response)) => Err(response),
                Err(error) => Err(crate::idempotency::format_tool_error(&error)),
            }
        })
        .map_err(|_| {
            "Error: durable project-state replay is unavailable for this admission.".to_string()
        })?
        .ok_or_else(|| "Error: durable project-state replay has no bound source.".to_string())?
}

/// NON-RESERVING replay probe mirroring [`begin_mutation_replay`]'s hashing.
///
/// The request hash MUST be computed over exactly the same value
/// `begin_mutation_replay` stores (the typed tool `input`, with
/// `idempotency_key` stripped, hashed under `tool_name`). Reproducing that
/// transformation here — rather than hashing a facade-level request — is what
/// makes an identical `symforge_edit` apply replay hit the record the legacy
/// tool stored on the first apply.
///
/// Returns:
/// - `Ok(Some(response))` — identical key+request already has a stored result;
///   the caller returns it and writes zero bytes.
/// - `Ok(None)` — no reservation exists (first execution, or `dry_run`, or no
///   key); the caller proceeds through its normal gates.
/// - `Err(output)` — an idempotency conflict (same key, different request) or a
///   store error, already formatted for return to the client.
fn probe_mutation_replay<T: Serialize>(
    server: &SymForgeServer,
    tool_name: &str,
    input: &T,
    idempotency_key: Option<&str>,
    dry_run: bool,
) -> Result<Option<String>, String> {
    if dry_run {
        return Ok(None);
    }
    let Some(raw_key) = idempotency_key else {
        return Ok(None);
    };

    let mut request = serde_json::to_value(input)
        .map_err(|error| crate::idempotency::format_tool_error(&error.into()))?;
    if let serde_json::Value::Object(map) = &mut request {
        map.remove("idempotency_key");
    }

    server
        .index
        .with_admitted_replay_source(|root, project_state, source| {
            let project_state = super::secret_remediate::admitted_replay_state(
                server,
                root,
                project_state,
                source,
                "edit",
            )?
            .ok_or_else(|| {
                "Error: durable project-state replay is unavailable for this binding.".to_string()
            })?;
            crate::idempotency::probe_tool_replay_verified_bound(
                &project_state,
                tool_name,
                raw_key,
                &request,
                source,
            )
            .map_err(|error| crate::idempotency::format_tool_error(&error))
        })
        .map_err(|_| {
            "Error: durable project-state replay is unavailable for this admission.".to_string()
        })?
        .ok_or_else(|| "Error: durable project-state replay has no bound source.".to_string())?
}

/// One edit at a time, from reading the file to updating the index, so two
/// edits that arrive together both land instead of one being refused. The
/// daemon queues edits before they get here; `serve` and a client without a
/// daemon do not. Reads never take it.
static EDIT_QUEUE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn write_conflict_message(name: &str, path: &str) -> String {
    format!(
        "{} — guarded apply rejected: {path} changed on disk after this edit of `{name}` read it; \
         the other change was left intact and nothing was written. Read the symbol again and retry, \
         with a new idempotency_key if you passed one.",
        edit_format::WRITE_MODE_FAILED_SENTINEL,
    )
}

fn check_if_match(
    root: &std::path::Path,
    path: &str,
    file: &crate::live_index::store::IndexedFile,
    sym: &crate::domain::SymbolRecord,
    if_match: Option<&str>,
) -> Result<(), String> {
    crate::stel::edit_apply::if_match_accepts(if_match, Some(root), path, file, sym)
        .then_some(())
        .ok_or_else(|| format!("Error: {}", crate::stel::edit_apply::IF_MATCH_MISMATCH))
}

/// The `symforge_edit` local-apply path runs `run_pre_apply_gates` (including
/// the Replace `if_match` guard) BEFORE the legacy tool's own
/// `begin_mutation_replay`. After a first successful apply the body has changed,
/// so an identical replay carrying the ORIGINAL `if_match` would be wrongly
/// rejected by that now-stale guard before the replay lookup could serve the
/// stored result. This probe runs FIRST and short-circuits an identical
/// key+request replay without re-validating `if_match`.
///
/// `step_args` is the planner's step args (which already carry the injected
/// `idempotency_key` and, for Replace, `if_match`). Deserializing it into the
/// SAME typed input the legacy tool receives, then reusing
/// [`probe_mutation_replay`], guarantees the probe hashes the exact value the
/// legacy tool stored on the first apply — so `if_match` presence never
/// reintroduces a hash mismatch.
///
/// Returns the same tri-state as [`probe_mutation_replay`]:
/// `Ok(Some(stored_response))` on an identical replay hit (return it, zero
/// writes), `Ok(None)` on a miss (proceed through the normal gates), and
/// `Err(output)` on an idempotency conflict or store error.
pub(crate) fn probe_symforge_edit_apply_replay(
    server: &SymForgeServer,
    step_tool: &str,
    step_args: &serde_json::Value,
    idempotency_key: Option<&str>,
) -> Result<Option<String>, String> {
    // A dry_run never reserves, so it can never have a stored result to replay.
    // The facade only reaches this probe on apply, but honor the flag defensively.
    let dry_run = step_args
        .get("dry_run")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);

    macro_rules! probe_as {
        ($input:ty) => {{
            let input: $input = serde_json::from_value(step_args.clone())
                .map_err(|error| crate::idempotency::format_tool_error(&error.into()))?;
            probe_mutation_replay(server, step_tool, &input, idempotency_key, dry_run)
        }};
    }

    match step_tool {
        "replace_symbol_body" => probe_as!(edit::ReplaceSymbolBodyInput),
        "insert_symbol" => probe_as!(edit::InsertSymbolInput),
        "edit_within_symbol" => probe_as!(edit::EditWithinSymbolInput),
        // No other tool is a `symforge_edit` apply target; nothing to replay.
        _ => Ok(None),
    }
}

/// Complete a replay record from a receipt captured off written PATHS (the
/// batch executors, which know only paths in `edit_tools.rs`). Edit tools
/// never delete files, so a receipt with any absent or unreadable target
/// means the read-back failed and the record must never replay (no receipt).
fn complete_mutation_replay<'a>(
    idempotency: &Option<BoundMutationReplay>,
    output: &mut String,
    written: &[std::path::PathBuf],
    working_directories: impl IntoIterator<Item = Option<&'a str>>,
) {
    let post_image = crate::idempotency::capture_post_image(written).filter(|receipt| {
        !receipt.targets.is_empty()
            && receipt
                .targets
                .iter()
                .all(|target| target.content_digest.is_some())
    });
    let working_directories: Vec<_> = working_directories.into_iter().collect();
    complete_bound_mutation_replay_with_receipt(
        idempotency,
        output,
        post_image,
        &working_directories,
    );
}

/// The admitted authority of every linked worktree a routed write landed in:
/// each caller `working_directory` outside the indexed root that holds a
/// receipt target. Edit hooks resolved each one before anything was written;
/// binding it here lets the receipt verify that target through its own root.
fn routed_worktree_authorities(
    indexed_root: &std::path::Path,
    receipt: &crate::idempotency::PostImageReceipt,
    working_directories: &[Option<&str>],
) -> Vec<Arc<crate::index_lifecycle::activation::ProjectSourceAuthority>> {
    let indexed_root = dunce::simplified(indexed_root);
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    for directory in working_directories.iter().flatten() {
        if crate::paths::is_network_path(std::path::Path::new(directory)) {
            continue;
        }
        let Ok(root) = crate::worktree::canonicalize(std::path::Path::new(directory)) else {
            continue;
        };
        let root = dunce::simplified(&root).to_path_buf();
        let holds_target = receipt
            .targets
            .iter()
            .any(|target| dunce::simplified(std::path::Path::new(&target.path)).starts_with(&root));
        if root != indexed_root && holds_target && !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
        .iter()
        .map(|root| crate::index_lifecycle::activation::project_source_authority(root))
        .collect()
}

fn complete_bound_mutation_replay_with_receipt(
    idempotency: &Option<BoundMutationReplay>,
    output: &mut String,
    post_image: Option<crate::idempotency::PostImageReceipt>,
    working_directories: &[Option<&str>],
) {
    let Some(idempotency) = idempotency else {
        return;
    };
    let bound = post_image.and_then(|receipt| {
        let linked = routed_worktree_authorities(
            idempotency.source.admitted_root(),
            &receipt,
            working_directories,
        );
        crate::idempotency::bind_post_image_to_sources(receipt, &idempotency.source, &linked)
    });
    if let Err(error) = idempotency
        .active
        .complete_with_post_image(output.clone(), bound)
    {
        output.push_str(&format!(
            "\nIdempotency warning: failed to store replay result: {error}"
        ));
    }
}

fn fail_mutation_replay(idempotency: &Option<BoundMutationReplay>, output: &str) {
    if let Some(idempotency) = idempotency {
        let _ = idempotency.active.fail(output.to_string());
    }
}

fn fail_and_return_bound_mutation_replay(
    idempotency: &Option<BoundMutationReplay>,
    output: String,
) -> String {
    fail_mutation_replay(idempotency, &output);
    output
}

/// Shared remediation actions still own their unwrapped replay claim.
pub(crate) fn fail_and_return_mutation_replay(
    idempotency: &Option<crate::idempotency::ActiveReplay>,
    output: String,
) -> String {
    if let Some(idempotency) = idempotency {
        let _ = idempotency.fail(output.clone());
    }
    output
}

fn symbol_anchor(path: &str, symbol: &crate::domain::SymbolRecord) -> String {
    format!("{path}:{}", symbol.line_range.0.saturating_add(1))
}

#[tool_router(router = edit_tool_router, vis = "pub(crate)")]
impl SymForgeServer {
    // ─── Edit tools (Tier 1) ─────────────────────────────────────────────────

    pub(super) fn check_edit_capability(
        language: &crate::domain::LanguageId,
        required: crate::parsing::config_extractors::EditCapability,
        tool_name: &str,
    ) -> Option<String> {
        use crate::parsing::config_extractors::{EditCapability, edit_capability_for_language};
        if let Some(cap) = edit_capability_for_language(language) {
            let allowed = match required {
                EditCapability::IndexOnly => false,
                EditCapability::TextEditSafe => {
                    matches!(
                        cap,
                        EditCapability::TextEditSafe | EditCapability::StructuralEditSafe
                    )
                }
                EditCapability::StructuralEditSafe => {
                    matches!(cap, EditCapability::StructuralEditSafe)
                }
            };
            if !allowed {
                let suggestion = match required {
                    EditCapability::StructuralEditSafe => {
                        "use edit_within_symbol for scoped text replacements, or the built-in Edit tool for raw text edits."
                    }
                    EditCapability::TextEditSafe => {
                        "use the built-in Edit tool for raw text edits in this file type."
                    }
                    EditCapability::IndexOnly => {
                        "inspect the file with read-only tools or use the built-in Edit tool for raw text edits."
                    }
                };
                return Some(edit_format::format_capability_warning(
                    tool_name,
                    &language.to_string(),
                    edit_capability_label(required),
                    edit_capability_label(cap),
                    suggestion,
                ));
            }
        }
        None // No capability restriction
    }

    /// The success-only post-edit impact footer for `path`, which the shared
    /// answer renderer appends after a single leading newline.
    ///
    /// Computes the distinct dependent file count and (when git
    /// temporal data is `Ready`) the top co-change partners via
    /// `format::edit_impact_summary`. The dependents come from the read snapshot
    /// (`self.index.data_plane().read()` → `&LiveIndex`) and the co-changes from the lock-free
    /// temporal snapshot on the shared handle (`self.index.data_plane().git_temporal()`). If the
    /// index is not `Ready` (loading/empty), there is no footer — it is
    /// best-effort and never blocks a successful edit response.
    fn impact_footer_text(&self, path: &str) -> Option<String> {
        // T046: one capture — the dependency counts and the co-change rows in
        // one footer describe the same publication.
        let generation = self.index.data_plane().published_generation();
        let guard = &generation.live;
        if !matches!(guard.index_state(), IndexState::Ready) {
            return None;
        }
        let temporal = &generation.code_signals.temporal;
        Some(edit_body::impact_footer_for(guard, temporal, path))
    }

    /// Replace a symbol's entire definition with new source code. The index resolves the symbol's
    /// byte range server-side — no need to read the file first. Content is auto-indented to match
    /// the original symbol's indentation level.
    /// NOT for small edits within a symbol (use edit_within_symbol).
    /// NOT for removing a symbol entirely (use delete_symbol).
    #[tool(
        name = "replace_symbol_body",
        description = "Replace a symbol's entire definition; the index resolves the range (no prior read). Not a small inner edit (edit_within_symbol) or a deletion (delete_symbol).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub(crate) async fn replace_symbol_body_tool(
        &self,
        params: Parameters<edit::ReplaceSymbolBodyInput>,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        let started = Instant::now();
        let dry_run = params.0.dry_run.unwrap_or(false);
        let output = self.replace_symbol_body(params).await;
        let status = classify_edit_output(&output, dry_run);
        self.record_tool_completion_with_success(
            "replace_symbol_body",
            &output,
            started.elapsed(),
            status.outcome_class(),
            !status.is_terminal_failure(),
        );
        statused_edit_tool_result(output, status, Vec::new())
    }

    pub(crate) async fn replace_symbol_body(
        &self,
        params: Parameters<edit::ReplaceSymbolBodyInput>,
    ) -> String {
        if let Some(result) = self.proxy_tool_call("replace_symbol_body", &params.0).await {
            return result;
        }
        let _turn = EDIT_QUEUE.lock().await;
        if let Some(refusal) = self.foreign_project_refusal(params.0.project.as_deref()) {
            return refusal;
        }
        self.note_worktree_misuse_if_active(params.0.working_directory.as_deref());
        {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            if guard.capture_shared_file(&params.0.path).is_none() {
                return missing_file_refusal(&guard, &params.0.path);
            }
        }
        let (abs_path, source_authority) = match prepare_exact_path_for_edit(self, &params.0.path) {
            Ok(prepared) => prepared,
            Err(e) => return e,
        };
        let repo_root = match self.capture_repo_root() {
            Some(root) => root,
            None => return "Error: no repository root configured.".to_string(),
        };
        let project_state = self.capture_project_state_dir();
        let project_config_trust_suffix = match project_config_trust_response_suffix(&repo_root) {
            Ok(suffix) => suffix,
            Err(message) => return message,
        };
        let idempotency = match begin_mutation_replay(
            self,
            "replace_symbol_body",
            &params.0,
            params.0.idempotency_key.as_deref(),
            params.0.dry_run.unwrap_or(false),
        ) {
            Ok(idempotency) => idempotency,
            Err(output) => return output,
        };
        let working_directory = params
            .0
            .working_directory
            .as_deref()
            .map(std::path::Path::new);
        let hook_ctx = edit_hooks::EditContext {
            relative_path: &params.0.path,
            indexed_absolute_path: &abs_path,
            repo_root: &repo_root,
            project_state_dir: project_state.as_ref(),
            working_directory,
        };
        let resolved_target = match edit_hooks::resolve(&hook_ctx) {
            Ok(r) => r,
            Err(e) => {
                return fail_and_return_bound_mutation_replay(&idempotency, format!("Error: {e}"));
            }
        };
        let resolved_path = resolved_target.target_path.clone();
        let file = {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            guard.capture_shared_file(&params.0.path)
        };
        let file = match file {
            Some(f) => f,
            None => {
                return fail_and_return_bound_mutation_replay(
                    &idempotency,
                    format::not_found_file(&params.0.path),
                );
            }
        };
        // Review finding 5 (post-v7.19.0): a rerouted edit must splice into
        // the worktree TARGET's current bytes. The index mirrors the indexed
        // copy (routed writes never touch it), so using index content as the
        // base would silently discard every earlier routed edit to this file.
        let edit_base = match edit::rebase_edit_base_for_reroute(file, &resolved_target) {
            Ok(base) => base,
            Err(e) => return fail_and_return_bound_mutation_replay(&idempotency, e),
        };
        let source_authority = if edit_base.rebased {
            edit_format::EditSourceAuthority::WorktreeTarget
        } else {
            source_authority
        };
        let file = edit_base.file;
        if let Some(warning) = Self::check_edit_capability(
            &file.language,
            crate::parsing::config_extractors::EditCapability::StructuralEditSafe,
            "replace_symbol_body",
        ) {
            return fail_and_return_bound_mutation_replay(&idempotency, warning);
        }
        let (_, sym) = match edit::resolve_or_error(
            &file,
            &params.0.name,
            params.0.kind.as_deref(),
            params.0.symbol_line,
        ) {
            Ok(s) => s,
            Err(e) => return fail_and_return_bound_mutation_replay(&idempotency, e),
        };
        if let Err(message) = check_if_match(
            &repo_root,
            &params.0.path,
            &file,
            &sym,
            params.0.if_match.as_deref(),
        ) {
            return fail_and_return_bound_mutation_replay(&idempotency, message);
        }
        let evidence_anchor = symbol_anchor(&params.0.path, &sym);
        let source = crate::edit_safety::structural::SourceTree::new(
            &file.content,
            &file.language,
            &params.0.path,
        );
        let prepared = match crate::edit_safety::structural::prepare_replace(
            &source,
            &sym,
            &params.0.new_body,
            crate::edit_safety::structural::list_member(&source, &sym),
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                return fail_and_return_bound_mutation_replay(
                    &idempotency,
                    format!("Error: {error}"),
                );
            }
        };
        let old_bytes = prepared.old_bytes;
        let inserted_bytes = prepared.inserted_bytes;
        let new_content = prepared.new_content;
        let syntax = match crate::edit_safety::structural::syntax_check(
            &source,
            &new_content,
            crate::edit_safety::structural::SyntaxEdit::Text,
        ) {
            crate::edit_safety::structural::SyntaxCheck::Regressed(message) => {
                return fail_and_return_bound_mutation_replay(&idempotency, message);
            }
            verdict => verdict.reply_line(),
        };
        if params.0.dry_run == Some(true) {
            let old_bytes = (sym.byte_range.1 - sym.byte_range.0) as usize;
            let summary = format!(
                "{}\n{syntax}",
                edit_body::dry_run_replace_summary(
                    &params.0.name,
                    &params.0.path,
                    old_bytes,
                    params.0.new_body.len(),
                )
            );
            return edit_body::render_single_edit_answer(&edit_body::SingleEditAnswer {
                safety: edit_format::EditSafetyMode::StructuralEditSafe,
                authority: source_authority,
                semantics: edit_format::EditWriteSemantics::DryRunNoWrites,
                anchor: &evidence_anchor,
                summary: &summary,
                stale_warnings: "",
                tee: "",
                reroute: "",
                tee_before_reroute: true,
                trust: project_config_trust_suffix.as_deref(),
                impact: None,
            });
        }
        // `file.content` is the exact base the splice was computed against: the
        // index snapshot, or under a reroute the worktree target's own bytes. The
        // write refuses when the disk no longer holds it.
        let write_report = match edit::guarded_atomic_write_file_expected(
            &repo_root,
            project_state.as_ref(),
            &resolved_path,
            Some(std::path::Path::new(&params.0.path)),
            &file.content,
            &new_content,
            None,
        ) {
            Ok(edit::GuardedWriteOutcome::Written(report)) => report,
            Ok(edit::GuardedWriteOutcome::Rejected) => {
                let output = write_conflict_message(&params.0.name, &params.0.path);
                fail_mutation_replay(&idempotency, &output);
                return output;
            }
            Err(e) => {
                let output = format!("Error writing {}: {e}", params.0.path);
                fail_mutation_replay(&idempotency, &output);
                return output;
            }
        };
        let old_sig = edit::extract_signature(&file.content, sym.byte_range);
        let new_sig = params.0.new_body.lines().next().unwrap_or("").to_string();
        // Detect parent impl type for type-aware reference filtering.
        // Methods inside `impl Foo` only warn about refs in files that also mention `Foo`.
        let parent_type = edit::find_parent_impl_type(&file, &sym);
        // Review finding 5 (post-v7.19.0): only a pass-through write updates
        // the index. A routed write leaves the indexed copy untouched, so
        // replacing the index entry with worktree bytes would make the index
        // lie about the indexed root — and the next edit's freshness check
        // would "correct" it back from disk, erasing the routed state it was
        // spliced from.
        if !resolved_target.rerouted {
            edit::reindex_after_write(
                self.index.data_plane(),
                &resolved_path,
                &params.0.path,
                &new_content,
                file.language,
            );
        }
        edit_hooks::after_commit(&hook_ctx, &resolved_path);
        let warnings = edit::detect_stale_references(
            self.index.data_plane(),
            &params.0.path,
            &params.0.name,
            &old_sig,
            &new_sig,
            parent_type.as_deref(),
            Some(&file.language),
        );
        let impact = self.impact_footer_text(&params.0.path);
        let mut result = edit_body::render_single_edit_answer(&edit_body::SingleEditAnswer {
            safety: edit_format::EditSafetyMode::StructuralEditSafe,
            authority: source_authority,
            semantics: edit_format::EditWriteSemantics::AtomicWriteAndReindex,
            anchor: &evidence_anchor,
            summary: &format!(
                "{}\n{syntax}",
                edit_format::format_replace(
                    &params.0.path,
                    &params.0.name,
                    &sym.kind.to_string(),
                    old_bytes,
                    inserted_bytes,
                )
            ),
            stale_warnings: &edit_format::format_stale_warnings(
                &params.0.path,
                &params.0.name,
                &warnings,
            ),
            tee: &edit::format_tee_snapshot_suffix(&write_report),
            reroute: &edit_format::format_reroute_suffix(working_directory, &resolved_target),
            tee_before_reroute: true,
            trust: project_config_trust_suffix.as_deref(),
            impact: impact.as_deref(),
        });
        complete_bound_mutation_replay_with_receipt(
            &idempotency,
            &mut result,
            Some(crate::idempotency::post_image_from_written_bytes(
                &resolved_target.target_path,
                &new_content,
            )),
            &[params.0.working_directory.as_deref()],
        );
        result
    }

    /// Insert code before or after a named symbol. Content is auto-indented to match the target
    /// symbol's indentation level — provide unindented code.
    /// NOT for replacing existing code (use replace_symbol_body or edit_within_symbol).
    #[tool(
        name = "insert_symbol",
        description = "Insert code before or after one named symbol (position=before|after). Pass unindented code; not a replace (replace_symbol_body) or inner edit (edit_within_symbol).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub(crate) async fn insert_symbol_tool(
        &self,
        params: Parameters<edit::InsertSymbolInput>,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        let started = Instant::now();
        let dry_run = params.0.dry_run.unwrap_or(false);
        let output = self.insert_symbol(params).await;
        let status = classify_edit_output(&output, dry_run);
        self.record_tool_completion_with_success(
            "insert_symbol",
            &output,
            started.elapsed(),
            status.outcome_class(),
            !status.is_terminal_failure(),
        );
        statused_edit_tool_result(output, status, Vec::new())
    }

    pub(crate) async fn insert_symbol(
        &self,
        params: Parameters<edit::InsertSymbolInput>,
    ) -> String {
        if let Some(result) = self.proxy_tool_call("insert_symbol", &params.0).await {
            return result;
        }
        let _turn = EDIT_QUEUE.lock().await;
        if let Some(refusal) = self.foreign_project_refusal(params.0.project.as_deref()) {
            return refusal;
        }
        self.note_worktree_misuse_if_active(params.0.working_directory.as_deref());
        let position = params.0.position.as_deref().unwrap_or("after");
        if position != "before" && position != "after" {
            return format!("Error: position must be 'before' or 'after', got '{position}'");
        }
        {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            if guard.capture_shared_file(&params.0.path).is_none() {
                return missing_file_refusal(&guard, &params.0.path);
            }
        }
        let (abs_path, source_authority) = match prepare_exact_path_for_edit(self, &params.0.path) {
            Ok(prepared) => prepared,
            Err(e) => return e,
        };
        let repo_root = match self.capture_repo_root() {
            Some(root) => root,
            None => return "Error: no repository root configured.".to_string(),
        };
        let project_state = self.capture_project_state_dir();
        let project_config_trust_suffix = match project_config_trust_response_suffix(&repo_root) {
            Ok(suffix) => suffix,
            Err(message) => return message,
        };
        let idempotency = match begin_mutation_replay(
            self,
            "insert_symbol",
            &params.0,
            params.0.idempotency_key.as_deref(),
            params.0.dry_run.unwrap_or(false),
        ) {
            Ok(idempotency) => idempotency,
            Err(output) => return output,
        };
        let working_directory = params
            .0
            .working_directory
            .as_deref()
            .map(std::path::Path::new);
        let hook_ctx = edit_hooks::EditContext {
            relative_path: &params.0.path,
            indexed_absolute_path: &abs_path,
            repo_root: &repo_root,
            project_state_dir: project_state.as_ref(),
            working_directory,
        };
        let resolved_target = match edit_hooks::resolve(&hook_ctx) {
            Ok(r) => r,
            Err(e) => {
                return fail_and_return_bound_mutation_replay(&idempotency, format!("Error: {e}"));
            }
        };
        let resolved_path = resolved_target.target_path.clone();
        let file = {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            guard.capture_shared_file(&params.0.path)
        };
        let file = match file {
            Some(f) => f,
            None => {
                return fail_and_return_bound_mutation_replay(
                    &idempotency,
                    format::not_found_file(&params.0.path),
                );
            }
        };
        // Review finding 5 (post-v7.19.0): a rerouted edit must splice into
        // the worktree TARGET's current bytes. The index mirrors the indexed
        // copy (routed writes never touch it), so using index content as the
        // base would silently discard every earlier routed edit to this file.
        let edit_base = match edit::rebase_edit_base_for_reroute(file, &resolved_target) {
            Ok(base) => base,
            Err(e) => return fail_and_return_bound_mutation_replay(&idempotency, e),
        };
        let source_authority = if edit_base.rebased {
            edit_format::EditSourceAuthority::WorktreeTarget
        } else {
            source_authority
        };
        let file = edit_base.file;
        if let Some(warning) = Self::check_edit_capability(
            &file.language,
            crate::parsing::config_extractors::EditCapability::StructuralEditSafe,
            "insert_symbol",
        ) {
            return fail_and_return_bound_mutation_replay(&idempotency, warning);
        }
        let (_, sym) = match edit::resolve_or_error(
            &file,
            &params.0.name,
            params.0.kind.as_deref(),
            params.0.symbol_line,
        ) {
            Ok(s) => s,
            Err(e) => return fail_and_return_bound_mutation_replay(&idempotency, e),
        };
        if let Err(message) = check_if_match(
            &repo_root,
            &params.0.path,
            &file,
            &sym,
            params.0.if_match.as_deref(),
        ) {
            return fail_and_return_bound_mutation_replay(&idempotency, message);
        }
        let evidence_anchor = symbol_anchor(&params.0.path, &sym);
        let source = crate::edit_safety::structural::SourceTree::new(
            &file.content,
            &file.language,
            &params.0.path,
        );
        let line_ending = edit::detect_line_ending(&file.content);
        let member = crate::edit_safety::structural::list_member(&source, &sym);
        if let Err(message) = crate::edit_safety::structural::refuse_list_member(member, &sym) {
            return fail_and_return_bound_mutation_replay(
                &idempotency,
                format!("Error: {message}"),
            );
        }
        let new_content = if position == "before" {
            match edit::build_insert_before(
                &file.content,
                &sym,
                &params.0.content,
                line_ending,
                &file.language,
            ) {
                Ok(content) => content,
                Err(message) => {
                    return fail_and_return_bound_mutation_replay(
                        &idempotency,
                        format!("Error: {message}"),
                    );
                }
            }
        } else {
            edit::build_insert_after(&file.content, &sym, &params.0.content, line_ending)
        };
        let syntax = match crate::edit_safety::structural::syntax_check(
            &source,
            &new_content,
            crate::edit_safety::structural::SyntaxEdit::Text,
        ) {
            crate::edit_safety::structural::SyntaxCheck::Regressed(message) => {
                return fail_and_return_bound_mutation_replay(&idempotency, message);
            }
            verdict => verdict.reply_line(),
        };
        if params.0.dry_run == Some(true) {
            let summary = format!(
                "{}\n{syntax}",
                edit_body::dry_run_insert_summary(
                    position,
                    &params.0.name,
                    &params.0.path,
                    params.0.content.len(),
                )
            );
            return edit_body::render_single_edit_answer(&edit_body::SingleEditAnswer {
                safety: edit_format::EditSafetyMode::StructuralEditSafe,
                authority: source_authority,
                semantics: edit_format::EditWriteSemantics::DryRunNoWrites,
                anchor: &evidence_anchor,
                summary: &summary,
                stale_warnings: "",
                tee: "",
                reroute: "",
                tee_before_reroute: false,
                trust: project_config_trust_suffix.as_deref(),
                impact: None,
            });
        }
        let write_report = match edit::guarded_atomic_write_file_expected(
            &repo_root,
            project_state.as_ref(),
            &resolved_path,
            Some(std::path::Path::new(&params.0.path)),
            &file.content,
            &new_content,
            None,
        ) {
            Ok(edit::GuardedWriteOutcome::Written(report)) => report,
            Ok(edit::GuardedWriteOutcome::Rejected) => {
                let output = write_conflict_message(&params.0.name, &params.0.path);
                fail_mutation_replay(&idempotency, &output);
                return output;
            }
            Err(e) => {
                let output = format!("Error writing {}: {e}", params.0.path);
                fail_mutation_replay(&idempotency, &output);
                return output;
            }
        };
        // Review finding 5 (post-v7.19.0): only a pass-through write updates
        // the index. A routed write leaves the indexed copy untouched, so
        // replacing the index entry with worktree bytes would make the index
        // lie about the indexed root — and the next edit's freshness check
        // would "correct" it back from disk, erasing the routed state it was
        // spliced from.
        if !resolved_target.rerouted {
            edit::reindex_after_write(
                self.index.data_plane(),
                &resolved_path,
                &params.0.path,
                &new_content,
                file.language,
            );
        }
        edit_hooks::after_commit(&hook_ctx, &resolved_path);
        let impact = self.impact_footer_text(&params.0.path);
        let mut out = edit_body::render_single_edit_answer(&edit_body::SingleEditAnswer {
            safety: edit_format::EditSafetyMode::StructuralEditSafe,
            authority: source_authority,
            semantics: edit_format::EditWriteSemantics::AtomicWriteAndReindex,
            anchor: &evidence_anchor,
            summary: &format!(
                "{}\n{syntax}",
                edit_format::format_insert(
                    &params.0.path,
                    &params.0.name,
                    position,
                    params.0.content.len(),
                )
            ),
            stale_warnings: "",
            tee: &edit::format_tee_snapshot_suffix(&write_report),
            reroute: &edit_format::format_reroute_suffix(working_directory, &resolved_target),
            tee_before_reroute: false,
            trust: project_config_trust_suffix.as_deref(),
            impact: impact.as_deref(),
        });
        complete_bound_mutation_replay_with_receipt(
            &idempotency,
            &mut out,
            Some(crate::idempotency::post_image_from_written_bytes(
                &resolved_target.target_path,
                &new_content,
            )),
            &[params.0.working_directory.as_deref()],
        );
        out
    }

    /// Remove a symbol's entire definition and clean up surrounding blank lines.
    /// NOT for replacing a symbol (use replace_symbol_body).
    #[tool(
        name = "delete_symbol",
        description = "Delete a symbol's entire definition and nearby blank lines. Not a body replace (replace_symbol_body) or a scoped find-replace (edit_within_symbol).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub(crate) async fn delete_symbol_tool(
        &self,
        params: Parameters<edit::DeleteSymbolInput>,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        let started = Instant::now();
        let dry_run = params.0.dry_run.unwrap_or(false);
        let output = self.delete_symbol(params).await;
        let status = classify_edit_output(&output, dry_run);
        self.record_tool_completion_with_success(
            "delete_symbol",
            &output,
            started.elapsed(),
            status.outcome_class(),
            !status.is_terminal_failure(),
        );
        statused_edit_tool_result(output, status, Vec::new())
    }

    pub(crate) async fn delete_symbol(
        &self,
        params: Parameters<edit::DeleteSymbolInput>,
    ) -> String {
        if let Some(result) = self.proxy_tool_call("delete_symbol", &params.0).await {
            return result;
        }
        let _turn = EDIT_QUEUE.lock().await;
        if let Some(refusal) = self.foreign_project_refusal(params.0.project.as_deref()) {
            return refusal;
        }
        self.note_worktree_misuse_if_active(params.0.working_directory.as_deref());
        {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            if guard.capture_shared_file(&params.0.path).is_none() {
                return missing_file_refusal(&guard, &params.0.path);
            }
        }
        let (abs_path, source_authority) = match prepare_exact_path_for_edit(self, &params.0.path) {
            Ok(prepared) => prepared,
            Err(e) => return e,
        };
        let repo_root = match self.capture_repo_root() {
            Some(root) => root,
            None => return "Error: no repository root configured.".to_string(),
        };
        let project_state = self.capture_project_state_dir();
        let project_config_trust_suffix = match project_config_trust_response_suffix(&repo_root) {
            Ok(suffix) => suffix,
            Err(message) => return message,
        };
        let idempotency = match begin_mutation_replay(
            self,
            "delete_symbol",
            &params.0,
            params.0.idempotency_key.as_deref(),
            params.0.dry_run.unwrap_or(false),
        ) {
            Ok(idempotency) => idempotency,
            Err(output) => return output,
        };
        let working_directory = params
            .0
            .working_directory
            .as_deref()
            .map(std::path::Path::new);
        let hook_ctx = edit_hooks::EditContext {
            relative_path: &params.0.path,
            indexed_absolute_path: &abs_path,
            repo_root: &repo_root,
            project_state_dir: project_state.as_ref(),
            working_directory,
        };
        let resolved_target = match edit_hooks::resolve(&hook_ctx) {
            Ok(r) => r,
            Err(e) => {
                return fail_and_return_bound_mutation_replay(&idempotency, format!("Error: {e}"));
            }
        };
        let resolved_path = resolved_target.target_path.clone();
        let file = {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            guard.capture_shared_file(&params.0.path)
        };
        let file = match file {
            Some(f) => f,
            None => {
                return fail_and_return_bound_mutation_replay(
                    &idempotency,
                    format::not_found_file(&params.0.path),
                );
            }
        };
        // Review finding 5 (post-v7.19.0): a rerouted edit must splice into
        // the worktree TARGET's current bytes. The index mirrors the indexed
        // copy (routed writes never touch it), so using index content as the
        // base would silently discard every earlier routed edit to this file.
        let edit_base = match edit::rebase_edit_base_for_reroute(file, &resolved_target) {
            Ok(base) => base,
            Err(e) => return fail_and_return_bound_mutation_replay(&idempotency, e),
        };
        let source_authority = if edit_base.rebased {
            edit_format::EditSourceAuthority::WorktreeTarget
        } else {
            source_authority
        };
        let file = edit_base.file;
        if let Some(warning) = Self::check_edit_capability(
            &file.language,
            crate::parsing::config_extractors::EditCapability::StructuralEditSafe,
            "delete_symbol",
        ) {
            return fail_and_return_bound_mutation_replay(&idempotency, warning);
        }
        let (_, sym) = match edit::resolve_or_error(
            &file,
            &params.0.name,
            params.0.kind.as_deref(),
            params.0.symbol_line,
        ) {
            Ok(s) => s,
            Err(e) => return fail_and_return_bound_mutation_replay(&idempotency, e),
        };
        let evidence_anchor = symbol_anchor(&params.0.path, &sym);
        let source = crate::edit_safety::structural::SourceTree::new(
            &file.content,
            &file.language,
            &params.0.path,
        );
        let line_ending = edit::detect_line_ending(&file.content);
        let member = crate::edit_safety::structural::list_member(&source, &sym);
        let new_content = match edit::build_delete(&source, &sym, line_ending, member) {
            Ok(new_content) => new_content,
            Err(error) => {
                return fail_and_return_bound_mutation_replay(
                    &idempotency,
                    format!("Error: {error}"),
                );
            }
        };
        let syntax = match crate::edit_safety::structural::syntax_check(
            &source,
            &new_content,
            crate::edit_safety::structural::SyntaxEdit::Delete(&params.0.name),
        ) {
            crate::edit_safety::structural::SyntaxCheck::Regressed(message) => {
                return fail_and_return_bound_mutation_replay(&idempotency, message);
            }
            verdict => verdict.reply_line(),
        };
        if params.0.dry_run == Some(true) {
            let deleted_bytes = (sym.byte_range.1 - sym.byte_range.0) as usize;
            let summary = format!(
                "{}\n{syntax}",
                edit_body::dry_run_delete_summary(&params.0.name, &params.0.path, deleted_bytes)
            );
            return edit_body::render_single_edit_answer(&edit_body::SingleEditAnswer {
                safety: edit_format::EditSafetyMode::StructuralEditSafe,
                authority: source_authority,
                semantics: edit_format::EditWriteSemantics::DryRunNoWrites,
                anchor: &evidence_anchor,
                summary: &summary,
                stale_warnings: "",
                tee: "",
                reroute: "",
                tee_before_reroute: false,
                trust: project_config_trust_suffix.as_deref(),
                impact: None,
            });
        }
        let deleted_bytes = (sym.byte_range.1 - sym.byte_range.0) as usize;
        let write_report = match edit::guarded_atomic_write_file_expected(
            &repo_root,
            project_state.as_ref(),
            &resolved_path,
            Some(std::path::Path::new(&params.0.path)),
            &file.content,
            &new_content,
            None,
        ) {
            Ok(edit::GuardedWriteOutcome::Written(report)) => report,
            Ok(edit::GuardedWriteOutcome::Rejected) => {
                let output = write_conflict_message(&params.0.name, &params.0.path);
                fail_mutation_replay(&idempotency, &output);
                return output;
            }
            Err(e) => {
                let output = format!("Error writing {}: {e}", params.0.path);
                fail_mutation_replay(&idempotency, &output);
                return output;
            }
        };
        // Review finding 5 (post-v7.19.0): only a pass-through write updates
        // the index. A routed write leaves the indexed copy untouched, so
        // replacing the index entry with worktree bytes would make the index
        // lie about the indexed root — and the next edit's freshness check
        // would "correct" it back from disk, erasing the routed state it was
        // spliced from.
        if !resolved_target.rerouted {
            edit::reindex_after_write(
                self.index.data_plane(),
                &resolved_path,
                &params.0.path,
                &new_content,
                file.language,
            );
        }
        edit_hooks::after_commit(&hook_ctx, &resolved_path);
        let impact = self.impact_footer_text(&params.0.path);
        let mut out = edit_body::render_single_edit_answer(&edit_body::SingleEditAnswer {
            safety: edit_format::EditSafetyMode::StructuralEditSafe,
            authority: source_authority,
            semantics: edit_format::EditWriteSemantics::AtomicWriteAndReindex,
            anchor: &evidence_anchor,
            summary: &format!(
                "{}\n{syntax}",
                edit_format::format_delete(
                    &params.0.path,
                    &params.0.name,
                    &sym.kind.to_string(),
                    deleted_bytes,
                )
            ),
            stale_warnings: "",
            tee: &edit::format_tee_snapshot_suffix(&write_report),
            reroute: &edit_format::format_reroute_suffix(working_directory, &resolved_target),
            tee_before_reroute: false,
            trust: project_config_trust_suffix.as_deref(),
            impact: impact.as_deref(),
        });
        complete_bound_mutation_replay_with_receipt(
            &idempotency,
            &mut out,
            Some(crate::idempotency::post_image_from_written_bytes(
                &resolved_target.target_path,
                &new_content,
            )),
            &[params.0.working_directory.as_deref()],
        );
        out
    }

    /// Find-and-replace scoped to a symbol's byte range — won't affect code outside it. The LLM
    /// never needs to read the symbol body — just provide the old and new text.
    /// NOT for replacing the entire symbol (use replace_symbol_body).
    /// NOT for adding new symbols (use insert_before/after_symbol).
    #[tool(
        name = "edit_within_symbol",
        description = "Find-and-replace inside one symbol's byte range only (replace_all=true for every hit). Not a whole-definition rewrite (replace_symbol_body) or a new symbol (insert_symbol).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub(crate) async fn edit_within_symbol_tool(
        &self,
        params: Parameters<edit::EditWithinSymbolInput>,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        let started = Instant::now();
        let dry_run = params.0.dry_run.unwrap_or(false);
        let output = self.edit_within_symbol(params).await;
        let status = classify_edit_output(&output, dry_run);
        self.record_tool_completion_with_success(
            "edit_within_symbol",
            &output,
            started.elapsed(),
            status.outcome_class(),
            !status.is_terminal_failure(),
        );
        statused_edit_tool_result(output, status, Vec::new())
    }

    pub(crate) async fn edit_within_symbol(
        &self,
        params: Parameters<edit::EditWithinSymbolInput>,
    ) -> String {
        if let Some(result) = self.proxy_tool_call("edit_within_symbol", &params.0).await {
            return result;
        }
        let _turn = EDIT_QUEUE.lock().await;
        if let Some(refusal) = self.foreign_project_refusal(params.0.project.as_deref()) {
            return refusal;
        }
        self.note_worktree_misuse_if_active(params.0.working_directory.as_deref());
        {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            if guard.capture_shared_file(&params.0.path).is_none() {
                return missing_file_refusal(&guard, &params.0.path);
            }
        }
        let (abs_path, source_authority) = match prepare_exact_path_for_edit(self, &params.0.path) {
            Ok(prepared) => prepared,
            Err(e) => return e,
        };
        let repo_root = match self.capture_repo_root() {
            Some(root) => root,
            None => return "Error: no repository root configured.".to_string(),
        };
        let project_state = self.capture_project_state_dir();
        let project_config_trust_suffix = match project_config_trust_response_suffix(&repo_root) {
            Ok(suffix) => suffix,
            Err(message) => return message,
        };
        let idempotency = match begin_mutation_replay(
            self,
            "edit_within_symbol",
            &params.0,
            params.0.idempotency_key.as_deref(),
            params.0.dry_run.unwrap_or(false),
        ) {
            Ok(idempotency) => idempotency,
            Err(output) => return output,
        };
        let working_directory = params
            .0
            .working_directory
            .as_deref()
            .map(std::path::Path::new);
        let hook_ctx = edit_hooks::EditContext {
            relative_path: &params.0.path,
            indexed_absolute_path: &abs_path,
            repo_root: &repo_root,
            project_state_dir: project_state.as_ref(),
            working_directory,
        };
        let resolved_target = match edit_hooks::resolve(&hook_ctx) {
            Ok(r) => r,
            Err(e) => {
                return fail_and_return_bound_mutation_replay(&idempotency, format!("Error: {e}"));
            }
        };
        let resolved_path = resolved_target.target_path.clone();
        let file = {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            guard.capture_shared_file(&params.0.path)
        };
        let file = match file {
            Some(f) => f,
            None => {
                return fail_and_return_bound_mutation_replay(
                    &idempotency,
                    format::not_found_file(&params.0.path),
                );
            }
        };
        // Review finding 5 (post-v7.19.0): a rerouted edit must splice into
        // the worktree TARGET's current bytes. The index mirrors the indexed
        // copy (routed writes never touch it), so using index content as the
        // base would silently discard every earlier routed edit to this file.
        let edit_base = match edit::rebase_edit_base_for_reroute(file, &resolved_target) {
            Ok(base) => base,
            Err(e) => return fail_and_return_bound_mutation_replay(&idempotency, e),
        };
        let source_authority = if edit_base.rebased {
            edit_format::EditSourceAuthority::WorktreeTarget
        } else {
            source_authority
        };
        let file = edit_base.file;
        if let Some(warning) = Self::check_edit_capability(
            &file.language,
            crate::parsing::config_extractors::EditCapability::TextEditSafe,
            "edit_within_symbol",
        ) {
            return fail_and_return_bound_mutation_replay(&idempotency, warning);
        }
        let (_, sym) = match edit::resolve_or_error(
            &file,
            &params.0.name,
            params.0.kind.as_deref(),
            params.0.symbol_line,
        ) {
            Ok(s) => s,
            Err(e) => return fail_and_return_bound_mutation_replay(&idempotency, e),
        };
        if let Err(message) = check_if_match(
            &repo_root,
            &params.0.path,
            &file,
            &sym,
            params.0.if_match.as_deref(),
        ) {
            return fail_and_return_bound_mutation_replay(&idempotency, message);
        }
        let evidence_anchor = symbol_anchor(&params.0.path, &sym);
        let source = crate::edit_safety::structural::SourceTree::new(
            &file.content,
            &file.language,
            &params.0.path,
        );
        let sym_start = sym.effective_start() as usize;
        let sym_end = sym.byte_range.1 as usize;
        let body_str = file
            .content
            .get(sym_start..sym_end)
            .and_then(|body| std::str::from_utf8(body).ok())
            .unwrap_or("");
        let selection = match crate::edit_safety::structural::select_edit_within_body(
            &file.content,
            &sym,
            &params.0.old_text,
            &params.0.new_text,
            params.0.replace_all,
            params.0.occurrence,
            params.0.near_line,
        ) {
            Ok(selection) => selection,
            Err(error) => {
                let output = edit_body::edit_within_refusal(
                    error,
                    body_str,
                    &params.0.old_text,
                    &params.0.name,
                );
                return fail_and_return_bound_mutation_replay(&idempotency, output);
            }
        };
        let new_body = selection.new_body;
        let count = selection.count;
        let untargeted_extra = selection.untargeted_extra;
        let effective_range = (sym.effective_start(), sym.byte_range.1);
        let new_content = edit::apply_splice(&file.content, effective_range, new_body.as_bytes());
        let syntax = match crate::edit_safety::structural::syntax_check(
            &source,
            &new_content,
            crate::edit_safety::structural::SyntaxEdit::Text,
        ) {
            crate::edit_safety::structural::SyntaxCheck::Regressed(message) => {
                return fail_and_return_bound_mutation_replay(&idempotency, message);
            }
            verdict => verdict.reply_line(),
        };
        if params.0.dry_run == Some(true) {
            let summary = format!(
                "{}\n{syntax}",
                edit_body::edit_within_summary(
                    true,
                    &params.0.path,
                    &params.0.name,
                    count,
                    0,
                    0,
                    untargeted_extra,
                )
            );
            return edit_body::render_single_edit_answer(&edit_body::SingleEditAnswer {
                safety: edit_format::EditSafetyMode::TextEditSafe,
                authority: source_authority,
                semantics: edit_format::EditWriteSemantics::DryRunNoWrites,
                anchor: &evidence_anchor,
                summary: &summary,
                stale_warnings: "",
                tee: "",
                reroute: "",
                tee_before_reroute: false,
                trust: project_config_trust_suffix.as_deref(),
                impact: None,
            });
        }
        let old_sym_bytes = sym_end - sym_start;
        let write_report = match edit::guarded_atomic_write_file_expected(
            &repo_root,
            project_state.as_ref(),
            &resolved_path,
            Some(std::path::Path::new(&params.0.path)),
            &file.content,
            &new_content,
            None,
        ) {
            Ok(edit::GuardedWriteOutcome::Written(report)) => report,
            Ok(edit::GuardedWriteOutcome::Rejected) => {
                let output = write_conflict_message(&params.0.name, &params.0.path);
                fail_mutation_replay(&idempotency, &output);
                return output;
            }
            Err(e) => {
                let output = format!("Error writing {}: {e}", params.0.path);
                fail_mutation_replay(&idempotency, &output);
                return output;
            }
        };
        // Review finding 5 (post-v7.19.0): only a pass-through write updates
        // the index. A routed write leaves the indexed copy untouched, so
        // replacing the index entry with worktree bytes would make the index
        // lie about the indexed root — and the next edit's freshness check
        // would "correct" it back from disk, erasing the routed state it was
        // spliced from.
        if !resolved_target.rerouted {
            edit::reindex_after_write(
                self.index.data_plane(),
                &resolved_path,
                &params.0.path,
                &new_content,
                file.language,
            );
        }
        edit_hooks::after_commit(&hook_ctx, &resolved_path);
        let impact = self.impact_footer_text(&params.0.path);
        let mut out = edit_body::render_single_edit_answer(&edit_body::SingleEditAnswer {
            safety: edit_format::EditSafetyMode::TextEditSafe,
            authority: source_authority,
            semantics: edit_format::EditWriteSemantics::AtomicWriteAndReindex,
            anchor: &evidence_anchor,
            summary: &format!(
                "{}\n{syntax}",
                edit_body::edit_within_summary(
                    false,
                    &params.0.path,
                    &params.0.name,
                    count,
                    old_sym_bytes,
                    new_body.len(),
                    untargeted_extra,
                )
            ),
            stale_warnings: "",
            tee: &edit::format_tee_snapshot_suffix(&write_report),
            reroute: &edit_format::format_reroute_suffix(working_directory, &resolved_target),
            tee_before_reroute: false,
            trust: project_config_trust_suffix.as_deref(),
            impact: impact.as_deref(),
        });
        complete_bound_mutation_replay_with_receipt(
            &idempotency,
            &mut out,
            Some(crate::idempotency::post_image_from_written_bytes(
                &resolved_target.target_path,
                &new_content,
            )),
            &[params.0.working_directory.as_deref()],
        );
        out
    }

    // ── Tier 2: Batch edit tools ──────────────────────────────────────────

    /// Apply multiple symbol-addressed edits atomically.
    /// Set dry_run=true for a read-only preview that makes no file changes.
    #[tool(
        name = "batch_edit",
        description = "Apply symbol edits or an ast-grep rewrite across files atomically (all or none write); dry_run=true previews. Not a single-symbol edit (replace_symbol_body / insert_symbol).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub(crate) async fn batch_edit_tool(
        &self,
        params: Parameters<edit::BatchEditInput>,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        let started = Instant::now();
        let dry_run = params.0.dry_run.unwrap_or(false);
        // Structural mode is one operation whatever number of sites it rewrites.
        let operation_count = if params.0.rewrite.is_some() {
            1
        } else {
            params.0.edits.len()
        };
        let output = self.batch_edit(params).await;
        let status = classify_edit_output(&output, dry_run);
        let operation_statuses = match status {
            EditResultStatus::Success | EditResultStatus::DryRunSuccess => {
                success_operation_statuses(operation_count, status)
            }
            _ => failed_batch_operation_statuses(&output, status),
        };
        self.record_tool_completion_with_success(
            "batch_edit",
            &output,
            started.elapsed(),
            status.outcome_class(),
            !status.is_terminal_failure(),
        );
        statused_edit_tool_result(output, status, operation_statuses)
    }

    pub(crate) async fn batch_edit(&self, params: Parameters<edit::BatchEditInput>) -> String {
        // N-6 (TR-06 boundary): the batch path carries NO `if_match`
        // optimistic-concurrency guard. `BatchEditInput` has no `if_match`
        // field and this executor performs no write-time guard re-read, so it
        // has the same TOCTOU window the single-symbol path closes. This is
        // intentionally NOT plumbed here (single-symbol fix lands first); if
        // `if_match` is ever extended to batch, it MUST re-verify at the write
        // like `guarded_atomic_write_file`, never become a silent false-safety
        // control. `guard_batch_reroute_divergence` (edit.rs) is a separate,
        // reroute-only divergence check — not an `if_match` write guard.
        if let Some(result) = self.proxy_tool_call("batch_edit", &params.0).await {
            return result;
        }
        let _turn = EDIT_QUEUE.lock().await;
        if let Some(refusal) = self.foreign_project_refusal(params.0.project.as_deref()) {
            return refusal;
        }
        self.note_worktree_misuse_if_active(params.0.working_directory.as_deref());
        match (&params.0.rewrite, params.0.edits.is_empty()) {
            (Some(rewrite), true) => return self.batch_structural_rewrite(&params.0, rewrite),
            (Some(_), false) => {
                return "Error: pass `edits` or `rewrite`, not both. No files were modified."
                    .to_string();
            }
            (None, true) => {
                return "Error: batch_edit needs `edits` (or a structural `rewrite`). No files were modified."
                    .to_string();
            }
            (None, false) => {}
        }
        let batch_paths: Vec<String> = params.0.edits.iter().map(|e| e.path.clone()).collect();
        {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            if let Some(notice) = batch_paths
                .iter()
                .find_map(|path| crate::protocol::read_gate::unverified_notice(&guard, path))
            {
                return notice;
            }
        }
        let (repo_root, source_authority) = match prepare_batch_paths_for_edit(self, &batch_paths) {
            Ok(prepared) => prepared,
            Err(e) => return e,
        };
        let project_state = self.capture_project_state_dir();
        let project_config_trust_suffix = match project_config_trust_response_suffix(&repo_root) {
            Ok(suffix) => suffix,
            Err(message) => return message,
        };
        let dry_run = params.0.dry_run.unwrap_or(false);
        let idempotency = match begin_mutation_replay(
            self,
            "batch_edit",
            &params.0,
            params.0.idempotency_key.as_deref(),
            dry_run,
        ) {
            Ok(idempotency) => idempotency,
            Err(output) => return output,
        };
        match edit::execute_batch_edit(
            self.index.data_plane(),
            &repo_root,
            project_state.as_ref(),
            &params.0.edits,
            dry_run,
            params
                .0
                .working_directory
                .as_deref()
                .map(std::path::Path::new),
        ) {
            Ok((summaries, written_paths)) => {
                let file_count = params
                    .0
                    .edits
                    .iter()
                    .map(|e| e.path.as_str())
                    .collect::<std::collections::HashSet<_>>()
                    .len();
                let write_semantics = if dry_run {
                    edit_format::EditWriteSemantics::DryRunNoWrites
                } else {
                    edit_format::EditWriteSemantics::TransactionalWriteRollbackAndReindex
                };
                let evidence = format!(
                    "{} edit target(s) across {} file(s)",
                    params.0.edits.len(),
                    file_count
                );
                let impact = params
                    .0
                    .edits
                    .first()
                    .and_then(|primary| self.impact_footer_text(&primary.path));
                let mut result = edit_body::render_batch_edit_answer(&edit_body::BatchEditAnswer {
                    match_type: edit_format::MatchType::Exact,
                    authority: source_authority,
                    semantics: write_semantics,
                    evidence: &evidence,
                    body: &edit_format::format_batch_summary(&summaries, file_count),
                    trust: project_config_trust_suffix.as_deref(),
                    impact: impact.as_deref(),
                });
                complete_mutation_replay(
                    &idempotency,
                    &mut result,
                    &written_paths,
                    std::iter::once(params.0.working_directory.as_deref()).chain(
                        params
                            .0
                            .edits
                            .iter()
                            .map(|edit| edit.working_directory.as_deref()),
                    ),
                );
                result
            }
            Err(e) => {
                fail_mutation_replay(&idempotency, &e);
                e
            }
        }
    }

    /// `batch_edit` structural mode. Like `batch_rename`, the withheld-file
    /// refusal, the disk reconcile and the replay guard run before the plan, so a retried key
    /// replays its stored answer instead of re-planning a converged tree. The
    /// plan is computed once from the index; its files then take the
    /// symbol-addressed batch's path: read gate, freshen and confinement,
    /// staging through the edit hooks, and the shared commit kernel.
    fn batch_structural_rewrite(
        &self,
        input: &edit::BatchEditInput,
        rewrite: &crate::edit_safety::structural_rewrite::StructuralRewrite,
    ) -> String {
        let Some(repo_root) = self.capture_repo_root() else {
            return "Error: no repository root configured.".to_string();
        };
        let project_state = self.capture_project_state_dir();
        let project_config_trust_suffix = match project_config_trust_response_suffix(&repo_root) {
            Ok(suffix) => suffix,
            Err(message) => return message,
        };
        let language = match crate::index_lifecycle::guidance::filters::parse_language_filter(
            rewrite.language.as_deref(),
        ) {
            Ok(language) => language,
            Err(error) => return crate::edit_safety::structural_rewrite::refusal(error),
        };
        {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            if let Err(refusal) = crate::index_lifecycle::guidance::read_context::structural_rewrite_refused_unverified(
                &guard, rewrite, language,
            ) {
                return refusal;
            }
        }
        // The plan reads the index, so sweep the disk first: a file written
        // outside symforge and not yet published would otherwise be skipped.
        let reconciled = prepare_project_wide_rename(self, &repo_root);
        let dry_run = input.dry_run.unwrap_or(false);
        let idempotency = match begin_mutation_replay(
            self,
            "batch_edit",
            input,
            input.idempotency_key.as_deref(),
            dry_run,
        ) {
            Ok(idempotency) => idempotency,
            Err(output) => return output,
        };
        let plan = {
            let guard = self.index.data_plane().read();
            if !matches!(guard.index_state(), IndexState::Ready) {
                return fail_and_return_bound_mutation_replay(
                    &idempotency,
                    "Error: the index stopped being ready before the rewrite was planned; retry. No files were modified."
                        .to_string(),
                );
            }
            let plan = match crate::edit_safety::structural_rewrite::plan_structural_rewrite(
                &guard, rewrite, language,
            ) {
                Ok(plan) => plan,
                Err(refusal) => {
                    return fail_and_return_bound_mutation_replay(&idempotency, refusal);
                }
            };
            if let Some(notice) = plan
                .files
                .iter()
                .find_map(|file| crate::protocol::read_gate::unverified_notice(&guard, &file.path))
            {
                return fail_and_return_bound_mutation_replay(&idempotency, notice);
            }
            plan
        };
        let paths: Vec<String> = plan.files.iter().map(|file| file.path.clone()).collect();
        let source_authority = match prepare_batch_paths_for_edit(self, &paths) {
            Ok((_, edit_format::EditSourceAuthority::CurrentIndex)) => reconciled,
            Ok((_, authority)) => authority,
            Err(e) => return fail_and_return_bound_mutation_replay(&idempotency, e),
        };
        match edit::execute_structural_rewrite(
            self.index.data_plane(),
            &repo_root,
            project_state.as_ref(),
            &plan,
            dry_run,
            input.working_directory.as_deref().map(std::path::Path::new),
        ) {
            Ok((summaries, written_paths)) => {
                let write_semantics = if dry_run {
                    edit_format::EditWriteSemantics::DryRunNoWrites
                } else {
                    edit_format::EditWriteSemantics::TransactionalWriteRollbackAndReindex
                };
                let impact = paths
                    .first()
                    .and_then(|primary| self.impact_footer_text(primary));
                let mut result = edit_body::render_batch_edit_answer(&edit_body::BatchEditAnswer {
                    match_type: edit_format::MatchType::Exact,
                    authority: source_authority,
                    semantics: write_semantics,
                    evidence: &plan.evidence(),
                    body: &edit_format::format_batch_summary(&summaries, plan.files.len()),
                    trust: project_config_trust_suffix.as_deref(),
                    impact: impact.as_deref(),
                });
                complete_mutation_replay(
                    &idempotency,
                    &mut result,
                    &written_paths,
                    std::iter::once(input.working_directory.as_deref()),
                );
                result
            }
            Err(e) => {
                fail_mutation_replay(&idempotency, &e);
                e
            }
        }
    }

    /// Rename a symbol and update all references project-wide.
    /// Set dry_run=true for a read-only preview that makes no file changes.
    #[tool(
        name = "batch_rename",
        description = "Rename a symbol and update confident references project-wide; dry_run=true previews. Uncertain matches stay for review; not a body rewrite (replace_symbol_body).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub(crate) async fn batch_rename_tool(
        &self,
        params: Parameters<edit::BatchRenameInput>,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        let started = Instant::now();
        let dry_run = params.0.dry_run.unwrap_or(false);
        let output = self.batch_rename(params).await;
        let status = classify_edit_output(&output, dry_run);
        self.record_tool_completion_with_success(
            "batch_rename",
            &output,
            started.elapsed(),
            status.outcome_class(),
            !status.is_terminal_failure(),
        );
        statused_edit_tool_result(output, status, Vec::new())
    }

    pub(crate) async fn batch_rename(&self, params: Parameters<edit::BatchRenameInput>) -> String {
        // N-6 (TR-06 boundary): no `if_match` guard on the batch path (same
        // TOCTOU window as batch_edit if extended). See the note on
        // `batch_edit`. Not plumbed here by design.
        if let Some(result) = self.proxy_tool_call("batch_rename", &params.0).await {
            return result;
        }
        let _turn = EDIT_QUEUE.lock().await;
        if let Some(refusal) = self.foreign_project_refusal(params.0.project.as_deref()) {
            return refusal;
        }
        self.note_worktree_misuse_if_active(params.0.working_directory.as_deref());
        let repo_root = match self.capture_repo_root() {
            Some(root) => root,
            None => return "Error: no repository root configured.".to_string(),
        };
        let project_state = self.capture_project_state_dir();
        let project_config_trust_suffix = match project_config_trust_response_suffix(&repo_root) {
            Ok(suffix) => suffix,
            Err(message) => return message,
        };
        {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            if let Some(refusal) = format::project_wide_mutation_refused_unverified(
                "batch_rename",
                guard.withheld_since_restore(),
            ) {
                return refusal;
            }
        }
        let source_authority = prepare_project_wide_rename(self, &repo_root);
        let dry_run = params.0.dry_run.unwrap_or(false);
        let idempotency = match begin_mutation_replay(
            self,
            "batch_rename",
            &params.0,
            params.0.idempotency_key.as_deref(),
            dry_run,
        ) {
            Ok(idempotency) => idempotency,
            Err(output) => return output,
        };
        match edit::execute_batch_rename(
            self.index.data_plane(),
            &repo_root,
            project_state.as_ref(),
            &params.0,
        ) {
            Ok((summary, written_paths)) => {
                let write_semantics = if dry_run {
                    edit_format::EditWriteSemantics::DryRunNoWrites
                } else {
                    edit_format::EditWriteSemantics::TransactionalWriteRollbackAndReindex
                };
                let evidence = format!(
                    "definition `{}` + project-wide constrained references",
                    params.0.path
                );
                let impact = self.impact_footer_text(&params.0.path);
                let mut result = edit_body::render_batch_edit_answer(&edit_body::BatchEditAnswer {
                    match_type: edit_format::MatchType::Constrained,
                    authority: source_authority,
                    semantics: write_semantics,
                    evidence: &evidence,
                    body: &summary,
                    trust: project_config_trust_suffix.as_deref(),
                    impact: impact.as_deref(),
                });
                complete_mutation_replay(
                    &idempotency,
                    &mut result,
                    &written_paths,
                    [params.0.working_directory.as_deref()],
                );
                result
            }
            Err(e) => {
                fail_mutation_replay(&idempotency, &e);
                e
            }
        }
    }

    /// Insert the same code at multiple symbol locations across files.
    #[tool(
        name = "batch_insert",
        description = "Insert the same snippet before or after many symbols (logging, boilerplate); dry_run=true previews. Not a single-location insert (insert_symbol).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub(crate) async fn batch_insert_tool(
        &self,
        params: Parameters<edit::BatchInsertInput>,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        let started = Instant::now();
        let dry_run = params.0.dry_run.unwrap_or(false);
        let operation_count = params.0.targets.len();
        let output = self.batch_insert(params).await;
        let status = classify_edit_output(&output, dry_run);
        let operation_statuses = match status {
            EditResultStatus::Success | EditResultStatus::DryRunSuccess => {
                success_operation_statuses(operation_count, status)
            }
            _ => failed_batch_operation_statuses(&output, status),
        };
        self.record_tool_completion_with_success(
            "batch_insert",
            &output,
            started.elapsed(),
            status.outcome_class(),
            !status.is_terminal_failure(),
        );
        statused_edit_tool_result(output, status, operation_statuses)
    }

    pub(crate) async fn batch_insert(&self, params: Parameters<edit::BatchInsertInput>) -> String {
        // N-6 (TR-06 boundary): no `if_match` guard on the batch path (same
        // TOCTOU window as batch_edit if extended). See the note on
        // `batch_edit`. Not plumbed here by design.
        if let Some(result) = self.proxy_tool_call("batch_insert", &params.0).await {
            return result;
        }
        let _turn = EDIT_QUEUE.lock().await;
        if let Some(refusal) = self.foreign_project_refusal(params.0.project.as_deref()) {
            return refusal;
        }
        self.note_worktree_misuse_if_active(params.0.working_directory.as_deref());
        let batch_paths: Vec<String> = params.0.targets.iter().map(|t| t.path.clone()).collect();
        {
            let guard = self.index.data_plane().read();
            loading_guard!(guard);
            if let Some(notice) = batch_paths
                .iter()
                .find_map(|path| crate::protocol::read_gate::unverified_notice(&guard, path))
            {
                return notice;
            }
        }
        let (repo_root, source_authority) = match prepare_batch_paths_for_edit(self, &batch_paths) {
            Ok(prepared) => prepared,
            Err(e) => return e,
        };
        let project_state = self.capture_project_state_dir();
        let project_config_trust_suffix = match project_config_trust_response_suffix(&repo_root) {
            Ok(suffix) => suffix,
            Err(message) => return message,
        };
        let dry_run = params.0.dry_run.unwrap_or(false);
        let idempotency = match begin_mutation_replay(
            self,
            "batch_insert",
            &params.0,
            params.0.idempotency_key.as_deref(),
            dry_run,
        ) {
            Ok(idempotency) => idempotency,
            Err(output) => return output,
        };
        match edit::execute_batch_insert(
            self.index.data_plane(),
            &repo_root,
            project_state.as_ref(),
            &params.0,
        ) {
            Ok((summaries, written_paths)) => {
                let file_count = params
                    .0
                    .targets
                    .iter()
                    .map(|t| t.path.as_str())
                    .collect::<std::collections::HashSet<_>>()
                    .len();
                let write_semantics = if dry_run {
                    edit_format::EditWriteSemantics::DryRunNoWrites
                } else {
                    edit_format::EditWriteSemantics::TransactionalWriteRollbackAndReindex
                };
                let evidence = format!(
                    "{} target(s) across {} file(s)",
                    params.0.targets.len(),
                    file_count
                );
                let impact = params
                    .0
                    .targets
                    .first()
                    .and_then(|primary| self.impact_footer_text(&primary.path));
                let mut result = edit_body::render_batch_edit_answer(&edit_body::BatchEditAnswer {
                    match_type: edit_format::MatchType::Exact,
                    authority: source_authority,
                    semantics: write_semantics,
                    evidence: &evidence,
                    body: &edit_format::format_batch_summary(&summaries, file_count),
                    trust: project_config_trust_suffix.as_deref(),
                    impact: impact.as_deref(),
                });
                complete_mutation_replay(
                    &idempotency,
                    &mut result,
                    &written_paths,
                    std::iter::once(params.0.working_directory.as_deref()).chain(
                        params
                            .0
                            .targets
                            .iter()
                            .map(|target| target.working_directory.as_deref()),
                    ),
                );
                result
            }
            Err(e) => {
                fail_mutation_replay(&idempotency, &e);
                e
            }
        }
    }
}

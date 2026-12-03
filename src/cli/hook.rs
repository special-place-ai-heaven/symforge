//! Hook binary logic — reads the OS-tagged `.symforge/sidecar.<os>.port`, calls the
//! sidecar over sync HTTP, and outputs a single JSON line to stdout.
//!
//! Design constraints (HOOK-10):
//! - The ONLY thing written to stdout is the final JSON line.
//! - No tokio runtime. No tracing to stdout. No eprintln except for genuine errors.
//! - Sync I/O throughout, bounded per workflow by `network_budget`.
//! - Fail-open: if the sidecar is unreachable for any reason, output empty additionalContext
//!   JSON so Claude Code continues normally.

use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cli::HookSubcommand;
use crate::domain::ControlStateDir;

// hook-adoption.log is written AND read only inside this hook binary (single OS per
// process), so it stays un-tagged. The sidecar port/session files are cross-process
// (written by the sidecar/proxy, read here) and MUST be OS-tagged in lockstep with the
// writer — both sides derive the tag from `crate::paths::os_tagged_runtime_file_name`,
// so a given OS's hook and sidecar always agree. See `sidecar_port_file_rel` below.
const ADOPTION_LOG_FILE: &str = "hook-adoption.log";

fn process_control_state_dir() -> Option<ControlStateDir> {
    crate::paths::process_control_state_placement()
        .directory()
        .cloned()
}

fn sidecar_descriptor_path(control_state_dir: &ControlStateDir) -> PathBuf {
    crate::paths::control_state_path(control_state_dir, "sidecar/sessions")
}
const FOREGROUND_TOOL_BUDGET: Duration = Duration::from_millis(300);

fn network_budget(workflow: HookWorkflow, background: bool) -> Duration {
    match workflow {
        HookWorkflow::PostEditImpact if background => Duration::from_secs(8),
        HookWorkflow::SourceRead | HookWorkflow::SourceSearch if background => {
            Duration::from_secs(1)
        }
        HookWorkflow::PostEditImpact | HookWorkflow::SourceRead | HookWorkflow::SourceSearch => {
            FOREGROUND_TOOL_BUDGET
        }
        HookWorkflow::RepoStart | HookWorkflow::PromptContext => Duration::from_millis(500),
        HookWorkflow::PassThrough => Duration::ZERO,
    }
}

const CONNECT_DEADLINE: Duration = Duration::from_millis(250);

fn time_left(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
}

// ---------------------------------------------------------------------------
// Stdin JSON parsing structs
// ---------------------------------------------------------------------------

/// Deserialized representation of a Claude Code PostToolUse stdin payload.
///
/// The type is `pub` so integration tests can construct an empty payload via
/// `HookInput::default()` for [`run_hook_with_input`]; the fields stay
/// crate-private.
#[derive(serde::Deserialize, Default)]
pub struct HookInput {
    pub(crate) tool_name: Option<String>,
    pub(crate) tool_input: Option<HookToolInput>,
    pub(crate) cwd: Option<String>,
    pub(crate) prompt: Option<String>,
    pub(crate) session_id: Option<String>,
}

/// The `tool_input` field from the Claude Code hook event payload.
#[derive(serde::Deserialize, Default)]
pub(crate) struct HookToolInput {
    /// Absolute path to the file being read/edited/written.
    pub(crate) file_path: Option<String>,
    /// Search pattern for Grep events.
    pub(crate) pattern: Option<String>,
    /// Directory path for Grep events (alternative field name).
    pub(crate) path: Option<String>,
    pub(crate) offset: Option<serde::de::IgnoredAny>,
    pub(crate) limit: Option<serde::de::IgnoredAny>,
}

/// Workflow buckets used to reason about what SymForge should eventually own
/// at hook-decision time.
///
/// PR 1 only introduces the vocabulary and non-behavioral scaffolding so later
/// routing work can target stable concepts instead of raw client tool names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HookWorkflow {
    /// Repo-local source inspection such as reading a code file for orientation.
    SourceRead,
    /// Repo-local source search such as Grep over code intent.
    SourceSearch,
    /// First-contact project orientation at session start.
    RepoStart,
    /// Prompt-time narrowing when a user mentions files, symbols, or paths.
    PromptContext,
    /// Post-edit/write impact analysis on a touched file.
    PostEditImpact,
    /// Everything intentionally left to fail-open or shell-native handling.
    PassThrough,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HookOutcome {
    Routed,
    NoSidecar,
    SidecarError,
    DaemonFallback,
}

impl HookOutcome {
    pub(crate) fn label(self) -> &'static str {
        match self {
            HookOutcome::Routed => "routed",
            HookOutcome::NoSidecar => "no-sidecar",
            HookOutcome::SidecarError => "sidecar-error",
            HookOutcome::DaemonFallback => "daemon-fallback",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "routed" => Some(HookOutcome::Routed),
            "no-sidecar" => Some(HookOutcome::NoSidecar),
            "sidecar-error" => Some(HookOutcome::SidecarError),
            "daemon-fallback" => Some(HookOutcome::DaemonFallback),
            _ => None,
        }
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkflowAdoptionCounts {
    pub routed: usize,
    pub no_sidecar: usize,
    pub sidecar_error: usize,
    pub daemon_fallback: usize,
}

impl WorkflowAdoptionCounts {
    fn record(&mut self, outcome: HookOutcome) {
        match outcome {
            HookOutcome::Routed => self.routed += 1,
            HookOutcome::NoSidecar => self.no_sidecar += 1,
            HookOutcome::SidecarError => self.sidecar_error += 1,
            HookOutcome::DaemonFallback => self.daemon_fallback += 1,
        }
    }

    pub(crate) fn total(&self) -> usize {
        self.routed + self.no_sidecar + self.sidecar_error + self.daemon_fallback
    }

    pub(crate) fn fail_open(&self) -> usize {
        self.no_sidecar + self.sidecar_error
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(crate) struct HookAdoptionSnapshot {
    pub source_read: WorkflowAdoptionCounts,
    pub source_search: WorkflowAdoptionCounts,
    pub repo_start: WorkflowAdoptionCounts,
    pub prompt_context: WorkflowAdoptionCounts,
    pub post_edit_impact: WorkflowAdoptionCounts,
    pub impact_pending: usize,
    pub first_repo_start: Option<HookOutcome>,
    /// Fail-open rows per recorded `reason=`; rows without one count as
    /// `unrecorded`.
    pub fail_open_reasons: std::collections::BTreeMap<String, usize>,
    /// The loader could not resolve which sidecar lifetime is current, so it
    /// counted nothing.
    pub session_unknown: bool,
    /// The session and lifetime the rows were filtered on, when resolved.
    pub scope: Option<String>,
    /// Rows anywhere in the log (both generations, every session and project
    /// sharing the control dir) recorded with no provable sidecar lifetime.
    /// Never attributed to the scoped lifetime; reported with that scope.
    pub unscoped_rows: usize,
}

impl HookAdoptionSnapshot {
    fn counts_mut(&mut self, workflow: HookWorkflow) -> Option<&mut WorkflowAdoptionCounts> {
        match workflow {
            HookWorkflow::SourceRead => Some(&mut self.source_read),
            HookWorkflow::SourceSearch => Some(&mut self.source_search),
            HookWorkflow::RepoStart => Some(&mut self.repo_start),
            HookWorkflow::PromptContext => Some(&mut self.prompt_context),
            HookWorkflow::PostEditImpact => Some(&mut self.post_edit_impact),
            HookWorkflow::PassThrough => None,
        }
    }

    pub(crate) fn total_attempts(&self) -> usize {
        self.source_read.total()
            + self.source_search.total()
            + self.repo_start.total()
            + self.prompt_context.total()
            + self.post_edit_impact.total()
    }

    pub(crate) fn total_routed(&self) -> usize {
        self.source_read.routed
            + self.source_read.daemon_fallback
            + self.source_search.routed
            + self.source_search.daemon_fallback
            + self.repo_start.routed
            + self.repo_start.daemon_fallback
            + self.prompt_context.routed
            + self.prompt_context.daemon_fallback
            + self.post_edit_impact.routed
            + self.post_edit_impact.daemon_fallback
    }

    pub(crate) fn total_fail_open(&self) -> usize {
        self.source_read.fail_open()
            + self.source_search.fail_open()
            + self.repo_start.fail_open()
            + self.prompt_context.fail_open()
            + self.post_edit_impact.fail_open()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.total_attempts() == 0
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Entry point called by main.rs for `symforge hook [subcommand]`.
///
/// When `subcommand` is `None`, reads stdin JSON to determine the tool_name and
/// routes to the correct sidecar endpoint (Phase 6 stdin-routing mode).
///
/// When `subcommand` is `Some`, uses the subcommand directly (backward-compat
/// for manual testing: `symforge hook read`, `symforge hook edit`, etc.).
///
/// Never returns an error — failures produce the fail-open empty JSON.
pub fn run_hook(subcommand: Option<&HookSubcommand>, background: bool) -> anyhow::Result<()> {
    // Always read stdin so we have context for path/query extraction.
    // For explicit subcommands the payload may be empty or absent — that's fine.
    let input = parse_stdin_input();
    if matches!(subcommand, Some(HookSubcommand::SessionStart)) {
        crate::cli::init::refresh_session_guidance(is_hook_verbose());
    }
    run_hook_with_input(input, subcommand, background)
}

/// `run_hook` with the stdin payload supplied by the caller instead of read
/// from the process's stdin.
///
pub fn run_hook_with_input(
    input: HookInput,
    subcommand: Option<&HookSubcommand>,
    background: bool,
) -> anyhow::Result<()> {
    run_hook_with_input_at(input, subcommand, background, process_control_state_dir())
}

/// Run a hook against an explicitly resolved control-state owner.
///
/// This is the seam in-process callers and integration harnesses use when
/// reading the real stdin would block or process-global placement would make
/// isolated state ownership impossible.
#[doc(hidden)]
pub fn run_hook_with_input_at(
    mut input: HookInput,
    subcommand: Option<&HookSubcommand>,
    background: bool,
    control_state_dir: Option<ControlStateDir>,
) -> anyhow::Result<()> {
    if matches!(subcommand, Some(HookSubcommand::PreTool)) {
        return Ok(());
    }
    let verbose = is_hook_verbose();
    let session_folder = std::env::current_dir().unwrap_or_default();
    let hook_session = input.session_id.take();

    // Resolve the effective subcommand: explicit takes priority; otherwise
    // derive from the stdin tool_name.
    let resolved = if let Some(sub) = subcommand {
        Some(sub.clone())
    } else {
        resolve_subcommand_from_input(&input)
    };

    let event_name = resolved
        .as_ref()
        .map(event_name_for)
        .unwrap_or("PostToolUse");
    let workflow = workflow_for_subcommand(resolved.as_ref(), &input);

    // Conservatively fail open for workflows we do not want to semanticize.
    // This keeps docs/config/non-source reads and unknown tool events from
    // producing unrelated sidecar output.
    if workflow == HookWorkflow::PassThrough {
        if verbose {
            eprintln!("[symforge-hook] workflow=PassThrough — emitting fail-open");
        }
        println!("{}", fail_open_json(event_name));
        return Ok(());
    }

    let waited = (workflow == HookWorkflow::RepoStart)
        .then(|| wait_for_starting_server(control_state_dir.as_ref(), &session_folder))
        .flatten();
    let budget = network_budget(workflow, background);
    let started = Instant::now();
    let deadline = started + budget;
    let daemon = DaemonView::new(deadline);
    let origin = RowOrigin {
        workflow,
        hook_session: hook_session.as_deref(),
        waited_ms: waited.map(|waited| waited.as_millis()),
    };

    let file_project = match attributable_file(resolved.as_ref(), &input) {
        Some(file)
            if is_outside_workspace(&file.to_string_lossy(), &session_folder.to_string_lossy()) =>
        {
            match daemon.project_for_file(&file, deadline) {
                Ok(Some(found)) => Some(found),
                Err(DaemonMiss::NotServed) => {
                    if verbose {
                        eprintln!(
                            "[symforge-hook] the daemon gave no usable project list after {} ms — skipping",
                            started.elapsed().as_millis()
                        );
                    }
                    record_hook_outcome_with_detail(
                        origin,
                        HookOutcome::NoSidecar,
                        None,
                        None,
                        Some(HookOutcomeDetail {
                            reason: "daemon_list_unusable",
                            timing: Some(RequestTiming {
                                elapsed_ms: started.elapsed().as_millis(),
                                budget_ms: budget.as_millis(),
                            }),
                            project_root: &session_folder.to_string_lossy(),
                            ..HookOutcomeDetail::default()
                        }),
                    );
                    println!("{}", fail_open_json(event_name));
                    return Ok(());
                }
                Ok(None) | Err(_) => {
                    if verbose {
                        eprintln!(
                            "[symforge-hook] the file is in no project the daemon lists — skipping"
                        );
                    }
                    println!("{}", fail_open_json(event_name));
                    return Ok(());
                }
            }
        }
        Some(file) if in_nested_checkout(&file, &session_folder) => daemon
            .project_for_file(&file, started + budget / 4)
            .ok()
            .flatten(),
        _ => None,
    };
    let mut repo_root = match &file_project {
        Some(found) => {
            if let Some(tool_input) = input.tool_input.as_mut() {
                tool_input.file_path = Some(found.file.to_string_lossy().into_owned());
            }
            found.root.clone()
        }
        None => session_folder.clone(),
    };
    input.cwd = Some(repo_root.to_string_lossy().into_owned());

    // SF-TE-09: nothing worth asking (e.g. a regex Grep) — fail open with no
    // HTTP request and no adoption row; nothing was routed. Decided BEFORE
    // descriptor selection, whose daemon epoch probe is itself an HTTP GET.
    let Some((mut path, mut query)) = endpoint_for(resolved.as_ref(), &input) else {
        if verbose {
            eprintln!("[symforge-hook] no enrichment endpoint for this input — skipping");
        }
        println!("{}", fail_open_json(event_name));
        return Ok(());
    };

    let mut repo_root_text = repo_root.to_string_lossy().into_owned();
    let timing = |request_deadline: Instant| RequestTiming {
        elapsed_ms: started.elapsed().as_millis(),
        budget_ms: request_deadline.duration_since(started).as_millis(),
    };

    let sidecar_endpoint = control_state_dir
        .as_ref()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "process control state unavailable",
            )
        })
        .and_then(|state_dir| read_sidecar_endpoint(state_dir, &repo_root))
        .map(|identity| {
            let lifetime = adoption_lifetime_label(&identity);
            (
                identity.port,
                normalize_session_id(identity.session_id),
                lifetime,
            )
        });
    let session_id = sidecar_endpoint
        .as_ref()
        .ok()
        .and_then(|(_, session_id, _)| session_id.clone());
    // SF-ADOPT-03: a row carries the descriptor's lifetime only when it was
    // recorded against the descriptor's own session; a daemon-fallback
    // session is a different lifetime the descriptor proves nothing about.
    let descriptor_lifetime = sidecar_endpoint
        .as_ref()
        .ok()
        .and_then(|(_, _, lifetime)| lifetime.clone());
    let row_lifetime = |row_session: Option<&str>| {
        (row_session == session_id.as_deref())
            .then_some(descriptor_lifetime.as_deref())
            .flatten()
    };

    // Step 1 — read port file; if missing, try daemon fallback before fail-open.
    let (port, effective_session_id, used_daemon_fallback) = match sidecar_endpoint {
        Ok((p, descriptor_session_id, _)) => {
            if verbose {
                eprintln!("[symforge-hook] read port file: port={p}");
            }
            (p, descriptor_session_id, false)
        }
        Err(e) => {
            let port_file_path = control_state_dir
                .as_ref()
                .map(sidecar_descriptor_path)
                .unwrap_or_default();
            if verbose {
                eprintln!(
                    "[symforge-hook] port file not readable: {e} (searched {})",
                    port_file_path.display()
                );
            }

            // --- Gap 2: Daemon fallback ---
            // Before failing open, check if the SymForge daemon is running and
            // has an active session for this repository.
            if verbose {
                eprintln!("[symforge-hook] attempting daemon fallback...");
            }
            let fallback = match try_daemon_fallback(&daemon, &repo_root, None) {
                Err(DaemonMiss::NoProject) if file_project.is_none() => {
                    let rerouted =
                        daemon
                            .project_enclosing_folder(&repo_root)
                            .and_then(|enclosing| {
                                if let Some(file) = attributable_file(resolved.as_ref(), &input)
                                    && let Ok(file) = dunce::canonicalize(file)
                                    && let Some(tool_input) = input.tool_input.as_mut()
                                {
                                    tool_input.file_path =
                                        Some(file.to_string_lossy().into_owned());
                                }
                                input.cwd = Some(enclosing.root.to_string_lossy().into_owned());
                                let endpoint = endpoint_for(resolved.as_ref(), &input)?;
                                Some((enclosing.root, endpoint))
                            });
                    match rerouted {
                        Some((root, endpoint)) => {
                            if verbose {
                                eprintln!(
                                    "[symforge-hook] the session folder is inside project {} — routing there",
                                    root.display()
                                );
                            }
                            (path, query) = endpoint;
                            repo_root = root;
                            repo_root_text = repo_root.to_string_lossy().into_owned();
                            try_daemon_fallback(&daemon, &repo_root, None)
                        }
                        None => Err(DaemonMiss::NoProject),
                    }
                }
                other => other,
            };
            match fallback {
                Ok(fallback) => {
                    if verbose {
                        eprintln!(
                            "[symforge-hook] daemon fallback succeeded: port={}, session={}",
                            fallback.daemon_port, fallback.session_id
                        );
                    }
                    // Daemon has an active session — use its port and session id.
                    (fallback.daemon_port, Some(fallback.session_id), true)
                }
                Err(DaemonMiss::NoProject) => {
                    if verbose {
                        eprintln!(
                            "[symforge-hook] the daemon lists no project for {} — skipping",
                            repo_root.display()
                        );
                    }
                    println!("{}", fail_open_json(event_name));
                    return Ok(());
                }
                Err(miss) => {
                    if verbose {
                        eprintln!("[symforge-hook] daemon fallback failed — no active session");
                    }
                    // --- Gap 1: Enhanced diagnostics ---
                    emit_no_sidecar_diagnostic(&repo_root, &port_file_path);
                    if miss == DaemonMiss::Unreachable {
                        maybe_emit_sidecar_hint(control_state_dir.as_ref());
                    }
                    if verbose {
                        eprintln!("[symforge-hook] outcome=NoSidecar reason=sidecar_port_missing");
                    }
                    if first_missing_server_row(hook_session.as_deref()) {
                        record_hook_outcome_with_detail(
                            origin,
                            HookOutcome::NoSidecar,
                            session_id.as_deref(),
                            row_lifetime(session_id.as_deref()),
                            Some(HookOutcomeDetail {
                                reason: "sidecar_port_missing",
                                searched_path: Some(&port_file_path.to_string_lossy()),
                                suggestion: Some("start_mcp_session"),
                                project_root: &repo_root_text,
                                ..HookOutcomeDetail::default()
                            }),
                        );
                    }
                    println!("{}", fail_open_json(event_name));
                    return Ok(());
                }
            }
        }
    };
    // A descriptor carrying a session id already targets the daemon proxy.
    // Keep this separate from `used_daemon_fallback`: descriptor routing is a
    // normal route (and records `Routed`), but it must not rediscover and call
    // the same daemon a second time after a 503. Session ids are normalized at
    // descriptor read so this predicate is identical to `proxy_path` routing.
    let initial_endpoint_is_daemon = effective_session_id.is_some();

    // Step 2 — endpoint + query string were resolved above.
    let request_path = proxy_path(path, effective_session_id.as_deref());

    if verbose {
        eprintln!("[symforge-hook] HTTP GET 127.0.0.1:{port}{request_path}?{query}");
    }

    // Dogfood #6 / spec 012 FR-006b (hook half): pin the sidecar request to
    // the caller's repo root. A sidecar whose shared session was retargeted by
    // another agent's `index_folder` answers 409, and the daemon fallback
    // below re-resolves the caller's project BY ROOT. Keep the daemon request
    // pinned too: a session can remain open while its active project changes.
    let Some(query) = append_caller_root(query, &repo_root) else {
        if verbose {
            eprintln!(
                "[symforge-hook] project root is not valid UTF-8 — refusing enrichment authority and failing open"
            );
        }
        record_hook_outcome_with_detail(
            origin,
            HookOutcome::NoSidecar,
            effective_session_id.as_deref(),
            row_lifetime(effective_session_id.as_deref()),
            Some(HookOutcomeDetail {
                reason: "project_root_not_utf8",
                project_root: &repo_root_text,
                ..HookOutcomeDetail::default()
            }),
        );
        println!("{}", fail_open_json(event_name));
        return Ok(());
    };
    let query = append_hook_session(query, hook_session.as_deref());
    // Keep a copy so the stale-sidecar daemon fallback can re-issue the same
    // root-pinned enrichment request — the first HTTP call consumes `query`.
    let fallback_query = query.clone();

    let first_deadline = if initial_endpoint_is_daemon {
        deadline
    } else {
        let now = Instant::now().min(deadline);
        now + deadline.duration_since(now) / 2
    };
    let (body, outcome, outcome_session_id) = match sync_enrichment_http_get(
        port,
        &request_path,
        query,
        first_deadline,
    ) {
        EnrichmentHttpResult::Success(b) => {
            let initial_outcome = if used_daemon_fallback {
                HookOutcome::DaemonFallback
            } else {
                HookOutcome::Routed
            };
            (b, initial_outcome, effective_session_id.clone())
        }
        EnrichmentHttpResult::Pending => {
            let lane = if used_daemon_fallback {
                HookOutcome::DaemonFallback
            } else {
                HookOutcome::Routed
            };
            emit_impact_pending(
                origin,
                event_name,
                lane,
                effective_session_id.as_deref(),
                row_lifetime(effective_session_id.as_deref()),
                HookOutcomeDetail {
                    reason: "impact_pending",
                    endpoint: Some(path),
                    timing: Some(timing(first_deadline)),
                    project_root: &repo_root_text,
                    ..HookOutcomeDetail::default()
                },
                verbose,
            );
            return Ok(());
        }
        initial_failure @ (EnrichmentHttpResult::IndexNotReady
        | EnrichmentHttpResult::RootConflict
        | EnrichmentHttpResult::HttpFailure(_)
        | EnrichmentHttpResult::TimedOut
        | EnrichmentHttpResult::NotSent
        | EnrichmentHttpResult::Unavailable) => {
            let initial_index_not_ready =
                matches!(initial_failure, EnrichmentHttpResult::IndexNotReady);
            let initial_root_conflict =
                matches!(initial_failure, EnrichmentHttpResult::RootConflict);
            let initial_http_status = match initial_failure {
                EnrichmentHttpResult::HttpFailure(status) => Some(status),
                _ => None,
            };
            let initial_timed_out = matches!(initial_failure, EnrichmentHttpResult::TimedOut);
            let initial_not_sent = matches!(initial_failure, EnrichmentHttpResult::NotSent);

            // Before failing open, try routing the SAME enrichment request
            // through the daemon. A local sidecar may still be loading while a
            // separate root-matched daemon session is already queryable.
            //
            // A 503 from a daemon-backed endpoint is authoritative for that
            // root-matched project and must not be retried through the same
            // daemon. A closed session (404/unavailable) or a root conflict can
            // still recover through a different active session, so rediscover
            // while excluding the session that just failed.
            let port_file_path = control_state_dir
                .as_ref()
                .map(sidecar_descriptor_path)
                .unwrap_or_default();

            if verbose {
                if initial_index_not_ready {
                    if initial_endpoint_is_daemon {
                        eprintln!("[symforge-hook] daemon index not ready — failing open");
                    } else {
                        eprintln!(
                            "[symforge-hook] index not ready — attempting daemon fallback before fail-open"
                        );
                    }
                } else if initial_root_conflict {
                    if initial_endpoint_is_daemon {
                        eprintln!(
                            "[symforge-hook] daemon root conflict — attempting alternate daemon session"
                        );
                    } else {
                        eprintln!(
                            "[symforge-hook] sidecar root conflict — attempting daemon fallback before fail-open"
                        );
                    }
                } else if initial_http_status.is_some() {
                    eprintln!(
                        "[symforge-hook] sidecar returned a live HTTP failure — attempting daemon fallback before fail-open"
                    );
                } else if initial_timed_out {
                    eprintln!(
                        "[symforge-hook] {path} got no answer after {} ms",
                        started.elapsed().as_millis()
                    );
                } else if initial_not_sent {
                    eprintln!(
                        "[symforge-hook] {path} was not sent: the budget was spent after {} ms",
                        started.elapsed().as_millis()
                    );
                } else {
                    // Probe only transport failures. A 503 already proves the
                    // sidecar is live and must never produce a restart hint.
                    let liveness = control_state_dir
                        .as_ref()
                        .map(|state_dir| {
                            crate::sidecar::port_file::read_sidecar_status(
                                state_dir,
                                "127.0.0.1",
                                Some(&repo_root),
                            )
                            .liveness
                            .as_str()
                        })
                        .unwrap_or("unavailable");
                    if initial_endpoint_is_daemon {
                        eprintln!(
                            "[symforge-hook] daemon HTTP request failed — liveness={liveness}, attempting alternate daemon session"
                        );
                    } else {
                        eprintln!(
                            "[symforge-hook] HTTP request failed — sidecar liveness={liveness}, \
                             attempting daemon fallback before fail-open"
                        );
                    }
                }
            }

            let daemon_enriched = if initial_endpoint_is_daemon
                && (initial_index_not_ready || initial_timed_out || initial_not_sent)
            {
                Err(DaemonMiss::NotServed)
            } else {
                let excluded_session_id = initial_endpoint_is_daemon
                    .then_some(effective_session_id.as_deref())
                    .flatten();
                try_daemon_fallback(&daemon, &repo_root, excluded_session_id).map(|fallback| {
                    let daemon_request_path = proxy_path(path, Some(&fallback.session_id));
                    if verbose {
                        eprintln!(
                            "[symforge-hook] daemon fallback (stale sidecar): \
                                 port={}, session={}",
                            fallback.daemon_port, fallback.session_id
                        );
                    }
                    (
                        sync_enrichment_http_get(
                            fallback.daemon_port,
                            &daemon_request_path,
                            fallback_query,
                            deadline,
                        ),
                        fallback.session_id,
                    )
                })
            };
            let daemon_unreachable = matches!(daemon_enriched, Err(DaemonMiss::Unreachable));
            let refusal =
                |reason: &'static str, status: Option<u16>, timing: Option<RequestTiming>| {
                    HookOutcomeDetail {
                        reason,
                        endpoint: Some(path),
                        status,
                        timing,
                        project_root: &repo_root_text,
                        ..HookOutcomeDetail::default()
                    }
                };

            match daemon_enriched {
                Ok((EnrichmentHttpResult::Success(b), daemon_session_id)) => {
                    if verbose {
                        eprintln!(
                            "[symforge-hook] daemon fallback succeeded — \
                             sidecar dead/degraded, served enriched result via daemon"
                        );
                    }
                    (b, HookOutcome::DaemonFallback, Some(daemon_session_id))
                }
                Ok((EnrichmentHttpResult::Pending, daemon_session_id)) => {
                    emit_impact_pending(
                        origin,
                        event_name,
                        HookOutcome::DaemonFallback,
                        Some(&daemon_session_id),
                        row_lifetime(Some(&daemon_session_id)),
                        refusal("impact_pending", None, Some(timing(deadline))),
                        verbose,
                    );
                    return Ok(());
                }
                Ok((EnrichmentHttpResult::IndexNotReady, daemon_session_id)) => {
                    emit_live_refusal_fail_open(
                        origin,
                        event_name,
                        Some(&daemon_session_id),
                        row_lifetime(Some(&daemon_session_id)),
                        refusal("index_not_ready", None, None),
                        verbose,
                        &repo_root,
                    );
                    return Ok(());
                }
                Ok((EnrichmentHttpResult::RootConflict, daemon_session_id)) => {
                    emit_live_refusal_fail_open(
                        origin,
                        event_name,
                        Some(&daemon_session_id),
                        row_lifetime(Some(&daemon_session_id)),
                        refusal("root_conflict", None, None),
                        verbose,
                        &repo_root,
                    );
                    return Ok(());
                }
                Ok((EnrichmentHttpResult::HttpFailure(status), daemon_session_id)) => {
                    emit_live_refusal_fail_open(
                        origin,
                        event_name,
                        Some(&daemon_session_id),
                        row_lifetime(Some(&daemon_session_id)),
                        refusal("http_failure", Some(status), None),
                        verbose,
                        &repo_root,
                    );
                    return Ok(());
                }
                Ok((
                    EnrichmentHttpResult::Unavailable
                    | EnrichmentHttpResult::NotSent
                    | EnrichmentHttpResult::TimedOut,
                    _,
                ))
                | Err(_)
                    if initial_index_not_ready =>
                {
                    emit_live_refusal_fail_open(
                        origin,
                        event_name,
                        effective_session_id.as_deref(),
                        row_lifetime(effective_session_id.as_deref()),
                        refusal("index_not_ready", None, None),
                        verbose,
                        &repo_root,
                    );
                    return Ok(());
                }
                Ok((
                    EnrichmentHttpResult::Unavailable
                    | EnrichmentHttpResult::NotSent
                    | EnrichmentHttpResult::TimedOut,
                    _,
                ))
                | Err(_)
                    if initial_root_conflict =>
                {
                    emit_live_refusal_fail_open(
                        origin,
                        event_name,
                        effective_session_id.as_deref(),
                        row_lifetime(effective_session_id.as_deref()),
                        refusal("root_conflict", None, None),
                        verbose,
                        &repo_root,
                    );
                    return Ok(());
                }
                Ok((
                    EnrichmentHttpResult::Unavailable
                    | EnrichmentHttpResult::NotSent
                    | EnrichmentHttpResult::TimedOut,
                    _,
                ))
                | Err(_)
                    if initial_http_status.is_some() =>
                {
                    emit_live_refusal_fail_open(
                        origin,
                        event_name,
                        effective_session_id.as_deref(),
                        row_lifetime(effective_session_id.as_deref()),
                        refusal("http_failure", initial_http_status, None),
                        verbose,
                        &repo_root,
                    );
                    return Ok(());
                }
                Ok((EnrichmentHttpResult::TimedOut, daemon_session_id)) => {
                    emit_live_refusal_fail_open(
                        origin,
                        event_name,
                        Some(&daemon_session_id),
                        row_lifetime(Some(&daemon_session_id)),
                        refusal("timeout", None, Some(timing(deadline))),
                        verbose,
                        &repo_root,
                    );
                    return Ok(());
                }
                Ok((EnrichmentHttpResult::Unavailable | EnrichmentHttpResult::NotSent, _))
                | Err(_)
                    if initial_not_sent =>
                {
                    if verbose {
                        eprintln!(
                            "[symforge-hook] outcome=NoSidecar reason=budget_spent_before_request"
                        );
                    }
                    record_hook_outcome_with_detail(
                        origin,
                        HookOutcome::NoSidecar,
                        effective_session_id.as_deref(),
                        row_lifetime(effective_session_id.as_deref()),
                        Some(HookOutcomeDetail {
                            reason: "budget_spent_before_request",
                            project_root: &repo_root_text,
                            ..HookOutcomeDetail::default()
                        }),
                    );
                    println!("{}", fail_open_json(event_name));
                    return Ok(());
                }
                Ok((EnrichmentHttpResult::Unavailable | EnrichmentHttpResult::NotSent, _))
                | Err(_)
                    if initial_timed_out =>
                {
                    emit_live_refusal_fail_open(
                        origin,
                        event_name,
                        effective_session_id.as_deref(),
                        row_lifetime(effective_session_id.as_deref()),
                        refusal("timeout", None, Some(timing(first_deadline))),
                        verbose,
                        &repo_root,
                    );
                    return Ok(());
                }
                Ok((EnrichmentHttpResult::Unavailable | EnrichmentHttpResult::NotSent, _))
                | Err(_) => {
                    if verbose {
                        eprintln!(
                            "[symforge-hook] daemon fallback unavailable — \
                             outcome=NoSidecar reason=sidecar_port_stale"
                        );
                    }
                    if daemon_unreachable {
                        maybe_emit_sidecar_hint(control_state_dir.as_ref());
                    }
                    record_hook_outcome_with_detail(
                        origin,
                        HookOutcome::NoSidecar,
                        effective_session_id.as_deref(),
                        row_lifetime(effective_session_id.as_deref()),
                        Some(HookOutcomeDetail {
                            reason: "sidecar_port_stale",
                            searched_path: Some(&port_file_path.to_string_lossy()),
                            suggestion: Some("restart_sidecar"),
                            project_root: &repo_root_text,
                            ..HookOutcomeDetail::default()
                        }),
                    );
                    println!("{}", fail_open_json(event_name));
                    return Ok(());
                }
            }
        }
    };

    if verbose {
        eprintln!("[symforge-hook] outcome={}", outcome.label());
    }

    // Step 5/6 — output result JSON.
    record_hook_outcome(
        origin,
        outcome,
        outcome_session_id.as_deref(),
        row_lifetime(outcome_session_id.as_deref()),
    );
    let foreign_project = file_project
        .as_ref()
        .filter(|found| !body.trim().is_empty() && !found.is_folder(&session_folder));
    match foreign_project {
        Some(found) => {
            let context = format!(
                "SymForge project: {} (not this session's folder)\n{body}",
                found.root.display()
            );
            println!("{}", success_json(event_name, &context));
        }
        None => println!("{}", success_json(event_name, &body)),
    }
    Ok(())
}

fn emit_impact_pending(
    origin: RowOrigin<'_>,
    event_name: &str,
    lane: HookOutcome,
    session_id: Option<&str>,
    lifetime: Option<&str>,
    detail: HookOutcomeDetail<'_>,
    verbose: bool,
) {
    if verbose {
        eprintln!(
            "[symforge-hook] outcome={} reason=impact_pending — the edit is not published yet",
            lane.label()
        );
    }
    record_hook_outcome_with_detail(origin, lane, session_id, lifetime, Some(detail));
    println!("{}", fail_open_json(event_name));
}

fn emit_live_refusal_fail_open(
    origin: RowOrigin<'_>,
    event_name: &str,
    session_id: Option<&str>,
    lifetime: Option<&str>,
    detail: HookOutcomeDetail<'_>,
    verbose: bool,
    repo_root: &std::path::Path,
) {
    let reason = detail.reason;
    if verbose {
        eprintln!("[symforge-hook] outcome=SidecarError reason={reason}");
    }
    // SF-ADOPT-02: persist the refusal reason, not just the outcome lane.
    record_hook_outcome_with_detail(
        origin,
        HookOutcome::SidecarError,
        session_id,
        lifetime,
        Some(detail),
    );
    // A session that starts while the index is still loading is told so in
    // one line instead of silently getting no context. Only on an observed
    // index-not-ready answer: nothing else here proves indexing is under way.
    if event_name == "SessionStart" && reason == "index_not_ready" {
        let project = repo_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| repo_root.display().to_string());
        let notice = format!(
            "symforge: {project}: {}.",
            crate::protocol::format::INDEXING_IN_PROGRESS
        );
        println!("{}", success_json(event_name, &notice));
        return;
    }
    println!("{}", fail_open_json(event_name));
}

// ---------------------------------------------------------------------------
// Helpers (pub for unit-testing, not part of the public module API)
// ---------------------------------------------------------------------------

/// Reads all available stdin lines and deserializes them as a Claude Code
/// PostToolUse JSON payload.
///
/// Returns `HookInput::default()` on any parse failure (fail-open).
/// Upper bound on waiting for the hook payload on stdin.
///
/// Claude Code writes the payload and closes the pipe at spawn, so the read
/// normally completes in well under a millisecond. The bound only matters when
/// stdin is held open with no writer (e.g. the hook is invoked interactively,
/// or from an environment that never closes the inherited pipe) — without it
/// the read blocks forever and the hook hangs the session instead of failing
/// open.
const STDIN_READ_TIMEOUT_MS: u64 = 250;

pub(crate) fn parse_stdin_input() -> HookInput {
    // The blocking read happens on a helper thread so the hook can enforce a
    // deadline. On timeout the thread is leaked — it stays parked on the stdin
    // read — which is acceptable because the hook is a one-shot process and
    // exits immediately after responding. In-process callers (tests) must use
    // `run_hook_with_input` and never reach this function.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut stdin_json = String::new();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    stdin_json.push_str(&l);
                    stdin_json.push('\n');
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(stdin_json);
    });
    match rx.recv_timeout(Duration::from_millis(STDIN_READ_TIMEOUT_MS)) {
        Ok(stdin_json) => serde_json::from_str(&stdin_json).unwrap_or_default(),
        // Timeout or disconnected sender: fail open with an empty payload.
        Err(_) => HookInput::default(),
    }
}

/// Converts an absolute path to a relative path by stripping the `cwd` prefix.
///
/// Uses `std::path::Path::strip_prefix` for correct platform-aware stripping,
/// then normalises backslashes to forward slashes for the sidecar query.
/// Returns `absolute` unchanged if it does not start with `cwd`.
pub(crate) fn relative_path(absolute: &str, cwd: &str) -> String {
    let abs = std::path::Path::new(absolute);
    let base = std::path::Path::new(cwd);
    match abs.strip_prefix(base) {
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => absolute.to_string(),
    }
}

/// Maps a `tool_name` string from the stdin JSON to a `HookSubcommand`.
fn resolve_subcommand_from_input(input: &HookInput) -> Option<HookSubcommand> {
    if input.prompt.as_deref().is_some() {
        return Some(HookSubcommand::PromptSubmit);
    }

    match input.tool_name.as_deref() {
        Some("Read") => Some(HookSubcommand::Read),
        Some("Edit") => Some(HookSubcommand::Edit),
        Some("Write") => Some(HookSubcommand::Write),
        Some("Grep") => Some(HookSubcommand::Grep),
        _ => None,
    }
}

/// Returns the `hookEventName` string for a given subcommand.
pub fn event_name_for(subcommand: &HookSubcommand) -> &'static str {
    match subcommand {
        HookSubcommand::SessionStart => "SessionStart",
        HookSubcommand::PromptSubmit => "UserPromptSubmit",
        HookSubcommand::PreTool => "PreToolUse",
        _ => "PostToolUse",
    }
}

/// Classifies the workflow intent behind a resolved hook subcommand.
///
/// PR 1 does not change endpoint routing with this helper yet; it exists so
/// later routing work can move from raw tool-name branching to workflow-aware
/// decisions without redefining the vocabulary.
fn workflow_for_subcommand(subcommand: Option<&HookSubcommand>, input: &HookInput) -> HookWorkflow {
    match subcommand {
        Some(HookSubcommand::Read) if !should_fail_open_read(&extract_file_path(input, "")) => {
            HookWorkflow::SourceRead
        }
        Some(HookSubcommand::Read) => HookWorkflow::PassThrough,
        Some(HookSubcommand::Grep) => HookWorkflow::SourceSearch,
        Some(HookSubcommand::SessionStart) => HookWorkflow::RepoStart,
        Some(HookSubcommand::PromptSubmit) => HookWorkflow::PromptContext,
        Some(HookSubcommand::Edit | HookSubcommand::Write) => HookWorkflow::PostEditImpact,
        Some(HookSubcommand::PreTool) | None => HookWorkflow::PassThrough,
    }
}

/// True when `target` is an absolute path that does not live under the
/// workspace root (`root`, falling back to the hook's current directory).
///
/// SymForge tools resolve paths relative to the indexed project root, so an
/// absolute path outside it (temp dirs, other repos) can never be served and
/// must not produce an efficiency hint. Relative and empty targets are always
/// treated as in-workspace. Cheap by design: string prefix check after
/// normalization, no filesystem access beyond an optional `current_dir`.
fn is_outside_workspace(target: &str, root: &str) -> bool {
    if target.is_empty() || !std::path::Path::new(target).is_absolute() {
        return false;
    }
    let root_norm = if root.is_empty() {
        match std::env::current_dir() {
            Ok(d) => normalize_path_for_match(&d),
            // Fail-open: cannot determine the root, keep existing behavior.
            Err(_) => return false,
        }
    } else {
        normalize_path_for_match(std::path::Path::new(root))
    };
    if root_norm.is_empty() {
        return false;
    }
    let target_norm = normalize_path_for_match(std::path::Path::new(target));
    target_norm != root_norm && !target_norm.starts_with(&format!("{root_norm}/"))
}

fn is_windowed_read(input: &HookInput) -> bool {
    input
        .tool_input
        .as_ref()
        .is_some_and(|ti| ti.offset.is_some() || ti.limit.is_some())
}

/// Returns true when a read should stay conservative and fail open instead of
/// being steered into semantic code-inspection flows.
///
/// This is intentionally broader than `is_non_source_path`: SymForge may index
/// many config files, but exact raw reads of docs/configs are still often the
/// correct user intent.
fn should_fail_open_read(path: &str) -> bool {
    if is_non_source_path(path) {
        return true;
    }

    let p = path.replace('\\', "/").to_lowercase();
    let literal_read_exts = [
        ".md", ".mdx", ".txt", ".json", ".toml", ".yaml", ".yml", ".env",
    ];
    literal_read_exts.iter().any(|ext| p.ends_with(ext))
}

/// Returns true for paths that are clearly outside source-code inspection
/// flows, such as docs directories, binary-ish assets, and other non-code
/// artifacts.
///
/// This helper is intentionally coarser than `should_fail_open_read`: config
/// and doc-like extensions can still stay out of semantic hook routing even if
/// we do not classify them as broad non-source paths here.
fn is_non_source_path(path: &str) -> bool {
    let p = path.replace('\\', "/").to_lowercase();

    // Broadly non-source file extensions. Literal docs/config reads are handled
    // separately by `should_fail_open_read`.
    let non_source_exts = [
        ".txt",
        ".xml",
        ".csv",
        ".lock",
        ".gitignore",
        ".dockerignore",
        ".editorconfig",
        ".prettierrc",
        ".eslintrc",
        ".ini",
        ".cfg",
        ".conf",
        // `.html` / `.css` are indexed languages (SF-DOG-05); never list an
        // extension `LanguageId` parses — the unit test below pins that.
        ".svg",
        ".png",
        ".jpg",
        ".jpeg",
        ".gif",
        ".ico",
    ];
    if non_source_exts.iter().any(|ext| p.ends_with(ext)) {
        return true;
    }

    // Non-source directories
    let non_source_dirs = [
        "/docs/",
        "/doc/",
        "/.github/",
        "/.planning/",
        "/.claude/",
        "/.gemini/",
        "/.codex/",
        "/node_modules/",
        "/.git/",
    ];
    non_source_dirs.iter().any(|dir| p.contains(dir))
}

/// True when a Grep pattern is a bare code identifier worth a symbol lookup.
/// Regexes, globs, and multi-token phrases can never match a symbol name, so
/// forwarding them only produces zero-hit noise in prompt context (dogfood #8).
fn is_plausible_symbol_name(pattern: &str) -> bool {
    let mut chars = pattern.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
/// Maps a resolved subcommand + stdin input to `(path, query_string)`.
///
/// The `input` carries the file path and search pattern extracted from the
/// Claude Code PostToolUse payload. `None` means there is nothing worth
/// asking the sidecar: the caller must fail open without an HTTP request and
/// without recording an adoption row (SF-TE-09 — the old `/health` stand-in
/// injected index-health JSON into context and counted it as routed).
pub(crate) fn endpoint_for(
    subcommand: Option<&HookSubcommand>,
    input: &HookInput,
) -> Option<(&'static str, String)> {
    let cwd = input.cwd.as_deref().unwrap_or("");

    match subcommand {
        Some(HookSubcommand::Read | HookSubcommand::Edit | HookSubcommand::Write)
            if is_outside_workspace(&extract_file_path(input, ""), cwd) =>
        {
            None
        }
        Some(HookSubcommand::Read) if is_windowed_read(input) => None,
        Some(HookSubcommand::Read) => {
            let file = extract_file_path(input, cwd);
            let query = if file.is_empty() {
                String::new()
            } else {
                format!("path={}", url_encode(&file))
            };
            Some(("/outline", query))
        }
        Some(HookSubcommand::Edit) => {
            let file = extract_file_path(input, cwd);
            let query = if file.is_empty() {
                String::new()
            } else {
                format!("path={}", url_encode(&file))
            };
            Some(("/impact", query))
        }
        Some(HookSubcommand::Write) => {
            let file = extract_file_path(input, cwd);
            let query = if file.is_empty() {
                "new_file=true".to_string()
            } else {
                format!("path={}&new_file=true", url_encode(&file))
            };
            Some(("/impact", query))
        }
        Some(HookSubcommand::Grep) => {
            // Use `pattern` field first, then fall back to `path` (directory) field.
            let q = input
                .tool_input
                .as_ref()
                .and_then(|ti| ti.pattern.as_deref().or(ti.path.as_deref()))
                .unwrap_or("");
            // Dogfood #8 (2026-07-06): grep patterns are often regexes or
            // multi-token phrases (`Tip:`, `compact|SYMFORGE_SURFACE`) — not
            // symbol names. Forwarding them buys a guaranteed zero-hit report
            // in prompt context. Only a bare identifier is worth the lookup.
            if q.is_empty() || !is_plausible_symbol_name(q) {
                return None;
            }
            Some(("/symbol-context", format!("name={}", url_encode(q))))
        }
        Some(HookSubcommand::SessionStart) => Some(("/repo-map", String::new())),
        Some(HookSubcommand::PromptSubmit) => {
            let prompt = input.prompt.as_deref().unwrap_or("");
            let query = if prompt.is_empty() {
                String::new()
            } else {
                format!("text={}", url_encode(prompt))
            };
            Some(("/prompt-context", query))
        }
        // PreTool is handled before endpoint_for is called; unknown tool
        // names resolve to PassThrough. Neither has anything to ask.
        Some(HookSubcommand::PreTool) | None => None,
    }
}

/// Append the call's project root (canonicalized) as `caller_root` so
/// the sidecar's root guard can 409 a wrong-project answer (dogfood #6 /
/// spec 012 FR-006b).
fn append_caller_root(query: String, root: &Path) -> Option<String> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    append_caller_root_for_path(query, &root)
}

fn attributable_file(subcommand: Option<&HookSubcommand>, input: &HookInput) -> Option<PathBuf> {
    match subcommand {
        Some(HookSubcommand::Read) if is_windowed_read(input) => None,
        Some(HookSubcommand::Read | HookSubcommand::Edit | HookSubcommand::Write) => {
            Some(PathBuf::from(extract_file_path(input, "")))
        }
        _ => None,
    }
}

fn in_nested_checkout(file: &Path, folder: &Path) -> bool {
    let file = dunce::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let folder = dunce::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    file.starts_with(&folder)
        && file
            .ancestors()
            .skip(1)
            .take_while(|dir| *dir != folder.as_path())
            .any(|dir| dir.join(".git").exists())
}

fn append_hook_session(query: String, hook_session: Option<&str>) -> String {
    match hook_session.filter(|id| is_loggable_hook_session(id)) {
        Some(id) => format!("{query}&hook_session={id}"),
        None => query,
    }
}

fn append_caller_root_for_path(query: String, root: &Path) -> Option<String> {
    let encoded = url_encode(root.to_str()?);
    Some(if query.is_empty() {
        format!("caller_root={encoded}")
    } else {
        format!("{query}&caller_root={encoded}")
    })
}

/// Returns the fail-open JSON: empty `additionalContext`.
pub fn fail_open_json(event_name: &str) -> String {
    format!(r#"{{"hookSpecificOutput":{{"hookEventName":"{event_name}","additionalContext":""}}}}"#)
}

/// Returns the success JSON with `context` as the `additionalContext` value.
///
/// The `context` string is JSON-escaped (backslash + quote safe) so it can be
/// embedded as a JSON string value.
pub fn success_json(event_name: &str, context: &str) -> String {
    let escaped = json_escape(context);
    format!(
        r#"{{"hookSpecificOutput":{{"hookEventName":"{event_name}","additionalContext":"{escaped}"}}}}"#
    )
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Extract and relativize the file path from stdin input.
fn extract_file_path(input: &HookInput, cwd: &str) -> String {
    let abs = input
        .tool_input
        .as_ref()
        .and_then(|ti| ti.file_path.as_deref())
        .unwrap_or("");
    if abs.is_empty() || cwd.is_empty() {
        abs.to_string()
    } else {
        relative_path(abs, cwd)
    }
}

fn read_sidecar_endpoint(
    control_state_dir: &ControlStateDir,
    project_root: &Path,
) -> std::io::Result<crate::sidecar::port_file::SidecarEndpointIdentity> {
    crate::sidecar::port_file::read_sidecar_endpoint_identity(
        control_state_dir,
        "127.0.0.1",
        Some(project_root),
    )
}

/// The sidecar lifetime an adoption row belongs to (SF-ADOPT-03): the daemon
/// boot epoch for daemon-backed descriptors (a restarted daemon re-mints
/// `session-1`, so the session id alone aliases lifetimes), else the
/// descriptor pid. `None` when the descriptor proves neither.
fn adoption_lifetime_label(
    identity: &crate::sidecar::port_file::SidecarEndpointIdentity,
) -> Option<String> {
    match (identity.daemon_started_at, identity.pid) {
        (Some(epoch), _) => Some(format!("daemon:{epoch}")),
        (None, Some(pid)) => Some(format!("pid:{pid}")),
        (None, None) => None,
    }
}

fn normalize_session_id(session_id: Option<String>) -> Option<String> {
    session_id
        .map(|session_id| session_id.trim().to_string())
        .filter(|session_id| !session_id.is_empty())
}

fn proxy_path(base_path: &str, session_id: Option<&str>) -> String {
    match session_id {
        Some(session_id) if !session_id.trim().is_empty() => {
            format!("/v1/sessions/{}/sidecar{}", session_id.trim(), base_path)
        }
        _ => base_path.to_string(),
    }
}

fn tracked_workflow_name(workflow: HookWorkflow) -> Option<&'static str> {
    match workflow {
        HookWorkflow::SourceRead => Some("source-read"),
        HookWorkflow::SourceSearch => Some("source-search"),
        HookWorkflow::RepoStart => Some("repo-start"),
        HookWorkflow::PromptContext => Some("prompt-context"),
        HookWorkflow::PostEditImpact => Some("post-edit-impact"),
        HookWorkflow::PassThrough => None,
    }
}

fn parse_tracked_workflow(raw: &str) -> Option<HookWorkflow> {
    match raw {
        "source-read" => Some(HookWorkflow::SourceRead),
        "source-search" => Some(HookWorkflow::SourceSearch),
        "repo-start" => Some(HookWorkflow::RepoStart),
        "prompt-context" => Some(HookWorkflow::PromptContext),
        "post-edit-impact" => Some(HookWorkflow::PostEditImpact),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct RowOrigin<'a> {
    workflow: HookWorkflow,
    hook_session: Option<&'a str>,
    waited_ms: Option<u128>,
}

fn record_hook_outcome(
    origin: RowOrigin<'_>,
    outcome: HookOutcome,
    session_id: Option<&str>,
    lifetime: Option<&str>,
) {
    record_hook_outcome_with_detail(origin, outcome, session_id, lifetime, None);
}

fn record_hook_outcome_at(
    control_state_dir: &ControlStateDir,
    origin: RowOrigin<'_>,
    outcome: HookOutcome,
    session_id: Option<&str>,
    lifetime: Option<&str>,
    detail: Option<&HookOutcomeDetail<'_>>,
) {
    let Some(workflow_name) = tracked_workflow_name(origin.workflow) else {
        return;
    };
    let stamp = RowStamp {
        at_ms: unix_millis_now(),
        hook_session: origin.hook_session,
        waited_ms: origin.waited_ms,
    };
    let row = adoption_row(
        session_id,
        lifetime,
        workflow_name,
        outcome.label(),
        stamp,
        detail,
    );
    let _ = append_adoption_row(&adoption_log_path(control_state_dir), &row);
}

fn unix_millis_now() -> Option<u128> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|since_epoch| since_epoch.as_millis())
}

// ---------------------------------------------------------------------------
// Daemon fallback (Gap 2)
// ---------------------------------------------------------------------------

/// Result of a successful daemon fallback lookup.
struct DaemonFallbackResult {
    daemon_port: u16,
    session_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonMiss {
    Unreachable,
    NoProject,
    NotServed,
}

struct DaemonListing {
    port: u16,
    projects: Vec<DaemonProjectEntry>,
}

struct DaemonView {
    deadline: Instant,
    listing: std::cell::OnceCell<Result<DaemonListing, DaemonMiss>>,
}

impl DaemonView {
    fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            listing: std::cell::OnceCell::new(),
        }
    }

    fn listing(&self) -> Result<&DaemonListing, DaemonMiss> {
        self.listing_by(self.deadline)
    }

    fn listing_by(&self, deadline: Instant) -> Result<&DaemonListing, DaemonMiss> {
        self.listing
            .get_or_init(|| {
                let port =
                    crate::daemon::read_daemon_port_file().map_err(|_| DaemonMiss::Unreachable)?;
                let projects_json = daemon_get(port, "/v1/projects", deadline)?;
                let projects =
                    serde_json::from_str(&projects_json).map_err(|_| DaemonMiss::NotServed)?;
                Ok(DaemonListing { port, projects })
            })
            .as_ref()
            .map_err(|miss| *miss)
    }

    fn project_for_file(
        &self,
        file: &Path,
        deadline: Instant,
    ) -> Result<Option<FileProject>, DaemonMiss> {
        Ok(listed_project_for_file(
            &self.listing_by(deadline)?.projects,
            file,
        ))
    }

    fn project_enclosing_folder(&self, folder: &Path) -> Option<FileProject> {
        self.project_for_file(folder, self.deadline).ok().flatten()
    }
}

fn daemon_get(port: u16, path: &str, deadline: Instant) -> Result<String, DaemonMiss> {
    match sync_http_response_until(port, path, String::new(), deadline) {
        Ok(response) if (200..=299).contains(&response.status_code) => Ok(response.body),
        Err(HttpError::ConnectFailed) => Err(DaemonMiss::Unreachable),
        _ => Err(DaemonMiss::NotServed),
    }
}

struct FileProject {
    root: PathBuf,
    file: PathBuf,
}

impl FileProject {
    fn is_folder(&self, folder: &Path) -> bool {
        canonical_match_key(&self.root) == canonical_match_key(folder)
    }
}

fn canonical_match_key(path: &Path) -> String {
    normalize_path_for_match(&dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn listed_project_for_file(projects: &[DaemonProjectEntry], file: &Path) -> Option<FileProject> {
    let file = dunce::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let file_key = normalize_path_for_match(&file);
    let (_, project) = projects
        .iter()
        .map(|project| {
            let root_key = normalize_path_text_for_match(&project.canonical_root, cfg!(windows));
            (root_key, project)
        })
        .filter(|(root_key, _)| {
            !root_key.is_empty()
                && file_key
                    .strip_prefix(root_key.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|(root_key, _)| root_key.len())?;
    Some(FileProject {
        root: PathBuf::from(&project.canonical_root),
        file,
    })
}

const SERVER_START_WAIT: Duration = Duration::from_secs(2);

const SERVER_START_POLL: Duration = Duration::from_millis(100);

fn wait_for_starting_server(
    control_state_dir: Option<&ControlStateDir>,
    folder: &Path,
) -> Option<Duration> {
    let state_dir = control_state_dir?;
    let started = Instant::now();
    let until = started + SERVER_START_WAIT;
    let mut slept = false;
    let waited = |slept: bool| slept.then(|| started.elapsed());
    loop {
        if read_sidecar_endpoint(state_dir, folder).is_ok() {
            return waited(slept);
        }
        let Some(left) = time_left(until) else {
            return waited(slept);
        };
        let daemon = DaemonView::new(Instant::now() + left.min(SERVER_START_POLL * 2));
        let root = daemon
            .project_enclosing_folder(folder)
            .map_or_else(|| folder.to_path_buf(), |project| project.root);
        if try_daemon_fallback(&daemon, &root, None).is_ok() {
            return waited(slept);
        }
        std::thread::sleep(SERVER_START_POLL.min(time_left(until).unwrap_or_default()));
        slept = true;
    }
}

fn try_daemon_fallback(
    daemon: &DaemonView,
    repo_root: &Path,
    excluded_session_id: Option<&str>,
) -> Result<DaemonFallbackResult, DaemonMiss> {
    let listing = daemon.listing()?;
    let canon_root = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let matching = listing
        .projects
        .iter()
        .find(|project| daemon_project_matches_native_root(project, &canon_root))
        .ok_or(DaemonMiss::NoProject)?;
    if matching.session_count == 0 {
        return Err(DaemonMiss::NotServed);
    }

    let sessions_path = format!("/v1/projects/{}/sessions", url_encode(&matching.project_id));
    let sessions_json = daemon_get(listing.port, &sessions_path, daemon.deadline)?;
    let sessions: Vec<DaemonSessionEntry> =
        serde_json::from_str(&sessions_json).map_err(|_| DaemonMiss::NotServed)?;

    // A session listed under this project may since have activated another
    // project. Only route through a session whose current active project still
    // matches the root-resolved project, then prefer the most recently seen.
    let session = sessions
        .iter()
        .filter(|session| {
            session.project_id == matching.project_id
                && !session.session_id.trim().is_empty()
                && excluded_session_id.is_none_or(|excluded| session.session_id.trim() != excluded)
        })
        .max_by_key(|session| session.last_seen_at_unix_secs)
        .ok_or(DaemonMiss::NotServed)?;

    Ok(DaemonFallbackResult {
        daemon_port: listing.port,
        session_id: session.session_id.trim().to_string(),
    })
}

/// Minimal deserialization struct for daemon project list entries.
#[derive(serde::Deserialize)]
struct DaemonProjectEntry {
    project_id: String,
    canonical_root: String,
    session_count: usize,
}

fn daemon_project_matches_native_root(project: &DaemonProjectEntry, root: &Path) -> bool {
    let expected_project_id = crate::daemon::project_key(root);
    project.project_id == expected_project_id
        && crate::daemon::project_key(Path::new(&project.canonical_root)) == project.project_id
}

/// Minimal deserialization struct for daemon session list entries.
#[derive(serde::Deserialize)]
struct DaemonSessionEntry {
    session_id: String,
    project_id: String,
    last_seen_at_unix_secs: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct HttpResponse {
    status_code: u16,
    body: String,
}

#[derive(Debug, PartialEq, Eq)]
enum EnrichmentHttpResult {
    Success(String),
    Pending,
    IndexNotReady,
    RootConflict,
    HttpFailure(u16),
    TimedOut,
    NotSent,
    Unavailable,
}

#[derive(Debug, PartialEq, Eq)]
enum HttpError {
    ConnectFailed,
    NotSent,
    DeadlinePassed,
    Malformed,
}

fn normalize_path_text_for_match(path_text: &str, windows: bool) -> String {
    let normalized = crate::daemon::normalized_path_text(path_text, windows);
    let trimmed = normalized.trim_end_matches('/');
    if windows {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_string()
    }
}

/// Normalize a native path for cross-platform comparison: Windows accepts
/// either slash spelling and compares case-insensitively; Unix preserves a
/// literal backslash because it is a valid filename byte.
fn normalize_path_for_match(path: &Path) -> String {
    normalize_path_text_for_match(&path.to_string_lossy(), cfg!(windows))
}

fn transfer_error(error: std::io::Error) -> HttpError {
    match error.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => HttpError::DeadlinePassed,
        _ => HttpError::Malformed,
    }
}

fn sync_http_response_until(
    port: u16,
    path: &str,
    query: String,
    deadline: Instant,
) -> Result<HttpResponse, HttpError> {
    let remaining = time_left(deadline).ok_or(HttpError::NotSent)?;
    let mut stream = TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        remaining.min(CONNECT_DEADLINE),
    )
    .map_err(|_| HttpError::ConnectFailed)?;

    let request_path = if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    };

    // Resolve the daemon auth token the same way the MCP proxy does — env pin
    // first, then the daemon's persisted token file — so the hook authenticates
    // against the now fail-closed daemon even when it has no env pin of its own.
    let auth_header = crate::daemon::resolve_daemon_auth_token()
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "GET {request_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth_header}Connection: close\r\n\r\n"
    );

    let remaining = time_left(deadline).ok_or(HttpError::NotSent)?;
    stream
        .set_write_timeout(Some(remaining))
        .map_err(transfer_error)?;
    stream
        .write_all(request.as_bytes())
        .map_err(transfer_error)?;

    let mut response = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let remaining = time_left(deadline).ok_or(HttpError::DeadlinePassed)?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(transfer_error)?;
        let count = match stream.read(&mut chunk) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(transfer_error(error)),
        };
        response.extend_from_slice(&chunk[..count]);
        if let Some(parsed) =
            parse_http_response(&response, count == 0).map_err(|_| HttpError::Malformed)?
        {
            if Instant::now() > deadline {
                return Err(HttpError::DeadlinePassed);
            }
            return Ok(parsed);
        }
    }
}

fn parse_http_response(response: &[u8], eof: bool) -> anyhow::Result<Option<HttpResponse>> {
    const MAX_HTTP_HEADER_BYTES: usize = 32 * 1024;
    const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
    const MAX_HTTP_WIRE_BODY_BYTES: usize = 16 * 1024 * 1024;

    anyhow::ensure!(
        response.len() <= MAX_HTTP_HEADER_BYTES + MAX_HTTP_WIRE_BODY_BYTES,
        "HTTP response exceeds size limit"
    );
    let Some(header_end) = response.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
        anyhow::ensure!(
            response.len() <= MAX_HTTP_HEADER_BYTES,
            "HTTP headers exceed size limit"
        );
        anyhow::ensure!(!eof, "malformed HTTP response: incomplete headers");
        return Ok(None);
    };
    anyhow::ensure!(
        header_end + 4 <= MAX_HTTP_HEADER_BYTES,
        "HTTP headers exceed size limit"
    );
    let headers = std::str::from_utf8(&response[..header_end])?;
    let status_line = headers
        .lines()
        .next()
        .ok_or_else(|| anyhow::anyhow!("malformed HTTP response: empty headers"))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("malformed HTTP status line"))?
        .parse()
        .map_err(|_| anyhow::anyhow!("non-numeric HTTP status code"))?;

    let mut content_length = None;
    let mut transfer_encoding = None;
    for line in headers.lines().skip(1) {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("malformed HTTP header"))?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let length: usize = value.parse()?;
            anyhow::ensure!(
                content_length.is_none_or(|previous| previous == length),
                "conflicting HTTP content lengths"
            );
            content_length = Some(length);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            anyhow::ensure!(
                transfer_encoding.is_none(),
                "duplicate HTTP transfer encoding"
            );
            transfer_encoding = Some(value);
        }
    }
    anyhow::ensure!(
        content_length.is_none() || transfer_encoding.is_none(),
        "ambiguous HTTP body framing"
    );
    let wire_body = &response[header_end + 4..];
    let body = if let Some(encoding) = transfer_encoding {
        anyhow::ensure!(
            encoding.eq_ignore_ascii_case("chunked"),
            "unsupported HTTP transfer encoding"
        );
        decode_chunked_body(wire_body, MAX_HTTP_BODY_BYTES)?
    } else if let Some(length) = content_length {
        anyhow::ensure!(
            length <= MAX_HTTP_BODY_BYTES,
            "HTTP body exceeds size limit"
        );
        (wire_body.len() >= length).then(|| wire_body[..length].to_vec())
    } else {
        anyhow::ensure!(
            wire_body.len() <= MAX_HTTP_BODY_BYTES,
            "HTTP body exceeds size limit"
        );
        eof.then(|| wire_body.to_vec())
    };
    match body {
        Some(body) => Ok(Some(HttpResponse {
            status_code,
            body: String::from_utf8(body)?,
        })),
        None => {
            anyhow::ensure!(!eof, "malformed HTTP response: incomplete body");
            Ok(None)
        }
    }
}

fn classify_enrichment_response(response: HttpResponse) -> EnrichmentHttpResult {
    match response.status_code {
        202 => EnrichmentHttpResult::Pending,
        200..=299 => EnrichmentHttpResult::Success(response.body),
        409 => EnrichmentHttpResult::RootConflict,
        503 => EnrichmentHttpResult::IndexNotReady,
        status_code => EnrichmentHttpResult::HttpFailure(status_code),
    }
}

/// Make a synchronous enrichment GET to `127.0.0.1:{port}{path}?{query}`.
///
/// Uses a raw `TcpStream` (no HTTP client crate) so there is no async runtime
/// and the startup cost is near zero. A 503 is kept distinct from transport
/// failure so an index-loading refusal is not reported as a dead sidecar.
fn sync_enrichment_http_get(
    port: u16,
    path: &str,
    query: String,
    deadline: Instant,
) -> EnrichmentHttpResult {
    let Some(timeout) = time_left(deadline) else {
        return EnrichmentHttpResult::NotSent;
    };
    let query = with_impact_budget(path, query, timeout);
    match sync_http_response_until(port, path, query, deadline) {
        Ok(response) => classify_enrichment_response(response),
        Err(HttpError::NotSent) => EnrichmentHttpResult::NotSent,
        Err(HttpError::DeadlinePassed) => EnrichmentHttpResult::TimedOut,
        Err(HttpError::ConnectFailed | HttpError::Malformed) => EnrichmentHttpResult::Unavailable,
    }
}

const IMPACT_ANSWER_MARGIN: Duration = Duration::from_millis(25);

fn with_impact_budget(path: &str, query: String, timeout: Duration) -> String {
    if !path.ends_with("/impact") {
        return query;
    }
    let budget = timeout.saturating_sub(IMPACT_ANSWER_MARGIN).as_millis();
    if query.is_empty() {
        format!("budget_ms={budget}")
    } else {
        format!("{query}&budget_ms={budget}")
    }
}

/// Decode a complete chunked body, including its terminating chunk and trailers.
/// An incomplete frame needs more bytes; a malformed frame fails the request.
fn decode_chunked_body(raw: &[u8], max_body_bytes: usize) -> anyhow::Result<Option<Vec<u8>>> {
    let mut body = Vec::new();
    let mut position = 0;
    loop {
        let Some(line_end) = raw[position..]
            .windows(2)
            .position(|bytes| bytes == b"\r\n")
        else {
            return Ok(None);
        };
        let size_line = &raw[position..position + line_end];
        let size_text = std::str::from_utf8(size_line.split(|byte| *byte == b';').next().unwrap())?;
        let size = usize::from_str_radix(size_text.trim(), 16)?;
        position += line_end + 2;
        if size == 0 {
            // An empty trailer is CRLF; named trailers end with an empty line.
            let trailer = &raw[position..];
            if trailer.starts_with(b"\r\n") || trailer.windows(4).any(|bytes| bytes == b"\r\n\r\n")
            {
                return Ok(Some(body));
            }
            return Ok(None);
        }
        anyhow::ensure!(
            size <= max_body_bytes - body.len(),
            "HTTP body exceeds size limit"
        );
        let Some(data_end) = position.checked_add(size) else {
            anyhow::bail!("HTTP chunk size overflow");
        };
        let Some(frame_end) = data_end.checked_add(2) else {
            anyhow::bail!("HTTP chunk size overflow");
        };
        if raw.len() < frame_end {
            return Ok(None);
        }
        anyhow::ensure!(&raw[data_end..frame_end] == b"\r\n", "malformed HTTP chunk");
        body.extend_from_slice(&raw[position..data_end]);
        position = frame_end;
    }
}

// ---------------------------------------------------------------------------
// Enhanced diagnostics (Gap 1)
// ---------------------------------------------------------------------------

/// Structured detail for a fail-open adoption row: why the hook did not route
/// (SF-ADOPT-02), so `health` can break fail-open down by cause.
#[derive(Default)]
struct HookOutcomeDetail<'a> {
    reason: &'a str,
    searched_path: Option<&'a str>,
    suggestion: Option<&'a str>,
    endpoint: Option<&'a str>,
    status: Option<u16>,
    timing: Option<RequestTiming>,
    project_root: &'a str,
}

#[derive(Clone, Copy)]
struct RequestTiming {
    elapsed_ms: u128,
    budget_ms: u128,
}

/// Check whether verbose hook diagnostics are enabled.
///
/// Set `SYMFORGE_HOOK_VERBOSE=1` to enable detailed stderr output from the hook.
fn is_hook_verbose() -> bool {
    std::env::var("SYMFORGE_HOOK_VERBOSE").is_ok_and(|v| v == "1")
}

/// Marker file path for the one-time sidecar hint (HOOK-03).
const HOOK_HINT_MARKER: &str = "hook-hint-shown";

/// Freshness window for the sidecar hint marker file (30 minutes).
const HOOK_HINT_FRESHNESS: Duration = Duration::from_secs(30 * 60);

/// CLI invocation advertised by the sidecar hint to set up MCP integration.
///
/// Must remain a valid `symforge` subcommand (asserted in tests). The earlier
/// `symforge --stdio` form was never a valid flag — clap rejected it with
/// exit 2 — so first-run users following the hint hit an immediate error.
const SIDECAR_HINT_COMMAND: &str = "symforge init";

/// Emit a one-time hint to stderr when the sidecar is not running (HOOK-03).
///
/// Uses a marker file (`.symforge/hook-hint-shown`) to avoid repeating the hint
/// within a 30-minute window. The hint is written to stderr regardless of
/// `SYMFORGE_HOOK_VERBOSE` — it is specifically a user-facing one-time hint.
///
/// All I/O failures are silently ignored to preserve fail-open behavior.
fn maybe_emit_sidecar_hint(control_state_dir: Option<&ControlStateDir>) {
    let Some(control_state_dir) = control_state_dir else {
        return;
    };
    let marker_path = crate::paths::control_state_path(control_state_dir, HOOK_HINT_MARKER);

    // Check if the marker file is fresh (modified within the last 30 minutes).
    if let Ok(metadata) = std::fs::metadata(&marker_path)
        && let Ok(modified) = metadata.modified()
        && let Ok(elapsed) = modified.elapsed()
        && elapsed < HOOK_HINT_FRESHNESS
    {
        // Hint was shown recently — skip.
        return;
    }

    eprintln!(
        "[symforge-hook] No SymForge server answered on 127.0.0.1. Start a session with SymForge configured, or run: {SIDECAR_HINT_COMMAND}"
    );
    eprintln!("[symforge-hook] (shown at most once every 30 minutes)");

    if let Some(parent) = marker_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let shown_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since_epoch| since_epoch.as_secs())
        .unwrap_or_default();
    let _ = std::fs::write(&marker_path, shown_at.to_string());
}

/// Emit a diagnostic message to stderr explaining why the hook is failing open.
///
/// This helps users who run hooks manually understand what's missing and how
/// to fix it. The message is written to stderr so it doesn't interfere with
/// the JSON output on stdout.
///
/// Gated behind `SYMFORGE_HOOK_VERBOSE=1` (HOOK-02).
fn emit_no_sidecar_diagnostic(repo_root: &Path, port_file_path: &Path) {
    if !is_hook_verbose() {
        return;
    }

    let daemon_status = if crate::daemon::read_daemon_port_file().is_ok() {
        "SymForge daemon is running but has no active session for this project."
    } else {
        "SymForge daemon is not running."
    };

    eprintln!(
        "[symforge-hook] sidecar not running. No matching control-state descriptor for {}.",
        repo_root.display()
    );
    eprintln!("[symforge-hook]   Searched: {}", port_file_path.display());
    eprintln!("[symforge-hook]   {daemon_status}");
    eprintln!(
        "[symforge-hook]   To start: run 'symforge' as an MCP server, or start a Claude/Codex session with SymForge configured."
    );
    eprintln!("[symforge-hook]   Hook falling back to pass-through mode.");
}

const MISSING_SERVER_MARKERS: &str = "hook-missing-server";

const MISSING_SERVER_MARKER_TTL: Duration = Duration::from_secs(24 * 60 * 60);

fn first_missing_server_row(hook_session: Option<&str>) -> bool {
    let (Some(state_dir), Some(session)) = (
        process_control_state_dir(),
        hook_session.filter(|id| is_loggable_hook_session(id)),
    ) else {
        return true;
    };
    let markers = crate::paths::control_state_path(&state_dir, MISSING_SERVER_MARKERS);
    let claimed = std::fs::create_dir_all(&markers).and_then(|()| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(markers.join(session))
    });
    match claimed {
        Ok(_) => {
            prune_missing_server_markers(&markers);
            true
        }
        Err(error) => error.kind() != std::io::ErrorKind::AlreadyExists,
    }
}

fn prune_missing_server_markers(markers: &Path) {
    let Ok(entries) = std::fs::read_dir(markers) else {
        return;
    };
    for entry in entries.flatten() {
        let expired = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= MISSING_SERVER_MARKER_TTL);
        if expired {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Record a hook outcome with optional structured detail for the adoption log.
fn record_hook_outcome_with_detail(
    origin: RowOrigin<'_>,
    outcome: HookOutcome,
    session_id: Option<&str>,
    lifetime: Option<&str>,
    detail: Option<HookOutcomeDetail<'_>>,
) {
    let Some(control_state_dir) = process_control_state_dir() else {
        return;
    };
    record_hook_outcome_at(
        &control_state_dir,
        origin,
        outcome,
        session_id,
        lifetime,
        detail.as_ref(),
    );
}

/// Rotate the adoption log at this size so `health` never re-reads an
/// unbounded file. ponytail: one `.1` generation; rows older than that drop.
const ADOPTION_LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;

const MAX_LOGGED_HOOK_SESSION_LEN: usize = 64;

#[derive(Default, Clone, Copy)]
struct RowStamp<'a> {
    at_ms: Option<u128>,
    hook_session: Option<&'a str>,
    waited_ms: Option<u128>,
}

fn is_loggable_hook_session(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_LOGGED_HOOK_SESSION_LEN
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Build one adoption row, newline included.
///
/// Format (tab-separated; columns after the third are `key=value`, so the
/// loader reads them in any order and ignores unknown keys):
///   session \t workflow \t outcome \t lifetime=X [\t ts=unix_ms] [\t hook_session=X]
///   [\t reason=X [\t searched_path=X] [\t suggestion=X] [\t endpoint=X] [\t status=N]
///   [\t elapsed_ms=N \t budget_ms=N] \t project_root=X]
fn adoption_row(
    session_id: Option<&str>,
    lifetime: Option<&str>,
    workflow_name: &str,
    outcome_label: &str,
    stamp: RowStamp<'_>,
    detail: Option<&HookOutcomeDetail<'_>>,
) -> String {
    let session = session_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("-");
    let lifetime = lifetime.unwrap_or("-");
    let mut row = format!("{session}\t{workflow_name}\t{outcome_label}\tlifetime={lifetime}");
    if let Some(at_ms) = stamp.at_ms {
        row.push_str(&format!("\tts={at_ms}"));
    }
    if let Some(hook_session) = stamp.hook_session.filter(|id| is_loggable_hook_session(id)) {
        row.push_str(&format!("\thook_session={hook_session}"));
    }
    if let Some(waited_ms) = stamp.waited_ms {
        row.push_str(&format!("\twaited_ms={waited_ms}"));
    }
    if let Some(d) = detail {
        row.push_str(&format!("\treason={}", d.reason));
        if let Some(path) = d.searched_path {
            row.push_str(&format!("\tsearched_path={path}"));
        }
        if let Some(suggestion) = d.suggestion {
            row.push_str(&format!("\tsuggestion={suggestion}"));
        }
        if let Some(endpoint) = d.endpoint {
            row.push_str(&format!("\tendpoint={endpoint}"));
        }
        if let Some(status) = d.status {
            row.push_str(&format!("\tstatus={status}"));
        }
        if let Some(timing) = d.timing {
            row.push_str(&format!(
                "\telapsed_ms={}\tbudget_ms={}",
                timing.elapsed_ms, timing.budget_ms
            ));
        }
        row.push_str(&format!("\tproject_root={}", d.project_root));
    }
    row.push('\n');
    row
}

/// Append one whole row with a single `write_all` on an append-mode handle,
/// so concurrent hook processes cannot interleave partial rows.
fn append_adoption_row(log_path: &Path, row: &str) -> std::io::Result<()> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    rotate_adoption_log_if_full(log_path);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    file.write_all(row.as_bytes())
}

/// A rotation lock older than this is left by a crashed rotator and broken.
const ADOPTION_LOG_ROTATE_LOCK_STALE: Duration = Duration::from_secs(30);

/// Rotate the log to `.1` once it reaches the cap, with a single winner: the
/// rotator holds an exclusive `create_new` lock file, re-checks the size under
/// it (a rotation that already won leaves a small live file, so a second
/// rename that would replace the fresh `.1` never happens), and losers just
/// append. ponytail: two processes breaking the same stale lock at the same
/// instant can still both rotate; that needs a crash plus exact contention.
fn rotate_adoption_log_if_full(log_path: &Path) {
    let is_full = |path: &Path| {
        std::fs::metadata(path).is_ok_and(|meta| meta.len() >= ADOPTION_LOG_MAX_BYTES)
    };
    if !is_full(log_path) {
        return;
    }
    let lock_path = log_path.with_extension("log.rotate-lock");
    let acquire = || {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
    };
    let lock = match acquire() {
        Ok(lock) => lock,
        Err(_) => {
            let stale = std::fs::metadata(&lock_path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= ADOPTION_LOG_ROTATE_LOCK_STALE);
            if !stale {
                return;
            }
            let _ = std::fs::remove_file(&lock_path);
            match acquire() {
                Ok(lock) => lock,
                Err(_) => return,
            }
        }
    };
    if is_full(log_path) {
        let _ = std::fs::rename(log_path, rotated_adoption_log_path(log_path));
    }
    drop(lock);
    let _ = std::fs::remove_file(&lock_path);
}

/// The single rotated generation of the adoption log (`hook-adoption.log.1`).
fn rotated_adoption_log_path(log_path: &Path) -> PathBuf {
    log_path.with_extension("log.1")
}

#[cfg(test)]
fn append_hook_adoption_event_with_detail(
    log_path: &Path,
    session_id: Option<&str>,
    workflow_name: &str,
    outcome_label: &str,
    detail: Option<HookOutcomeDetail<'_>>,
) -> std::io::Result<()> {
    let row = adoption_row(
        session_id,
        None,
        workflow_name,
        outcome_label,
        RowStamp::default(),
        detail.as_ref(),
    );
    append_adoption_row(log_path, &row)
}

#[cfg(test)]
fn append_hook_adoption_event(
    log_path: &Path,
    session_id: Option<&str>,
    workflow_name: &str,
    outcome_label: &str,
) -> std::io::Result<()> {
    append_adoption_row(
        log_path,
        &adoption_row(
            session_id,
            None,
            workflow_name,
            outcome_label,
            RowStamp::default(),
            None,
        ),
    )
}

fn adoption_log_path(control_state_dir: &ControlStateDir) -> PathBuf {
    crate::paths::control_state_path(control_state_dir, ADOPTION_LOG_FILE)
}

/// Tally adoption rows. `session_filter` and `lifetime_filter` each, when
/// set, keep only rows whose session column / `lifetime=` column equals it;
/// rows written before the lifetime column existed never match a lifetime.
fn load_hook_adoption_snapshot_from_path(
    log_path: &Path,
    session_filter: Option<&str>,
    lifetime_filter: Option<&str>,
) -> std::io::Result<HookAdoptionSnapshot> {
    // Read the rotated generation first (older rows) so a lifetime that
    // straddles the rotation keeps its whole tally and its first repo start.
    let rotated = std::fs::read_to_string(rotated_adoption_log_path(log_path)).unwrap_or_default();
    let live = std::fs::read_to_string(log_path).unwrap_or_default();
    let contents = rotated + &live;

    let mut snapshot = HookAdoptionSnapshot::default();
    for line in contents.lines() {
        let mut parts = line.split('\t');
        let Some(session_id) = parts.next() else {
            continue;
        };
        let Some(workflow_raw) = parts.next() else {
            continue;
        };
        let Some(outcome_raw) = parts.next() else {
            continue;
        };
        let mut lifetime = None;
        let mut reason = None;
        for column in parts {
            if let Some(value) = column.strip_prefix("lifetime=") {
                lifetime = Some(value);
            } else if let Some(value) = column.strip_prefix("reason=") {
                reason = Some(value);
            }
        }

        // Rows explicitly written without a provable lifetime (a daemon
        // fallback through another session, or no descriptor) cannot be
        // attributed to the scoped lifetime. They are counted across the
        // whole log, before any session filter, and reported as such.
        if lifetime_filter.is_some() && lifetime == Some("-") {
            snapshot.unscoped_rows += 1;
            continue;
        }
        if let Some(filter) = session_filter
            && session_id != filter
        {
            continue;
        }
        if let Some(filter) = lifetime_filter
            && lifetime != Some(filter)
        {
            continue;
        }

        let Some(workflow) = parse_tracked_workflow(workflow_raw) else {
            continue;
        };
        let Some(outcome) = HookOutcome::parse(outcome_raw) else {
            continue;
        };

        if workflow == HookWorkflow::RepoStart && snapshot.first_repo_start.is_none() {
            snapshot.first_repo_start = Some(outcome);
        }
        if workflow == HookWorkflow::PostEditImpact && reason == Some("impact_pending") {
            snapshot.impact_pending += 1;
        }
        if let Some(counts) = snapshot.counts_mut(workflow) {
            counts.record(outcome);
            if matches!(outcome, HookOutcome::NoSidecar | HookOutcome::SidecarError) {
                let reason = reason.unwrap_or("unrecorded").to_string();
                *snapshot.fail_open_reasons.entry(reason).or_default() += 1;
            }
        }
    }

    Ok(snapshot)
}

pub(crate) fn load_hook_adoption_snapshot(repo_root: Option<&Path>) -> HookAdoptionSnapshot {
    let Some(control_state_dir) = process_control_state_dir() else {
        return HookAdoptionSnapshot::default();
    };
    load_hook_adoption_snapshot_at(&control_state_dir, repo_root)
}

fn load_hook_adoption_snapshot_at(
    control_state_dir: &ControlStateDir,
    repo_root: Option<&Path>,
) -> HookAdoptionSnapshot {
    // SF-ADOPT-03: count only the resolved sidecar lifetime. Without a
    // descriptor that proves one, report the session as unknown instead of
    // tallying every row in the log.
    let identity = crate::sidecar::port_file::read_sidecar_endpoint_identity(
        control_state_dir,
        "127.0.0.1",
        repo_root,
    )
    .ok();
    let Some((session, lifetime)) = identity.and_then(|identity| {
        let lifetime = adoption_lifetime_label(&identity)?;
        let session = normalize_session_id(identity.session_id).unwrap_or_else(|| "-".to_string());
        Some((session, lifetime))
    }) else {
        return HookAdoptionSnapshot {
            session_unknown: true,
            ..HookAdoptionSnapshot::default()
        };
    };
    let mut snapshot = load_hook_adoption_snapshot_from_path(
        &adoption_log_path(control_state_dir),
        Some(&session),
        Some(&lifetime),
    )
    .unwrap_or_default();
    snapshot.scope = Some(format!("session {session}, {lifetime}"));
    snapshot
}

/// Minimal percent-encoding for query parameter values.
///
/// Only encodes characters that are unsafe in a query string: space, `&`, `=`, `+`,
/// `%`, and non-ASCII bytes.  This is sufficient for file paths and symbol names.
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(b as char)
            }
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Minimal JSON string escape — handles backslash, double-quote, and common
/// control characters.  Sufficient for embedding sidecar response bodies.
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use once_cell::sync::Lazy;
    use serde_json::Value;
    use std::sync::Mutex;
    use tempfile::TempDir;

    static HOOK_VERBOSE_ENV_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

    #[test]
    fn daemon_fallback_path_identity_treats_backslash_as_a_separator_only_on_windows() {
        let literal = r"/work/a\b";
        let nested = "/work/a/b";
        assert_ne!(
            normalize_path_text_for_match(literal, false),
            normalize_path_text_for_match(nested, false)
        );
        assert_eq!(
            normalize_path_text_for_match(literal, true),
            normalize_path_text_for_match(nested, true)
        );
    }

    #[cfg(unix)]
    #[test]
    fn daemon_fallback_path_matching_preserves_literal_backslash_components_on_unix() {
        let root = TempDir::new().expect("create hook path identity fixture");
        let literal = root.path().join(r"a\b");
        let nested = root.path().join("a").join("b");
        std::fs::create_dir_all(&literal).expect("create literal-backslash root");
        std::fs::create_dir_all(&nested).expect("create nested root");

        assert_ne!(
            normalize_path_for_match(&literal),
            normalize_path_for_match(&nested),
            "daemon fallback must not route a nested Unix root to a literal-backslash project"
        );
    }

    #[cfg(unix)]
    #[test]
    fn hook_authority_refuses_non_utf8_lossy_root_collisions() {
        use std::os::unix::ffi::OsStringExt;

        let native = PathBuf::from(std::ffi::OsString::from_vec(vec![b'a', 0xff, b'b']));
        let lossy = PathBuf::from("a\u{fffd}b");
        assert_eq!(native.to_string_lossy(), lossy.to_string_lossy());

        let foreign = DaemonProjectEntry {
            project_id: crate::daemon::project_key(&lossy),
            canonical_root: lossy.to_str().expect("UTF-8 root").to_string(),
            session_count: 1,
        };
        assert!(!daemon_project_matches_native_root(&foreign, &native));
        assert!(append_caller_root_for_path(String::new(), &native).is_none());
    }

    // --- fail_open_json ---

    #[test]
    fn test_fail_open_json_is_valid() {
        let json = fail_open_json("PostToolUse");
        let v: Value = serde_json::from_str(&json).expect("fail_open_json must produce valid JSON");

        let output = &v["hookSpecificOutput"];
        assert_eq!(output["hookEventName"], "PostToolUse");
        assert_eq!(output["additionalContext"], "");
    }

    #[test]
    fn test_fail_open_json_session_start_event_name() {
        let json = fail_open_json("SessionStart");
        let v: Value = serde_json::from_str(&json).expect("must be valid JSON");
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
    }

    // --- success_json ---

    #[test]
    fn test_success_json_is_valid() {
        let json = success_json("PostToolUse", "hello world");
        let v: Value = serde_json::from_str(&json).expect("success_json must produce valid JSON");

        let output = &v["hookSpecificOutput"];
        assert_eq!(output["hookEventName"], "PostToolUse");
        assert_eq!(output["additionalContext"], "hello world");
    }

    #[test]
    fn test_success_json_escapes_special_chars() {
        let context = r#"{"key":"value"}"#;
        let json = success_json("PostToolUse", context);
        // The outer JSON must parse correctly.
        let v: Value = serde_json::from_str(&json)
            .expect("success_json with embedded quotes must be valid JSON");
        // The additionalContext value is the escaped string, not a nested object.
        let ctx = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("additionalContext must be a string");
        assert_eq!(ctx, context);
    }

    #[test]
    fn enrichment_response_keeps_live_refusals_distinct_from_transport_failure() {
        assert_eq!(
            classify_enrichment_response(HttpResponse {
                status_code: 503,
                body: "partial index data must not be injected".to_string(),
            }),
            EnrichmentHttpResult::IndexNotReady
        );
        assert_eq!(
            classify_enrichment_response(HttpResponse {
                status_code: 409,
                body: String::new(),
            }),
            EnrichmentHttpResult::RootConflict
        );
        assert_eq!(
            classify_enrichment_response(HttpResponse {
                status_code: 500,
                body: String::new(),
            }),
            EnrichmentHttpResult::HttpFailure(500)
        );
        assert_eq!(
            classify_enrichment_response(HttpResponse {
                status_code: 404,
                body: String::new(),
            }),
            EnrichmentHttpResult::HttpFailure(404)
        );
        assert_eq!(
            classify_enrichment_response(HttpResponse {
                status_code: 200,
                body: "trusted context".to_string(),
            }),
            EnrichmentHttpResult::Success("trusted context".to_string())
        );
    }

    #[test]
    fn a_pending_impact_answer_is_not_context() {
        assert_eq!(
            classify_enrichment_response(HttpResponse {
                status_code: 202,
                body: "must not be injected".to_string(),
            }),
            EnrichmentHttpResult::Pending
        );
    }

    #[test]
    fn impact_requests_carry_the_time_left_minus_the_answer_margin() {
        let left = Duration::from_millis(300);
        assert_eq!(
            with_impact_budget(
                "/v1/sessions/s/sidecar/impact",
                "path=a.rs".to_string(),
                left
            ),
            "path=a.rs&budget_ms=275"
        );
        assert_eq!(
            with_impact_budget("/impact", String::new(), Duration::from_millis(10)),
            "budget_ms=0"
        );
        assert_eq!(
            with_impact_budget("/outline", "path=a.rs".to_string(), left),
            "path=a.rs"
        );
    }

    fn fixture_http_response(
        response: Vec<u8>,
        hold_open: bool,
    ) -> Result<HttpResponse, HttpError> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept hook request");
            stream
                .set_read_timeout(Some(Duration::from_millis(200)))
                .expect("fixture request timeout");
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let count = stream.read(&mut chunk).expect("read hook request");
                assert!(count > 0, "complete hook request");
                request.extend_from_slice(&chunk[..count]);
            }
            stream.write_all(&response).expect("write fixture response");
            stream.flush().expect("flush complete response");
            if hold_open {
                std::thread::sleep(Duration::from_millis(200));
            } else {
                stream
                    .shutdown(std::net::Shutdown::Write)
                    .expect("finish fixture response");
                // Keep the read half alive until the hook consumes the FIN.
                let _ = stream.read(&mut chunk);
            }
        });
        let result = sync_http_response_until(
            port,
            "/v1/context",
            String::new(),
            Instant::now() + Duration::from_millis(50),
        );
        server.join().expect("fixture server");
        result
    }

    #[test]
    fn framed_http_response_completes_before_connection_close() {
        let response = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n";
        let result = fixture_http_response(response.to_vec(), true).expect("complete 503 frame");
        assert_eq!(
            classify_enrichment_response(result),
            EnrichmentHttpResult::IndexNotReady
        );
    }

    #[test]
    fn framed_http_body_preserves_crlf_blank_lines_and_utf8() {
        let body = "first\r\n\r\nživa\nlast";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
            body.len()
        );
        let result = fixture_http_response(response.into_bytes(), true).expect("complete body");
        assert_eq!(result.body, body);
    }

    #[test]
    fn framed_chunked_http_response_completes_before_connection_close() {
        let response =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let result = fixture_http_response(response.to_vec(), true).expect("complete chunks");
        assert_eq!(result.body, "hello");
    }

    #[test]
    fn incomplete_framed_http_response_is_rejected() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhi";
        assert!(fixture_http_response(response.to_vec(), false).is_err());
        let response = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhi";
        assert!(fixture_http_response(response.to_vec(), false).is_err());
    }

    #[test]
    fn eof_delimited_http_response_preserves_body() {
        let response = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nhello\r\nworld";
        let result = fixture_http_response(response.to_vec(), false).expect("EOF body");
        assert_eq!(result.body, "hello\r\nworld");
    }

    #[test]
    fn unframed_open_http_response_respects_deadline() {
        let response = b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\n\r\npartial";
        assert!(fixture_http_response(response.to_vec(), true).is_err());
    }

    #[test]
    fn a_request_with_no_time_left_is_not_sent_rather_than_timed_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let deadline = Instant::now();

        assert_eq!(
            sync_enrichment_http_get(port, "/outline", String::new(), deadline),
            EnrichmentHttpResult::NotSent
        );
        assert_eq!(
            sync_http_response_until(port, "/outline", String::new(), deadline),
            Err(HttpError::NotSent)
        );
        assert!(
            listener.accept().is_err(),
            "a request with no time left never connects"
        );
    }

    // --- parse_stdin_input ---

    #[test]
    fn test_parse_stdin_returns_default_on_empty() {
        // We cannot pipe into stdin in a unit test, but we can verify that
        // parsing an empty string returns Default (no panics).
        let result: HookInput = serde_json::from_str("").unwrap_or_default();
        assert!(result.tool_name.is_none());
        assert!(result.tool_input.is_none());
        assert!(result.cwd.is_none());
    }

    #[test]
    fn test_parse_stdin_deserializes_read_payload() {
        let json =
            r#"{"tool_name":"Read","tool_input":{"file_path":"/abs/src/foo.rs"},"cwd":"/abs"}"#;
        let result: HookInput = serde_json::from_str(json).unwrap_or_default();
        assert_eq!(result.tool_name.as_deref(), Some("Read"));
        assert_eq!(
            result
                .tool_input
                .as_ref()
                .and_then(|ti| ti.file_path.as_deref()),
            Some("/abs/src/foo.rs")
        );
        assert_eq!(result.cwd.as_deref(), Some("/abs"));
    }

    #[test]
    fn test_parse_stdin_deserializes_grep_payload() {
        let json = r#"{"tool_name":"Grep","tool_input":{"pattern":"TODO","path":"/abs/src"},"cwd":"/abs"}"#;
        let result: HookInput = serde_json::from_str(json).unwrap_or_default();
        assert_eq!(result.tool_name.as_deref(), Some("Grep"));
        let ti = result.tool_input.as_ref().unwrap();
        assert_eq!(ti.pattern.as_deref(), Some("TODO"));
        assert_eq!(ti.path.as_deref(), Some("/abs/src"));
    }

    #[test]
    fn test_parse_stdin_returns_default_on_invalid_json() {
        let result: HookInput = serde_json::from_str("not valid json").unwrap_or_default();
        assert!(result.tool_name.is_none());
    }

    // --- relative_path ---

    #[test]
    fn test_relative_path_strips_unix_cwd_prefix() {
        let rel = relative_path("/home/user/project/src/foo.rs", "/home/user/project");
        assert_eq!(rel, "src/foo.rs");
    }

    #[test]
    fn test_relative_path_strips_windows_cwd_prefix() {
        // Test that strip_prefix works for Windows-style paths.
        // Path::strip_prefix is platform-aware, but we test the string normalization.
        // On Windows the actual separator is backslash; strip_prefix handles it.
        // We simulate by using a path that has a clear prefix relationship.
        let rel = relative_path("C:/Users/dev/project/src/foo.rs", "C:/Users/dev/project");
        // After strip_prefix the result should use forward slashes.
        assert!(
            rel.contains("src/foo.rs") || rel == "C:/Users/dev/project/src/foo.rs",
            "got: {rel}"
        );
    }

    #[test]
    fn test_relative_path_unchanged_when_no_prefix_match() {
        let rel = relative_path("/unrelated/path.rs", "/home/user/project");
        assert_eq!(rel, "/unrelated/path.rs");
    }

    #[test]
    #[cfg(windows)]
    fn test_relative_path_normalizes_backslashes() {
        // Simulate a Windows-style result from strip_prefix.
        // Since we're on MSYS/Windows the path may use backslashes.
        let rel = relative_path(
            "C:\\Users\\dev\\project\\src\\foo.rs",
            "C:\\Users\\dev\\project",
        );
        // Must not contain backslashes in result.
        assert!(
            !rel.contains('\\'),
            "backslashes must be normalized to forward slashes; got: {rel}"
        );
    }

    // --- endpoint_for (stdin-routing) ---

    #[test]
    fn test_endpoint_for_read_stdin_routes_to_outline() {
        let input = make_input("Read", Some("/abs/src/foo.rs"), None, "/abs");
        let (path, query) =
            endpoint_for(Some(&HookSubcommand::Read), &input).expect("routed endpoint");
        assert_eq!(path, "/outline");
        assert!(
            query.contains("src/foo.rs"),
            "query must include relative path; got: {query}"
        );
    }

    #[test]
    fn test_endpoint_for_edit_stdin_routes_to_impact() {
        let input = make_input("Edit", Some("/abs/src/bar.rs"), None, "/abs");
        let (path, query) =
            endpoint_for(Some(&HookSubcommand::Edit), &input).expect("routed endpoint");
        assert_eq!(path, "/impact");
        assert!(
            query.contains("src/bar.rs"),
            "query must include relative path; got: {query}"
        );
    }

    #[test]
    fn test_endpoint_for_write_routes_to_impact_with_new_file() {
        let input = make_input("Write", Some("/abs/src/new.rs"), None, "/abs");
        let (path, query) =
            endpoint_for(Some(&HookSubcommand::Write), &input).expect("routed endpoint");
        assert_eq!(path, "/impact");
        assert!(
            query.contains("new_file=true"),
            "Write must set new_file=true; got: {query}"
        );
        assert!(
            query.contains("src/new.rs"),
            "Write must include file path; got: {query}"
        );
    }

    #[test]
    fn network_budget_matches_each_tracked_workflow() {
        use HookWorkflow::{PostEditImpact, PromptContext, RepoStart, SourceRead, SourceSearch};
        let ms = Duration::from_millis;
        let cases = [
            (PostEditImpact, true, ms(8000)),
            (SourceRead, true, ms(1000)),
            (SourceSearch, true, ms(1000)),
            (PostEditImpact, false, ms(300)),
            (SourceRead, false, ms(300)),
            (SourceSearch, false, ms(300)),
            (RepoStart, false, ms(500)),
            (RepoStart, true, ms(500)),
            (PromptContext, false, ms(500)),
            (PromptContext, true, ms(500)),
        ];
        for (workflow, background, expected) in cases {
            assert_eq!(
                network_budget(workflow, background),
                expected,
                "{workflow:?} background={background}"
            );
        }
    }

    #[test]
    fn http_failures_keep_refused_and_unanswered_apart() {
        let closed_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            listener.local_addr().expect("address").port()
        };
        assert_eq!(
            sync_http_response_until(
                closed_port,
                "/outline",
                String::new(),
                Instant::now() + Duration::from_secs(1)
            ),
            Err(HttpError::ConnectFailed)
        );
        assert_eq!(
            sync_http_response_until(
                closed_port,
                "/outline",
                String::new(),
                Instant::now() + CONNECT_DEADLINE / 4
            ),
            Err(HttpError::ConnectFailed),
            "a port that never accepted is unreachable even when the budget ends before the refusal"
        );

        let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("bind silent");
        let silent_port = silent.local_addr().expect("silent address").port();
        let started = Instant::now();
        assert_eq!(
            sync_http_response_until(
                silent_port,
                "/outline",
                String::new(),
                started + Duration::from_millis(300)
            ),
            Err(HttpError::DeadlinePassed)
        );
        assert!(started.elapsed() >= Duration::from_millis(300));
        drop(silent);
    }

    #[test]
    fn test_endpoint_for_file_tools_skip_absolute_paths_outside_the_workspace() {
        let repo = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let cwd = repo.path().to_string_lossy().into_owned();
        let outside = elsewhere.path().join("lib.rs");
        let inside = repo.path().join("src").join("lib.rs");
        for (tool, subcommand) in [
            ("Read", HookSubcommand::Read),
            ("Edit", HookSubcommand::Edit),
            ("Write", HookSubcommand::Write),
        ] {
            let input = make_input(tool, Some(&outside.to_string_lossy()), None, &cwd);
            assert_eq!(
                endpoint_for(Some(&subcommand), &input),
                None,
                "{tool} of a file outside the workspace has nothing to ask"
            );
            let input = make_input(tool, Some(&inside.to_string_lossy()), None, &cwd);
            let (_, query) = endpoint_for(Some(&subcommand), &input).expect("in-workspace route");
            assert!(
                query.contains("path=src/lib.rs"),
                "{tool} inside the workspace keeps its relative route: {query}"
            );
        }
    }

    #[test]
    fn test_endpoint_for_grep_stdin_routes_to_symbol_context() {
        let json = r#"{"tool_name":"Grep","tool_input":{"pattern":"TODO","path":"/abs/src"},"cwd":"/abs"}"#;
        let input: HookInput = serde_json::from_str(json).unwrap_or_default();
        let (path, query) =
            endpoint_for(Some(&HookSubcommand::Grep), &input).expect("routed endpoint");
        assert_eq!(path, "/symbol-context");
        assert!(
            query.contains("TODO"),
            "Grep query must include pattern; got: {query}"
        );
    }

    #[test]
    fn test_endpoint_for_grep_regex_pattern_fails_open() {
        // Dogfood #8: regex / multi-token grep patterns are not symbol names —
        // forwarding them guarantees a zero-hit report in prompt context.
        for pattern in [
            "compact|SYMFORGE_SURFACE",
            "Tip:",
            "fn .*_handler",
            "two words",
            "foo.bar",
            "^anchor",
        ] {
            let json = format!(
                r#"{{"tool_name":"Grep","tool_input":{{"pattern":"{pattern}"}},"cwd":"/abs"}}"#
            );
            let input: HookInput = serde_json::from_str(&json).unwrap_or_default();
            assert_eq!(
                endpoint_for(Some(&HookSubcommand::Grep), &input),
                None,
                "pattern {pattern:?} must skip enrichment, not route to /health"
            );
        }
        // Bare identifiers still get the lookup.
        for pattern in ["classify_admission", "TODO", "_private", "Vec2d"] {
            let json = format!(
                r#"{{"tool_name":"Grep","tool_input":{{"pattern":"{pattern}"}},"cwd":"/abs"}}"#
            );
            let input: HookInput = serde_json::from_str(&json).unwrap_or_default();
            let (path, _) =
                endpoint_for(Some(&HookSubcommand::Grep), &input).expect("routed endpoint");
            assert_eq!(
                path, "/symbol-context",
                "pattern {pattern:?} is a plausible symbol"
            );
        }
    }

    #[test]
    fn test_endpoint_for_session_start_routes_to_repo_map() {
        let input = HookInput::default();
        let (path, query) =
            endpoint_for(Some(&HookSubcommand::SessionStart), &input).expect("routed endpoint");
        assert_eq!(path, "/repo-map");
        assert!(query.is_empty(), "repo-map has no query params");
    }

    #[test]
    fn test_endpoint_for_prompt_submit_routes_to_prompt_context() {
        let input = HookInput {
            prompt: Some("please inspect src/foo.rs".to_string()),
            ..HookInput::default()
        };
        let (path, query) =
            endpoint_for(Some(&HookSubcommand::PromptSubmit), &input).expect("routed endpoint");
        assert_eq!(path, "/prompt-context");
        assert!(
            query.contains("please%20inspect%20src/foo.rs"),
            "prompt query must be URL-encoded; got: {query}"
        );
    }

    #[test]
    fn test_proxy_path_uses_daemon_session_namespace_when_present() {
        let path = proxy_path("/repo-map", Some("session-42"));
        assert_eq!(path, "/v1/sessions/session-42/sidecar/repo-map");
    }

    #[test]
    fn test_proxy_path_returns_base_path_without_session() {
        let path = proxy_path("/repo-map", None);
        assert_eq!(path, "/repo-map");
    }

    #[test]
    fn test_endpoint_for_unknown_tool_returns_fail_open() {
        // None subcommand with unknown/missing tool_name → fail-open /health endpoint
        let input = HookInput {
            tool_name: Some("UnknownTool".to_string()),
            ..Default::default()
        };
        // Unknown tool → explicit skip; no /health request is made.
        assert_eq!(endpoint_for(None, &input), None);
    }

    // --- event_name_for ---

    #[test]
    fn test_event_name_for_session_start() {
        assert_eq!(
            event_name_for(&HookSubcommand::SessionStart),
            "SessionStart"
        );
    }

    #[test]
    fn test_event_name_for_prompt_submit() {
        assert_eq!(
            event_name_for(&HookSubcommand::PromptSubmit),
            "UserPromptSubmit"
        );
    }

    #[test]
    fn test_event_name_for_post_tool_use_variants() {
        for sub in [
            HookSubcommand::Read,
            HookSubcommand::Edit,
            HookSubcommand::Write,
            HookSubcommand::Grep,
        ] {
            assert_eq!(
                event_name_for(&sub),
                "PostToolUse",
                "Read/Edit/Write/Grep must produce PostToolUse event name"
            );
        }
    }

    // --- explicit subcommand routing remains available ---

    #[test]
    fn test_hook_subcommand_to_endpoint_read_backward_compat() {
        let input = HookInput::default();
        let (path, _query) =
            endpoint_for(Some(&HookSubcommand::Read), &input).expect("routed endpoint");
        assert_eq!(path, "/outline");
    }

    #[test]
    fn test_hook_subcommand_to_endpoint_edit_backward_compat() {
        let input = HookInput::default();
        let (path, _query) =
            endpoint_for(Some(&HookSubcommand::Edit), &input).expect("routed endpoint");
        assert_eq!(path, "/impact");
    }

    #[test]
    fn test_hook_subcommand_to_endpoint_grep_backward_compat() {
        // Empty pattern skips enrichment (dogfood #8, SF-TE-09): with nothing
        // to look up, /symbol-context could only produce a zero-hit report.
        let input = HookInput::default();
        assert_eq!(endpoint_for(Some(&HookSubcommand::Grep), &input), None);
    }

    #[test]
    fn test_hook_subcommand_to_endpoint_session_start_backward_compat() {
        let input = HookInput::default();
        let (path, query) =
            endpoint_for(Some(&HookSubcommand::SessionStart), &input).expect("routed endpoint");
        assert_eq!(path, "/repo-map");
        assert!(query.is_empty(), "repo-map has no query params");
    }

    #[test]
    fn test_hook_subcommand_to_endpoint_prompt_submit_backward_compat() {
        let input = HookInput {
            prompt: Some("review MinioService".to_string()),
            ..HookInput::default()
        };
        let (path, query) =
            endpoint_for(Some(&HookSubcommand::PromptSubmit), &input).expect("routed endpoint");
        assert_eq!(path, "/prompt-context");
        assert!(query.contains("review%20MinioService"));
    }

    // --- resolve_subcommand_from_input ---

    #[test]
    fn test_resolve_subcommand_read() {
        let input = HookInput {
            tool_name: Some("Read".to_string()),
            ..Default::default()
        };
        assert!(matches!(
            resolve_subcommand_from_input(&input),
            Some(HookSubcommand::Read)
        ));
    }

    #[test]
    fn test_resolve_subcommand_write() {
        let input = HookInput {
            tool_name: Some("Write".to_string()),
            ..Default::default()
        };
        assert!(matches!(
            resolve_subcommand_from_input(&input),
            Some(HookSubcommand::Write)
        ));
    }

    #[test]
    fn test_resolve_subcommand_unknown_returns_none() {
        let input = HookInput {
            tool_name: Some("Bash".to_string()),
            ..Default::default()
        };
        assert!(resolve_subcommand_from_input(&input).is_none());
    }

    // --- helpers ---

    fn read_input(
        file_path: &str,
        cwd: &str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> HookInput {
        serde_json::from_value(serde_json::json!({
            "tool_name": "Read",
            "cwd": cwd,
            "tool_input": { "file_path": file_path, "offset": offset, "limit": limit },
        }))
        .unwrap()
    }

    #[test]
    fn test_endpoint_for_windowed_read_asks_nothing() {
        let input = read_input("/abs/src/foo.rs", "/abs", Some(40), Some(70));
        assert_eq!(endpoint_for(Some(&HookSubcommand::Read), &input), None);
        let input = read_input("/abs/src/foo.rs", "/abs", None, Some(70));
        assert_eq!(endpoint_for(Some(&HookSubcommand::Read), &input), None);
    }

    #[test]
    fn test_workflow_for_subcommand_leaves_non_source_read_as_passthrough() {
        let input = make_input("Read", Some("/repo/docs/guide.md"), None, "/repo");
        assert_eq!(
            workflow_for_subcommand(Some(&HookSubcommand::Read), &input),
            HookWorkflow::PassThrough
        );
    }

    #[test]
    fn test_workflow_for_subcommand_leaves_config_read_as_passthrough() {
        let input = make_input("Read", Some("/repo/Cargo.toml"), None, "/repo");
        assert_eq!(
            workflow_for_subcommand(Some(&HookSubcommand::Read), &input),
            HookWorkflow::PassThrough
        );
    }

    #[test]
    fn test_workflow_for_subcommand_classifies_repo_start() {
        let input = HookInput::default();
        assert_eq!(
            workflow_for_subcommand(Some(&HookSubcommand::SessionStart), &input),
            HookWorkflow::RepoStart
        );
    }

    #[test]
    fn test_workflow_for_subcommand_classifies_prompt_context() {
        let input = HookInput {
            prompt: Some("read src/lib.rs".to_string()),
            ..HookInput::default()
        };
        assert_eq!(
            workflow_for_subcommand(Some(&HookSubcommand::PromptSubmit), &input),
            HookWorkflow::PromptContext
        );
    }

    #[test]
    fn test_is_non_source_path_allows_config_files() {
        // These are not treated as broad non-source paths; literal-read routing
        // is decided separately by `should_fail_open_read`.
        assert!(!is_non_source_path("package.json"));
        assert!(!is_non_source_path("Cargo.toml"));
        assert!(!is_non_source_path("README.md"));
        assert!(!is_non_source_path(".env"));
        assert!(!is_non_source_path("config.yaml"));
        assert!(!is_non_source_path("docker-compose.yml"));
    }

    #[test]
    fn test_is_non_source_path_still_skips_non_config() {
        assert!(is_non_source_path("data.csv"));
        assert!(is_non_source_path("notes.txt"));
        assert!(is_non_source_path("icon.png"));
        assert!(is_non_source_path("Cargo.lock"));
    }

    #[test]
    fn test_is_non_source_path_allows_source_files() {
        assert!(!is_non_source_path("src/main.rs"));
        assert!(!is_non_source_path("tests/test_foo.py"));
        assert!(!is_non_source_path("lib/parser.js"));
    }

    #[test]
    fn test_is_non_source_path_never_skips_an_indexed_language() {
        // SF-DOG-05: an extension the index parses must reach the hook. `Text` is
        // the plaintext knowledge catch-all (`.txt`, `.ini`, `.xml`, ...), whose
        // reads are literal by design, so it is the one family excluded here.
        for language in crate::domain::LanguageId::ALL {
            if language == crate::domain::LanguageId::Text {
                continue;
            }
            for ext in language.extensions() {
                let path = format!("src/file.{ext}");
                assert!(
                    !is_non_source_path(&path),
                    "{language:?} extension .{ext} is indexed but classified non-source"
                );
            }
        }
    }

    #[test]
    fn test_load_hook_adoption_snapshot_filters_to_current_session() {
        let tmp = TempDir::new().unwrap();
        let control_state = ControlStateDir::new(tmp.path().join(".symforge"));
        let log_path = adoption_log_path(&control_state);

        crate::sidecar::port_file::write_session_descriptor(
            &control_state,
            41_321,
            Some("session-a"),
            Some(tmp.path()),
            None,
        )
        .unwrap();
        let lifetime = format!("pid:{}", std::process::id());
        let row = |session, workflow, outcome| {
            append_adoption_row(
                &log_path,
                &adoption_row(
                    Some(session),
                    Some(&lifetime),
                    workflow,
                    outcome,
                    RowStamp::default(),
                    None,
                ),
            )
            .unwrap()
        };
        row("session-a", "source-read", "routed");
        row("session-a", "repo-start", "no-sidecar");
        row("session-b", "source-search", "routed");

        let snapshot = load_hook_adoption_snapshot_at(&control_state, Some(tmp.path()));
        assert_eq!(snapshot.source_read.routed, 1);
        assert_eq!(snapshot.source_search.routed, 0);
        assert_eq!(snapshot.repo_start.no_sidecar, 1);
        assert_eq!(snapshot.first_repo_start, Some(HookOutcome::NoSidecar));
    }

    #[test]
    fn test_load_hook_adoption_snapshot_tracks_sidecar_errors_and_totals() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-adoption.log");

        append_hook_adoption_event(
            &log_path,
            Some("session-z"),
            "prompt-context",
            "sidecar-error",
        )
        .unwrap();
        append_hook_adoption_event(&log_path, Some("session-z"), "post-edit-impact", "routed")
            .unwrap();
        append_hook_adoption_event(&log_path, Some("session-z"), "source-read", "no-sidecar")
            .unwrap();

        let snapshot =
            load_hook_adoption_snapshot_from_path(&log_path, Some("session-z"), None).unwrap();
        assert_eq!(snapshot.prompt_context.sidecar_error, 1);
        assert_eq!(snapshot.post_edit_impact.routed, 1);
        assert_eq!(snapshot.source_read.no_sidecar, 1);
        assert_eq!(snapshot.total_routed(), 1);
        assert_eq!(snapshot.total_fail_open(), 2);
        assert_eq!(snapshot.total_attempts(), 3);
    }

    #[test]
    fn test_adoption_loader_counts_post_edit_answers_given_before_publication() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-adoption.log");
        std::fs::write(
            &log_path,
            "s\tpost-edit-impact\trouted\treason=impact_pending\n\
             s\tpost-edit-impact\tdaemon-fallback\treason=impact_pending\n\
             s\tpost-edit-impact\trouted\n",
        )
        .unwrap();
        let snapshot = load_hook_adoption_snapshot_from_path(&log_path, Some("s"), None).unwrap();
        assert_eq!(snapshot.post_edit_impact.routed, 2);
        assert_eq!(snapshot.post_edit_impact.daemon_fallback, 1);
        assert_eq!(snapshot.impact_pending, 2);
        assert!(snapshot.fail_open_reasons.is_empty());
    }

    #[test]
    fn test_adoption_loader_parses_extra_columns_and_tallies_reasons() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-adoption.log");
        std::fs::write(
            &log_path,
            "s\tsource-read\tsidecar-error\tlifetime=pid:7\tfuture=1\treason=index_not_ready\tproject_root=/r\n\
             s\tsource-read\tno-sidecar\n\
             s\tsource-read\trouted\tlifetime=pid:7\tunknown_key=x\n",
        )
        .unwrap();
        let snapshot = load_hook_adoption_snapshot_from_path(&log_path, Some("s"), None).unwrap();
        assert_eq!(snapshot.source_read.total(), 3);
        assert_eq!(snapshot.fail_open_reasons.get("index_not_ready"), Some(&1));
        assert_eq!(snapshot.fail_open_reasons.get("unrecorded"), Some(&1));
        // A lifetime filter excludes rows that predate the lifetime column.
        let scoped =
            load_hook_adoption_snapshot_from_path(&log_path, Some("s"), Some("pid:7")).unwrap();
        assert_eq!(scoped.source_read.total(), 2);
    }

    #[test]
    fn test_adoption_two_daemon_lifetimes_with_same_session_do_not_share_a_tally() {
        let tmp = TempDir::new().unwrap();
        let control_state = ControlStateDir::new(tmp.path().join(".symforge"));
        let log_path = adoption_log_path(&control_state);
        for (lifetime, outcome) in [
            ("daemon:100", "no-sidecar"),
            ("daemon:100", "no-sidecar"),
            ("daemon:200", "routed"),
        ] {
            let row = adoption_row(
                Some("session-1"),
                Some(lifetime),
                "source-read",
                outcome,
                RowStamp::default(),
                None,
            );
            append_adoption_row(&log_path, &row).unwrap();
        }
        crate::sidecar::port_file::write_session_descriptor(
            &control_state,
            41_322,
            Some("session-1"),
            Some(tmp.path()),
            Some(200),
        )
        .unwrap();
        let snapshot = load_hook_adoption_snapshot_at(&control_state, Some(tmp.path()));
        assert!(!snapshot.session_unknown);
        assert_eq!(snapshot.source_read.routed, 1);
        assert_eq!(
            snapshot.source_read.no_sidecar, 0,
            "the earlier lifetime leaked in"
        );
        assert_eq!(
            snapshot.scope.as_deref(),
            Some("session session-1, daemon:200")
        );
    }

    #[test]
    fn test_adoption_loader_reads_rotated_generation_and_reports_unscoped_rows() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-adoption.log");
        let row = |session, lifetime, outcome| {
            adoption_row(
                Some(session),
                lifetime,
                "source-read",
                outcome,
                RowStamp::default(),
                None,
            )
        };
        std::fs::write(
            rotated_adoption_log_path(&log_path),
            row("s", Some("pid:7"), "routed"),
        )
        .unwrap();
        append_adoption_row(&log_path, &row("s", Some("pid:7"), "no-sidecar")).unwrap();
        append_adoption_row(&log_path, &row("other", None, "daemon-fallback")).unwrap();
        let snapshot =
            load_hook_adoption_snapshot_from_path(&log_path, Some("s"), Some("pid:7")).unwrap();
        assert_eq!(snapshot.source_read.routed, 1, "rotated rows were dropped");
        assert_eq!(snapshot.source_read.no_sidecar, 1);
        assert_eq!(snapshot.unscoped_rows, 1);
        let rendered = crate::protocol::format::format_hook_adoption(&snapshot);
        assert!(
            rendered.contains("Rows with no recorded lifetime in the whole log: 1"),
            "unscoped rows must be reported: {rendered}"
        );
    }

    #[test]
    fn test_adoption_rotation_moves_log_to_dot_one_at_cap() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-adoption.log");
        let filler = "x".repeat(ADOPTION_LOG_MAX_BYTES as usize);
        std::fs::write(&log_path, &filler).unwrap();
        append_adoption_row(&log_path, "s\tsource-read\trouted\tlifetime=pid:7\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(rotated_adoption_log_path(&log_path)).unwrap(),
            filler
        );
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            "s\tsource-read\trouted\tlifetime=pid:7\n"
        );
    }

    #[test]
    fn test_adoption_concurrent_writers_crossing_the_cap_lose_no_rows() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-adoption.log");
        // One filler line leaves the log just under the cap, so the first
        // rows push it over while every writer is racing to rotate.
        let filler = format!("{}\n", "x".repeat(ADOPTION_LOG_MAX_BYTES as usize - 64));
        std::fs::write(&log_path, &filler).unwrap();
        const WRITERS: usize = 8;
        const ROWS: usize = 50;
        std::thread::scope(|scope| {
            for writer in 0..WRITERS {
                let log_path = &log_path;
                scope.spawn(move || {
                    for row in 0..ROWS {
                        let session = format!("w{writer}-{row}");
                        let line = adoption_row(
                            Some(&session),
                            Some("pid:1"),
                            "source-read",
                            "routed",
                            RowStamp::default(),
                            None,
                        );
                        append_adoption_row(log_path, &line).unwrap();
                    }
                });
            }
        });
        let rotated = std::fs::read_to_string(rotated_adoption_log_path(&log_path)).unwrap();
        let live = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            rotated.starts_with(&filler),
            "the filled generation must be the rotated one"
        );
        let mut sessions: Vec<&str> = rotated
            .lines()
            .chain(live.lines())
            .filter(|line| line.contains('\t'))
            .map(|line| line.split('\t').next().unwrap())
            .collect();
        sessions.sort_unstable();
        sessions.dedup();
        assert_eq!(
            sessions.len(),
            WRITERS * ROWS,
            "rows were lost across live + .1"
        );
        assert!(!log_path.with_extension("log.rotate-lock").exists());
    }

    #[test]
    fn test_adoption_rotation_breaks_a_stale_lock_but_respects_a_fresh_one() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-adoption.log");
        let lock_path = log_path.with_extension("log.rotate-lock");
        let filler = "x".repeat(ADOPTION_LOG_MAX_BYTES as usize);

        // A fresh lock means another rotator is at work: skip, just append.
        std::fs::write(&log_path, &filler).unwrap();
        std::fs::write(&lock_path, "").unwrap();
        append_adoption_row(&log_path, "a\tsource-read\trouted\n").unwrap();
        assert!(!rotated_adoption_log_path(&log_path).exists());

        // A lock left by a crashed rotator must not block rotation forever.
        let old = std::time::SystemTime::now() - ADOPTION_LOG_ROTATE_LOCK_STALE * 2;
        std::fs::File::options()
            .write(true)
            .open(&lock_path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        append_adoption_row(&log_path, "b\tsource-read\trouted\n").unwrap();
        assert!(rotated_adoption_log_path(&log_path).exists());
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            "b\tsource-read\trouted\n"
        );
        assert!(!lock_path.exists());
    }

    #[test]
    fn test_adoption_unresolvable_session_yields_empty_unknown_tally() {
        let tmp = TempDir::new().unwrap();
        let control_state = ControlStateDir::new(tmp.path().join(".symforge"));
        let log_path = adoption_log_path(&control_state);
        append_hook_adoption_event(&log_path, Some("session-a"), "source-read", "routed").unwrap();
        append_hook_adoption_event(&log_path, None, "source-read", "no-sidecar").unwrap();
        let snapshot = load_hook_adoption_snapshot_at(&control_state, Some(tmp.path()));
        assert!(snapshot.session_unknown);
        assert_eq!(snapshot.total_attempts(), 0);
    }

    #[test]
    fn test_adoption_concurrent_writers_produce_no_torn_rows() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-adoption.log");
        let long_root = "r".repeat(2_000);
        std::thread::scope(|scope| {
            for writer in 0..8 {
                let log_path = &log_path;
                let long_root = &long_root;
                scope.spawn(move || {
                    for _ in 0..50 {
                        let session = format!("w{writer}");
                        let detail = HookOutcomeDetail {
                            reason: "http_failure",
                            project_root: long_root,
                            ..HookOutcomeDetail::default()
                        };
                        let row = adoption_row(
                            Some(&session),
                            Some("pid:1"),
                            "source-read",
                            "sidecar-error",
                            RowStamp::default(),
                            Some(&detail),
                        );
                        append_adoption_row(log_path, &row).unwrap();
                    }
                });
            }
        });
        let contents = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 400);
        for line in lines {
            let columns: Vec<&str> = line.split('\t').collect();
            assert_eq!(columns.len(), 6, "torn row: {line:.80}");
            assert!(columns[0].starts_with('w'), "torn row: {line:.80}");
            assert_eq!(columns[5].len(), "project_root=".len() + 2_000);
        }
    }

    fn row_column<'a>(row: &'a str, key: &str) -> Option<&'a str> {
        row.trim_end()
            .split('\t')
            .find_map(|column| column.strip_prefix(key)?.strip_prefix('='))
    }

    #[test]
    fn adoption_row_stamps_time_and_only_a_clean_claude_session_id() {
        let input: HookInput =
            serde_json::from_str(r#"{"tool_name":"Read","session_id":"probe"}"#).unwrap();
        let now = unix_millis_now().unwrap();
        let row = adoption_row(
            Some("s"),
            None,
            "source-read",
            "routed",
            RowStamp {
                at_ms: unix_millis_now(),
                hook_session: input.session_id.as_deref(),
                waited_ms: None,
            },
            None,
        );
        let ts: u128 = row_column(&row, "ts").expect("ts column").parse().unwrap();
        assert!(ts.abs_diff(now) <= 1_000, "ts={ts} now={now}");
        assert_eq!(row_column(&row, "hook_session"), Some("probe"));
        assert!(row.starts_with("s\tsource-read\trouted\tlifetime=-\t"));

        let too_long = "a".repeat(MAX_LOGGED_HOOK_SESSION_LEN + 1);
        for unclean in ["has\ttab", "new\nline", "a b", "", too_long.as_str()] {
            let row = adoption_row(
                Some("s"),
                None,
                "source-read",
                "routed",
                RowStamp {
                    at_ms: None,
                    hook_session: Some(unclean),
                    waited_ms: None,
                },
                None,
            );
            assert!(
                !row.contains("hook_session="),
                "{unclean:?} must not be logged: {row:?}"
            );
            assert_eq!(row.matches('\n').count(), 1);
        }
        let longest = "a".repeat(MAX_LOGGED_HOOK_SESSION_LEN);
        assert!(is_loggable_hook_session(&longest));
    }

    #[test]
    fn adoption_loader_tallies_are_unchanged_by_stamp_columns() {
        let tmp = TempDir::new().unwrap();
        let plain_path = tmp.path().join("plain.log");
        let stamped_path = tmp.path().join("stamped.log");
        let detail = HookOutcomeDetail {
            reason: "timeout",
            endpoint: Some("/impact"),
            timing: Some(RequestTiming {
                elapsed_ms: 8_001,
                budget_ms: 8_000,
            }),
            project_root: "/r",
            ..HookOutcomeDetail::default()
        };
        let rows = [
            ("s", Some("pid:7"), "source-read", "routed", None),
            (
                "s",
                Some("pid:7"),
                "post-edit-impact",
                "sidecar-error",
                Some(&detail),
            ),
            ("s", Some("-"), "repo-start", "no-sidecar", None),
            ("other", Some("pid:7"), "prompt-context", "routed", None),
        ];
        for (session, lifetime, workflow, outcome, detail) in rows {
            let plain = adoption_row(
                Some(session),
                lifetime,
                workflow,
                outcome,
                RowStamp::default(),
                detail,
            );
            let stamped = adoption_row(
                Some(session),
                lifetime,
                workflow,
                outcome,
                RowStamp {
                    at_ms: Some(1_764_590_400_000),
                    hook_session: Some("claude-session-1"),
                    waited_ms: Some(1_250),
                },
                detail,
            );
            append_adoption_row(&plain_path, &plain).unwrap();
            append_adoption_row(&stamped_path, &stamped).unwrap();
        }
        for (session, lifetime) in [(None, None), (Some("s"), None), (Some("s"), Some("pid:7"))] {
            assert_eq!(
                load_hook_adoption_snapshot_from_path(&stamped_path, session, lifetime).unwrap(),
                load_hook_adoption_snapshot_from_path(&plain_path, session, lifetime).unwrap(),
                "filters {session:?} {lifetime:?}"
            );
        }
        assert!(
            std::fs::read_to_string(&stamped_path)
                .unwrap()
                .contains("\tts=1764590400000\thook_session=claude-session-1\twaited_ms=1250\t")
        );
    }

    fn listed(root: &Path) -> DaemonProjectEntry {
        DaemonProjectEntry {
            project_id: crate::daemon::project_key(root),
            canonical_root: crate::paths::normalized_path_string(
                &dunce::canonicalize(root).unwrap(),
            ),
            session_count: 1,
        }
    }

    #[test]
    fn a_file_belongs_to_the_longest_listed_root_including_unlisted_nested_checkouts() {
        let tmp = TempDir::new().unwrap();
        let outer = tmp.path().join("outer");
        let inner = outer.join("libs").join("inner");
        let unlisted_checkout = outer.join("worktrees").join("w");
        for folder in [&outer, &inner, &unlisted_checkout] {
            std::fs::create_dir_all(folder.join("src")).unwrap();
            std::fs::create_dir_all(folder.join(".git")).unwrap();
            std::fs::write(folder.join("src").join("a.rs"), "fn a() {}\n").unwrap();
        }
        std::fs::write(outer.join("top.rs"), "fn top() {}\n").unwrap();
        let projects = [listed(&outer), listed(&inner)];
        let key = |path: &Path| canonical_match_key(path);

        let found = listed_project_for_file(&projects, &inner.join("src").join("a.rs")).unwrap();
        assert_eq!(key(&found.root), key(&inner));
        assert_eq!(key(&found.file), key(&inner.join("src").join("a.rs")));

        let found = listed_project_for_file(&projects, &outer.join("top.rs")).unwrap();
        assert_eq!(
            key(&found.root),
            key(&outer),
            "the root's own .git counts for nothing"
        );
        assert!(found.is_folder(&outer));
        assert!(!found.is_folder(&inner));

        let found = listed_project_for_file(&projects, &unlisted_checkout.join("src").join("a.rs"))
            .expect("the outer index covers an unlisted checkout nested in it");
        assert_eq!(key(&found.root), key(&outer));
        assert!(listed_project_for_file(&projects, &tmp.path().join("elsewhere.rs")).is_none());
        let sibling = tmp.path().join("outer-sibling");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("b.rs"), "fn b() {}\n").unwrap();
        assert!(
            listed_project_for_file(&projects, &sibling.join("b.rs")).is_none(),
            "a shared name prefix is not containment"
        );
    }

    fn answered_view(projects: Vec<DaemonProjectEntry>) -> DaemonView {
        let view = DaemonView::new(Instant::now());
        assert!(
            view.listing
                .set(Ok(DaemonListing { port: 1, projects }))
                .is_ok()
        );
        view
    }

    #[test]
    fn an_unanswered_project_list_is_not_reported_as_an_unlisted_file() {
        let tmp = TempDir::new().unwrap();
        let outer = tmp.path().join("outer");
        std::fs::create_dir_all(outer.join(".git")).unwrap();
        std::fs::write(outer.join("top.rs"), "fn top() {}\n").unwrap();

        let unanswered = DaemonView::new(Instant::now());
        assert!(unanswered.listing.set(Err(DaemonMiss::NotServed)).is_ok());
        assert!(matches!(
            unanswered.project_for_file(&outer.join("top.rs"), Instant::now()),
            Err(DaemonMiss::NotServed)
        ));

        let answered = answered_view(vec![listed(&outer)]);
        assert!(matches!(
            answered.project_for_file(&tmp.path().join("elsewhere.rs"), Instant::now()),
            Ok(None)
        ));
        assert!(matches!(
            answered.project_for_file(&outer.join("top.rs"), Instant::now()),
            Ok(Some(_))
        ));
    }

    #[test]
    fn a_session_subfolder_resolves_to_its_project_and_nested_checkouts_are_seen_inside_it() {
        let tmp = TempDir::new().unwrap();
        let outer = tmp.path().join("outer");
        let inner = outer.join("libs").join("inner");
        let own = outer.join("tools").join("own");
        let frontend = outer.join("frontend");
        for checkout in [&outer, &inner, &own] {
            std::fs::create_dir_all(checkout.join(".git")).unwrap();
        }
        std::fs::create_dir_all(inner.join("src")).unwrap();
        std::fs::create_dir_all(&frontend).unwrap();
        std::fs::write(inner.join("src").join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(outer.join("top.rs"), "fn top() {}\n").unwrap();
        std::fs::write(frontend.join("app.ts"), "export {}\n").unwrap();
        let view = answered_view(vec![listed(&outer), listed(&inner)]);

        let found = view.project_enclosing_folder(&frontend).unwrap();
        assert!(
            found.is_folder(&outer),
            "a subfolder belongs to its project"
        );
        assert!(
            view.project_enclosing_folder(&own)
                .is_some_and(|found| found.is_folder(&outer)),
            "the outer index covers an unlisted checkout nested in it"
        );

        let nested_file = inner.join("src").join("a.rs");
        assert!(in_nested_checkout(&nested_file, &outer));
        assert!(!in_nested_checkout(&outer.join("top.rs"), &outer));
        assert!(!in_nested_checkout(&frontend.join("app.ts"), &outer));
        assert!(
            !in_nested_checkout(&nested_file, &inner),
            "the session folder's own .git counts for nothing"
        );
        let found = view
            .project_for_file(&nested_file, Instant::now())
            .unwrap()
            .unwrap();
        assert!(found.is_folder(&inner));
    }

    // ---- Hook-adoption metric regression tests ----
    //
    // These pin the user-visible contract documented in CONTEXT.md:
    // `health` output must render `Owned workflows routed: N/M (P%)` after
    // hooks fire, and must visibly degrade (or disappear) when they don't.
    //
    // Chain under test: record_hook_outcome → ADOPTION_LOG_FILE on disk →
    // load_hook_adoption_snapshot → format_hook_adoption. A regression at
    // any link drops the "2/2 (100%)" contract, and these tests fail loudly.
    //
    // Not covered here: whether `run_hook` still calls record_hook_outcome
    // at its dispatch sites. That wire-up is guarded by code review — see
    // src/cli/hook.rs::run_hook lines 307/350/378.

    #[test]
    fn test_health_hook_adoption_metric_pins_published_contract() {
        let tmp = TempDir::new().unwrap();
        let control = ControlStateDir::new(tmp.path().join("control"));
        let log_path = adoption_log_path(&control);

        // Two tracked workflows, both routed — mirrors the "2/2 (100%)"
        // contract shown in CONTEXT.md §Project rules.
        append_hook_adoption_event(&log_path, Some("sess-live"), "repo-start", "routed").unwrap();
        append_hook_adoption_event(&log_path, Some("sess-live"), "prompt-context", "routed")
            .unwrap();
        // adoption_log_path and load_hook_adoption_snapshot must agree on
        // where the log lives — pin that too.
        assert_eq!(adoption_log_path(&control), log_path);

        let snapshot = load_hook_adoption_snapshot_from_path(&log_path, Some("sess-live"), None)
            .expect("load adoption snapshot");
        assert_eq!(snapshot.total_routed(), 2);
        assert_eq!(snapshot.total_attempts(), 2);
        assert_eq!(snapshot.total_fail_open(), 0);

        let rendered = crate::protocol::format::format_hook_adoption(&snapshot);
        assert!(
            rendered.contains("── Hook Adoption ──"),
            "missing section header: {rendered}"
        );
        assert!(
            rendered.contains("Owned workflows routed: 2/2 (100%)"),
            "published contract string missing: {rendered}"
        );
        assert!(
            rendered.contains("Fail-open outcomes: 0"),
            "should show zero fail-open when all routed: {rendered}"
        );
        assert!(
            rendered.contains("Repo start: routed 1"),
            "missing per-workflow line for repo-start: {rendered}"
        );
        assert!(
            rendered.contains("Prompt context: routed 1"),
            "missing per-workflow line for prompt-context: {rendered}"
        );
        assert!(
            rendered.contains("First repo start: routed"),
            "first-repo-start outcome must render: {rendered}"
        );
    }

    #[test]
    fn test_health_hook_adoption_metric_flags_silent_failure_when_all_fail_open() {
        // Regression guard for the scenario CONTEXT.md warns about:
        // "a regression where hooks silently stop firing would drop this to
        // 0/2 or 1/2 and nothing automated would notice".
        let tmp = TempDir::new().unwrap();
        let control = ControlStateDir::new(tmp.path().join("control"));
        let log_path = adoption_log_path(&control);

        append_hook_adoption_event(&log_path, Some("sess-down"), "source-read", "no-sidecar")
            .unwrap();
        append_hook_adoption_event(&log_path, Some("sess-down"), "prompt-context", "no-sidecar")
            .unwrap();
        let snapshot = load_hook_adoption_snapshot_from_path(&log_path, Some("sess-down"), None)
            .expect("load adoption snapshot");
        let rendered = crate::protocol::format::format_hook_adoption(&snapshot);

        assert!(
            rendered.contains("Owned workflows routed: 0/2 (0%)"),
            "degraded metric must visibly read 0/2, not be absent: {rendered}"
        );
        assert!(
            rendered.contains("Fail-open outcomes: 2 (no sidecar 2"),
            "fail-open breakdown must surface the real cause: {rendered}"
        );
        assert!(
            rendered.contains("⚠ All hook attempts failed open"),
            "user-facing warning must render when no workflow routed: {rendered}"
        );
    }

    #[test]
    fn test_record_hook_outcome_writes_to_adoption_log_file_constant() {
        // Pins the wire-up between record_hook_outcome and the
        // ADOPTION_LOG_FILE path constant. A rename of either — or a
        // rewrite of record_hook_outcome that stops calling
        // append_hook_adoption_event — trips this test.
        let tmp = TempDir::new().unwrap();
        let control = ControlStateDir::new(tmp.path().join("control"));
        record_hook_outcome_at(
            &control,
            RowOrigin {
                workflow: HookWorkflow::SourceRead,
                hook_session: None,
                waited_ms: None,
            },
            HookOutcome::Routed,
            Some("sess-wireup"),
            None,
            None,
        );

        let log_path = adoption_log_path(&control);
        assert!(
            log_path.exists(),
            "record_hook_outcome must create {ADOPTION_LOG_FILE} in control state; missing at {}",
            log_path.display()
        );
        let contents = std::fs::read_to_string(&log_path).expect("log readable");
        assert!(
            contents.contains("sess-wireup\tsource-read\trouted"),
            "log must contain the tab-separated routed event; got: {contents:?}"
        );
    }

    // ---- HOOK-02: is_hook_verbose ----

    #[allow(unsafe_code)] // test-only env mutation is serialized by HOOK_VERBOSE_ENV_LOCK.
    #[test]
    fn hook_verbose_returns_false_when_unset() {
        let _guard = HOOK_VERBOSE_ENV_LOCK.lock().unwrap();
        // SAFETY: test-only env manipulation; tests run with --test-threads=1.
        unsafe { std::env::remove_var("SYMFORGE_HOOK_VERBOSE") };
        assert!(!is_hook_verbose());
    }

    #[allow(unsafe_code)] // test-only env mutation is serialized by HOOK_VERBOSE_ENV_LOCK.
    #[test]
    fn hook_verbose_returns_true_when_set_to_1() {
        let _guard = HOOK_VERBOSE_ENV_LOCK.lock().unwrap();
        // SAFETY: test-only env manipulation; tests run with --test-threads=1.
        unsafe { std::env::set_var("SYMFORGE_HOOK_VERBOSE", "1") };
        let result = is_hook_verbose();
        unsafe { std::env::remove_var("SYMFORGE_HOOK_VERBOSE") };
        assert!(result);
    }

    #[allow(unsafe_code)] // test-only env mutation is serialized by HOOK_VERBOSE_ENV_LOCK.
    #[test]
    fn hook_verbose_returns_false_for_other_values() {
        let _guard = HOOK_VERBOSE_ENV_LOCK.lock().unwrap();
        for val in &["0", "true", "yes", "2", ""] {
            // SAFETY: test-only env manipulation; tests run with --test-threads=1.
            unsafe { std::env::set_var("SYMFORGE_HOOK_VERBOSE", val) };
            assert!(
                !is_hook_verbose(),
                "should be false for SYMFORGE_HOOK_VERBOSE={val}"
            );
        }
        unsafe { std::env::remove_var("SYMFORGE_HOOK_VERBOSE") };
    }

    // ---- HOOK-01: adoption log detail fields ----

    #[test]
    fn adoption_log_missing_port_includes_reason_and_project_root() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-adoption.log");
        let detail = HookOutcomeDetail {
            reason: "sidecar_port_missing",
            searched_path: Some("/repo/.symforge/sidecar.port"),
            suggestion: Some("start_mcp_session"),
            project_root: "/repo",
            ..HookOutcomeDetail::default()
        };
        append_hook_adoption_event_with_detail(
            &log_path,
            Some("sess-1"),
            "source-read",
            "no-sidecar",
            Some(detail),
        )
        .unwrap();
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            content.contains("reason=sidecar_port_missing"),
            "missing reason field"
        );
        assert!(
            content.contains("project_root=/repo"),
            "missing project_root field"
        );
        assert!(content.contains("searched_path=/repo/.symforge/sidecar.port"));
        assert!(content.contains("suggestion=start_mcp_session"));
    }

    #[test]
    fn adoption_log_stale_port_has_distinct_reason() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-adoption.log");
        let detail = HookOutcomeDetail {
            reason: "sidecar_port_stale",
            searched_path: Some("/repo/.symforge/sidecar.port"),
            suggestion: Some("restart_sidecar"),
            project_root: "/repo",
            ..HookOutcomeDetail::default()
        };
        append_hook_adoption_event_with_detail(
            &log_path,
            Some("sess-2"),
            "source-read",
            "no-sidecar",
            Some(detail),
        )
        .unwrap();
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            content.contains("reason=sidecar_port_stale"),
            "should have stale reason"
        );
        assert!(content.contains("project_root=/repo"));
    }

    #[test]
    fn adoption_log_without_detail_has_no_reason_or_project_root() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-adoption.log");
        append_hook_adoption_event_with_detail(
            &log_path,
            Some("sess-3"),
            "source-read",
            "routed",
            None,
        )
        .unwrap();
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            !content.contains("reason="),
            "should have no reason without detail"
        );
        assert!(
            !content.contains("project_root="),
            "should have no project_root without detail"
        );
    }

    // ---- HOOK-03: one-time sidecar hint ----

    #[test]
    fn sidecar_hint_creates_marker_file() {
        let tmp = TempDir::new().unwrap();
        let control = ControlStateDir::new(tmp.path().join("control"));
        let marker = crate::paths::control_state_path(&control, HOOK_HINT_MARKER);
        assert!(!marker.exists());
        maybe_emit_sidecar_hint(Some(&control));
        assert!(marker.exists(), "marker file should be created");
    }

    #[test]
    fn sidecar_hint_skips_when_marker_fresh() {
        let tmp = TempDir::new().unwrap();
        let control = ControlStateDir::new(tmp.path().join("control"));
        let marker = crate::paths::control_state_path(&control, HOOK_HINT_MARKER);
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "").unwrap();
        // Marker was just created — should be fresh.
        // We can't easily capture stderr in a unit test, but we can verify
        // the marker file's mtime is NOT updated (proving the function returned early).
        let mtime_before = std::fs::metadata(&marker).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        maybe_emit_sidecar_hint(Some(&control));
        let mtime_after = std::fs::metadata(&marker).unwrap().modified().unwrap();
        assert_eq!(
            mtime_before, mtime_after,
            "marker mtime should not change when fresh"
        );
    }

    #[test]
    fn sidecar_hint_refreshes_an_expired_marker_once() {
        let tmp = TempDir::new().unwrap();
        let control = ControlStateDir::new(tmp.path().join("control"));
        let marker = crate::paths::control_state_path(&control, HOOK_HINT_MARKER);
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "").unwrap();
        let two_hours_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        std::fs::File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();

        maybe_emit_sidecar_hint(Some(&control));
        let refreshed = std::fs::metadata(&marker).unwrap().modified().unwrap();
        let age = refreshed.elapsed().unwrap_or_default();
        assert!(
            age < Duration::from_secs(2),
            "an expired marker must be refreshed when the hint prints; age {age:?}"
        );

        std::thread::sleep(Duration::from_millis(50));
        maybe_emit_sidecar_hint(Some(&control));
        assert_eq!(
            std::fs::metadata(&marker).unwrap().modified().unwrap(),
            refreshed,
            "a refreshed marker must suppress the next hint"
        );
    }

    /// SF-STRESS-020: the sidecar hint must advertise a command the binary
    /// actually accepts. The previous `symforge --stdio` form was rejected by
    /// clap with exit 2, so first-run users following the hint hit an error.
    #[test]
    fn sidecar_hint_command_parses_as_valid_cli_invocation() {
        use clap::Parser;
        let args: Vec<&str> = SIDECAR_HINT_COMMAND.split_whitespace().collect();
        assert_eq!(
            args.first().copied(),
            Some("symforge"),
            "hint command must invoke the symforge binary"
        );
        crate::cli::Cli::try_parse_from(args).unwrap_or_else(|e| {
            panic!("sidecar hint command `{SIDECAR_HINT_COMMAND}` must parse as a valid CLI invocation, got: {e}")
        });
    }

    // --- helpers ---

    fn make_input(
        tool_name: &str,
        file_path: Option<&str>,
        pattern: Option<&str>,
        cwd: &str,
    ) -> HookInput {
        HookInput {
            tool_name: Some(tool_name.to_string()),
            tool_input: Some(HookToolInput {
                file_path: file_path.map(|s| s.to_string()),
                pattern: pattern.map(|s| s.to_string()),
                ..Default::default()
            }),
            cwd: Some(cwd.to_string()),
            ..HookInput::default()
        }
    }
}

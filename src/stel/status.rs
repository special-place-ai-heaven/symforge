//! STEL compact `status` tool — operational surface report (no calibration/edit).

use super::calibration::{
    StelCalibrationSummary, format_calibration_section, summarize_calibration,
};
use super::ledger::{SessionLedger, collapse_runs, ledger_event_identity};
use super::types::{StelStatusDetail, StelStatusRequest};

/// Phase 0 §12A independent GO anchor (authorization to implement `src/stel/`).
pub const PHASE0_GO_COMMIT: &str = "07b42a8";
/// Phase 0 evidence bundle anchor (A-019 measurement artifacts).
pub const PHASE0_EVIDENCE_COMMIT: &str = "08f7d14";

/// Stable comma-separated deferred-work list (sorted for test stability).
///
/// `ledger_persistence` was removed (010 FR-004): the durable SQLite ledger
/// store DOES ship in serve mode, so listing it as deferred was false.
/// `calibration_auto_tune` was removed (013 US2, T038): the auto-tune now
/// DERIVES, held-out-VALIDATES, and APPLIES corrected token-estimate constants
/// (the `tuned` state is reachable with a before/after error artifact), so
/// listing it as deferred would be false.
/// `multi_step_planner` was MOVED to [`SUPERSEDED_ITEMS`] (D5/D19): the
/// fabricated 3-string "multi-hop" decomposer was DELETED and no server-side
/// decomposer will be built, so calling it `deferred:` falsely implied
/// in-progress server work. The remaining item is a genuinely
/// not-yet-implemented seam.
pub const DEFERRED_ITEMS: &str = "b_results";

/// Stable comma-separated superseded-capability list (D5/D19).
///
/// A PLANNED capability now served by a different, already-shipped mechanism —
/// distinct from `deferred:` (genuinely-unbuilt seams that still carry future
/// intent) and never a silent drop. `multi_step_planner`: server-side dependent-
/// query decomposition is superseded by the client agentic loop (the model reads
/// each result and issues the next call) plus find-fusion (multi-surface fan-out
/// the executor runs as one merged plan). The dishonest 3-string decomposer was
/// removed; no replacement decomposer will be built server-side.
pub const SUPERSEDED_ITEMS: &str = "multi_step_planner";

/// Restart-survival view of the durable STEL ledger store (US3/T029).
///
/// A feature-independent POD so [`StelStatusContext`] (compiled on stdio/embed
/// too) never has to name the server-only `ledger_store` types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableLedgerSummary {
    pub total_events: u64,
    pub total_net_vs_manual: i64,
    pub session_count: u64,
}

/// Reported state of the durable-ledger subsystem on the `status` surface
/// (data-model E4, N-3 / TR-17 / FR-008).
///
/// A feature-independent POD mirror of
/// [`crate::stel::ledger_store::LedgerSubsystemState`] plus the `Unavailable`
/// case (no store wired in this build/surface). Distinguishing `Disabled` from
/// `Unavailable` is the whole point: a wired-but-failing store must never read
/// identically to a never-configured one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurableLedgerState {
    /// Durable store open and a summary query succeeded (serve mode).
    Durable(DurableLedgerSummary),
    /// Store configured/attempted but not serving — carries the reason so the
    /// operator can tell "broken" from "off" (N-3).
    Disabled { reason: String },
    /// No durable store wired into this build/surface (stdio/embed).
    Unavailable,
}

/// Inputs collected from the live server when formatting a status response.
///
/// `PartialEq` (not `Eq`): the embedded calibration summary carries `f64`
/// held-out error figures in its verdict (feature 013 US2).
#[derive(Clone, Debug, PartialEq)]
pub struct StelStatusContext<'a> {
    pub surface: &'static str,
    pub version: &'static str,
    pub project_name: &'a str,
    /// Bound workspace root that ANSWERED this request (012 D6-a bound-root
    /// visibility). Forward-slash normalized for cross-platform stability.
    /// `None` when no workspace is bound (cold start / never retargeted) — a
    /// LOUD signal so a stale or wrong binding can never read as a working one.
    pub project_root: Option<String>,
    pub index_ready: bool,
    /// SF-DOG-04 headline label (readiness and freshness from one published
    /// generation). Rendered as `index_trust:` whenever it is not plain
    /// `Ready`, so a ready-but-stale index never reads as just `index_ready:
    /// true`. `None` only for contexts that render no index lines.
    pub index_trust: Option<&'static str>,
    pub index_stale_because: Option<String>,
    pub git_head_lines: Vec<String>,
    pub index_files: usize,
    pub index_symbols: usize,
    pub ledger_events: usize,
    pub session_tokens: u64,
    pub last_ledger_decision: Option<String>,
    pub last_ledger_route: Option<String>,
    /// The trailing run of ledger-identical session events as
    /// `(count, first_ts_ms, last_ts_ms)` (032 US2, spec FR-007).
    ///
    /// Observed by [`Self::from_server`] — the only producer — by collapsing
    /// `ledger.events()` over the in-memory lane identity
    /// ([`crate::stel::ledger::ledger_event_identity`]) and taking the last
    /// run; `Some` ONLY when that run has count ≥ 2. `None` (a run of one, or
    /// an empty ledger) renders the `last_ledger_decision:` line byte-for-byte
    /// as before, so the annotation is never a claim about a run that was not
    /// counted.
    pub trailing_run: Option<(u64, u64, u64)>,
    pub calibration: StelCalibrationSummary,
    /// Durable-ledger subsystem state (restart-survival, US3/T029; N-3 FR-008).
    /// `Unavailable` on stdio/embed (no store wired); `Disabled { reason }` when
    /// a wired store failed to open or its query failed; `Durable` otherwise.
    pub durable_ledger: DurableLedgerState,
    /// The daemon process's OWN env surface, present ONLY when it diverges from
    /// the connection surface reported in `surface`. Set in the daemon-proxy
    /// topology where a full-env adapter serves through a compact-env daemon (or
    /// vice-versa); drives the single `daemon_env_surface: … (serving
    /// connection: …)` disclosure line so a cross-process surface mismatch is
    /// never silent. `None` on same-env and direct serving.
    pub daemon_env_surface: Option<&'static str>,
    /// Pid of the answering daemon, present ONLY when that daemon is no longer
    /// the one recorded in the runtime files — an ORPHAN.
    ///
    /// An orphan still answers every client already connected to it, but new
    /// clients discover a different daemon with a different index. Nothing else
    /// in a response distinguishes the two: an orphan's replies are internally
    /// consistent and confidently wrong about the world, which is strictly
    /// worse than an error. Same reasoning as `project_root` above — a stale
    /// binding must never read as a working one.
    ///
    /// `None` for the recorded daemon and for every non-daemon topology.
    pub orphaned_daemon_pid: Option<u32>,
}

impl<'a> StelStatusContext<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn from_server(
        surface: &'static str,
        project_name: &'a str,
        project_root: Option<String>,
        index_ready: bool,
        index_files: usize,
        index_symbols: usize,
        ledger: &SessionLedger,
        session_tokens: u64,
    ) -> Self {
        let events = ledger.events();
        let calibration = summarize_calibration(&events);
        let last = events.last();
        let last_ledger_decision = last
            .as_ref()
            .map(|event| event.decision.as_str().to_string());
        let last_ledger_route = last.and_then(|event| event.tools_called.first().cloned());
        // 032 US2: the trailing run of ledger-identical events, observed from
        // the SAME event snapshot the last-event lines were read from. `Some`
        // only for a run of ≥ 2, so a run of one renders byte-identically.
        let trailing_run = collapse_runs(&events, ledger_event_identity, |event| event.ts_ms)
            .last()
            .filter(|run| run.count >= 2)
            .map(|run| (run.count, run.first_ts_ms, run.last_ts_ms));
        Self {
            surface,
            version: env!("CARGO_PKG_VERSION"),
            project_name,
            project_root,
            index_ready,
            index_trust: None,
            index_stale_because: None,
            git_head_lines: Vec::new(),
            index_files,
            index_symbols,
            ledger_events: ledger.len(),
            session_tokens,
            last_ledger_decision,
            last_ledger_route,
            trailing_run,
            calibration,
            durable_ledger: DurableLedgerState::Unavailable,
            daemon_env_surface: None,
            orphaned_daemon_pid: None,
        }
    }

    /// Attach the headline trust label observed with the index counts.
    pub fn with_index_trust(mut self, label: &'static str) -> Self {
        self.index_trust = Some(label);
        self
    }

    pub fn with_index_detail(
        mut self,
        stale_because: Option<String>,
        git_head_lines: Vec<String>,
    ) -> Self {
        self.index_stale_because = stale_because;
        self.git_head_lines = git_head_lines;
        self
    }

    /// The `index_trust:` qualifier, present only when it says more than
    /// `index_ready` already does.
    fn index_trust_qualifier(&self) -> Option<&'static str> {
        self.index_trust.filter(|label| *label != "Ready")
    }

    /// Attach the durable-ledger subsystem state (US3/T029 restart-survival view;
    /// N-3 FR-008).
    ///
    /// Builder-style so the in-memory `from_server` constructor stays unchanged
    /// for stdio/embed callers (which default to `Unavailable`); the server-only
    /// `status` read calls this with the opened store's `subsystem_state()`.
    pub fn with_durable_ledger(mut self, state: DurableLedgerState) -> Self {
        let readable = matches!(state, DurableLedgerState::Durable(_));
        self.durable_ledger = state;
        if !readable {
            self = self
                .with_calibration_verdict(crate::stel::calibration::CalibrationVerdict::Deferred);
        }
        self
    }

    /// Override the calibration verdict with the DURABLE one (feature 013, T033 /
    /// FR-009), so `status detail:full` reflects the persisted calibration state
    /// (cross-session samples + active tuning), not only this session's in-memory
    /// events. Also re-renders the `tuning_note` from the new verdict so the
    /// section's two calibration lines stay consistent.
    ///
    /// Honesty invariant (data-model): the durable verdict is fail-closed. No
    /// readable durable store (`Unavailable`/`Disabled`) pins calibration to
    /// `Deferred`; only a readable `Durable` store with a real artifact yields
    /// `Tuned` here.
    pub fn with_calibration_verdict(
        mut self,
        verdict: crate::stel::calibration::CalibrationVerdict,
    ) -> Self {
        self.calibration.tuning_note =
            crate::stel::calibration::render_calibration_verdict(&verdict);
        self.calibration.verdict = verdict;
        self
    }
}

/// Render the single `durable_ledger:` line for a [`DurableLedgerState`].
///
/// Single source of truth for the line format so the full-status formatter and
/// the daemon-proxy status overlay ([`crate::protocol`]) never drift. Returns
/// exactly one of:
/// - `durable_ledger: events={} net_vs_manual={} sessions={}` (Durable)
/// - `durable_ledger: disabled ({reason})` (wired-but-failing, N-3/FR-008)
/// - `durable_ledger: unavailable` (no store wired)
pub fn format_durable_ledger_line(state: &DurableLedgerState) -> String {
    match state {
        DurableLedgerState::Durable(summary) => format!(
            "durable_ledger: events={} net_vs_manual={} sessions={}",
            summary.total_events, summary.total_net_vs_manual, summary.session_count
        ),
        // N-3 / FR-008: a wired-but-failing store is reported distinctly from a
        // never-configured one, carrying the reason.
        DurableLedgerState::Disabled { reason } => {
            format!("durable_ledger: disabled ({reason})")
        }
        DurableLedgerState::Unavailable => "durable_ledger: unavailable".to_string(),
    }
}

/// Render the two `last_ledger_decision:` / `last_ledger_route:` lines for a
/// status context.
///
/// Single source of truth for the format so the full-status formatter and the
/// daemon-proxy status overlay ([`crate::protocol`]) never drift. Returns a
/// 2-element array `[decision_line, route_line]`:
/// - `last_ledger_decision: {decision}` / `last_ledger_route: {route}` when the
///   session ledger has a last event (route falls back to `none` when the event
///   recorded no tool),
/// - `last_ledger_decision: none` / `last_ledger_route: none` when the ledger is
///   empty.
///
/// 032 US2: when the context carries an observed trailing run
/// (`StelStatusContext::trailing_run`, count ≥ 2), the DECISION line — and only
/// that line — gains the suffix ` ×{count} (first={first_ts_ms}, last={last_ts_ms})`
/// (U+00D7, raw millisecond integers). With no trailing run the lines are
/// byte-identical to the pre-032 format.
pub fn format_last_ledger_lines(ctx: &StelStatusContext<'_>) -> [String; 2] {
    match (&ctx.last_ledger_decision, &ctx.last_ledger_route) {
        (Some(decision), route) => {
            let route = route.as_deref().unwrap_or("none");
            let run_suffix = match ctx.trailing_run {
                Some((count, first_ts_ms, last_ts_ms)) => {
                    format!(" ×{count} (first={first_ts_ms}, last={last_ts_ms})")
                }
                None => String::new(),
            };
            [
                format!("last_ledger_decision: {decision}{run_suffix}"),
                format!("last_ledger_route: {route}"),
            ]
        }
        (None, _) => [
            "last_ledger_decision: none".to_string(),
            "last_ledger_route: none".to_string(),
        ],
    }
}

/// The set of `status` body lines/blocks DERIVED from proxy-owned state (the
/// session ledger + durable store), as the proxy itself would render them.
///
/// On the daemon-backed stdio default, `status` is proxied to the daemon WORKER
/// (which owns the populated INDEX but has an EMPTY ledger + no durable store),
/// while the PROXY owns `stel_ledger` + `stel_ledger_store`. So every line below
/// reads the worker's blind zero unless the proxy overlays its OWN rendering.
/// This struct is that rendering — built from a proxy-side [`StelStatusContext`]
/// via [`render_proxy_owned_lines`] so the overlay reuses the EXACT formatters
/// the worker uses (no divergent formatting), and consumed by
/// `crate::protocol`'s `overlay_proxy_status_lines`.
///
/// It deliberately does NOT carry the INDEX lines (`index_ready`/`index_files`/
/// `index_symbols`/`project`): the worker owns the warm index (TR-01), so those
/// stay the worker's and must never be overlaid.
#[derive(Debug, Clone, PartialEq)]
pub struct ProxyOwnedStatusLines {
    /// `ledger_events: {n}` — the proxy session ledger length.
    pub ledger_events: String,
    /// `last_ledger_decision: {..}` — full-detail only.
    pub last_ledger_decision: String,
    /// `last_ledger_route: {..}` — full-detail only.
    pub last_ledger_route: String,
    /// `durable_ledger: {..}` — full-detail only.
    pub durable_ledger: String,
    /// The whole `── calibration (observational) ──` … `──` block, rendered from
    /// the proxy's calibration summary/verdict — full-detail only.
    pub calibration_section: String,
}

/// Render the proxy-owned `status` line-set from a proxy-side context.
///
/// The SINGLE place that maps a [`StelStatusContext`] onto the exact line/block
/// strings the proxy must overlay. Reuses the same `format_*` helpers the
/// worker-side formatter calls, so the overlaid lines are byte-identical to what
/// a worker WOULD render if it had the proxy's ledger/store. Honesty: an empty
/// proxy ledger yields `ledger_events: 0` / `last_ledger_*: none`, an
/// `Unavailable`/`Disabled` store yields the truthful durable line, and a
/// `Deferred`/`Accumulating` verdict yields that calibration section — the
/// overlay never invents state.
pub fn render_proxy_owned_lines(ctx: &StelStatusContext<'_>) -> ProxyOwnedStatusLines {
    let [last_ledger_decision, last_ledger_route] = format_last_ledger_lines(ctx);
    ProxyOwnedStatusLines {
        ledger_events: format!("ledger_events: {}", ctx.ledger_events),
        last_ledger_decision,
        last_ledger_route,
        durable_ledger: format_durable_ledger_line(&ctx.durable_ledger),
        calibration_section: format_calibration_section(&ctx.calibration),
    }
}

/// Format the compact-surface `status` tool body.
pub fn format_stel_status(request: &StelStatusRequest, ctx: &StelStatusContext<'_>) -> String {
    let detail = request.detail.unwrap_or(StelStatusDetail::Compact);
    match detail {
        StelStatusDetail::Compact => format_compact_status(ctx),
        StelStatusDetail::Full => format_full_status(ctx),
        StelStatusDetail::Projects => format_projects_status(ctx),
    }
}

/// `detail: projects` — the LOCAL single-project inventory row. A local or
/// embedded server is bound to exactly one project, so this lists that one
/// row; the daemon route intercepts the same request and renders the full
/// session inventory (one row per open project, home marked) instead.
fn format_projects_status(ctx: &StelStatusContext<'_>) -> String {
    let mut lines = vec!["── projects ──".to_string()];
    let mut row = format!(
        "name={} root={} home=yes files={} symbols={} index_ready={}",
        ctx.project_name,
        ctx.project_root.as_deref().unwrap_or("(unbound)"),
        ctx.index_files,
        ctx.index_symbols,
        ctx.index_ready,
    );
    if let Some(trust) = ctx.index_trust_qualifier() {
        row.push_str(&format!(" trust=\"{trust}\""));
    }
    lines.push(row);
    lines.join(
        "
",
    )
}

fn format_compact_status(ctx: &StelStatusContext<'_>) -> String {
    // Honest static labels (010 US1 / TR-10). These describe the *static*
    // truth that holds at compile time for this build — NOT a runtime liveness
    // probe (live probing is Phase B / US2). `wired` = the layer/handler code
    // path is compiled in and reachable. The blanket `active` literal implied
    // more than the surface can prove without probing. Static roadmap labels
    // (l4_ledger, deferred, superseded) are build facts, not state, and live
    // under `detail: full` only.
    let mut lines = vec![
        "── stel status ──".to_string(),
        format!("surface: {}", ctx.surface),
        format!("symforge_version: {}", ctx.version),
        format!("phase0_go: {PHASE0_GO_COMMIT}"),
        format!("phase0_evidence: {PHASE0_EVIDENCE_COMMIT}"),
        "l1_planner: wired".to_string(),
        "l2_economics: wired".to_string(),
        "l3_bypass: wired".to_string(),
        "handler_symforge: wired".to_string(),
        "handler_status: wired".to_string(),
        "handler_symforge_edit: preview-and-apply".to_string(),
        format!("ledger_events: {}", ctx.ledger_events),
        // 012 D6-a bound-root visibility: surface WHICH project answered so a
        // stale/wrong binding is loud, not silent. `(unbound)` when no workspace
        // is bound (cold start / never retargeted).
        format!(
            "project_root: {}",
            ctx.project_root.as_deref().unwrap_or("(unbound)")
        ),
        format!("index_ready: {}", ctx.index_ready),
    ];
    if let Some(trust) = ctx.index_trust_qualifier() {
        lines.push(format!("index_trust: {trust}"));
        if let Some(reason) = &ctx.index_stale_because {
            lines.push(format!("index_stale_because: {reason}"));
        }
    }
    lines.push(format!("index_files: {}", ctx.index_files));
    lines.extend(ctx.git_head_lines.iter().cloned());
    lines.push("──".to_string());
    // SF-TE-05: on the core profile more tools exist than are listed.
    // A static fact of the profile label, not a runtime observation.
    if ctx.surface == "core" {
        lines.insert(
            2,
            "more_tools: core profile lists a subset; the operator lists every tool with \
             SYMFORGE_SURFACE=full"
                .to_string(),
        );
    }
    // Honest cross-process disclosure: when the surface served on this
    // connection (`ctx.surface`) differs from the daemon process's own env,
    // name the daemon's env right under the served surface. Set only in the
    // daemon-proxy topology (a full-env adapter serving through a compact-env
    // daemon, or vice-versa); absent on same-env and direct serving.
    if let Some(env_label) = ctx.daemon_env_surface {
        lines.insert(
            2,
            format!(
                "daemon_env_surface: {env_label} (serving connection: {})",
                ctx.surface
            ),
        );
    }
    // An orphaned daemon answers normally and looks healthy, so the ONLY way a
    // caller can tell is if we say so. Inserted first (above the env-surface
    // line) because it invalidates everything below it: the counts, the root
    // and the index state are all true of THIS process and possibly of nothing
    // else.
    if let Some(pid) = ctx.orphaned_daemon_pid {
        lines.insert(
            2,
            format!(
                "daemon_instance: ORPHANED pid={pid} — this daemon is no longer the recorded one; \
                 new clients reach a different daemon whose index may differ. Every figure below \
                 describes THIS process only. Restart the client, or stop this pid, before \
                 trusting anchors from it."
            ),
        );
    }
    lines.join("\n")
}

fn format_full_status(ctx: &StelStatusContext<'_>) -> String {
    let mut body = format_compact_status(ctx);
    let mut extra = vec![
        format!("project: {}", ctx.project_name),
        format!("index_symbols: {}", ctx.index_symbols),
        format!("session_tokens: {}", ctx.session_tokens),
        // Compile-time facts about this build, not runtime observations.
        "build_fact_l4_ledger: in_memory".to_string(),
        format!("build_fact_deferred: {DEFERRED_ITEMS}"),
        // D5/D19: planned-but-superseded capability, surfaced honestly so it is
        // not silently dropped and never reads as in-progress server work.
        format!("build_fact_superseded: {SUPERSEDED_ITEMS} (client agentic loop + find-fusion)"),
    ];
    // Single source of truth for the two last-ledger lines (shared with the
    // daemon-proxy overlay via `format_last_ledger_lines`), so the worker-side
    // formatter and the proxy overlay can never drift in format.
    extra.extend(format_last_ledger_lines(ctx));
    extra.push(format_durable_ledger_line(&ctx.durable_ledger));
    extra.push(format_calibration_section(&ctx.calibration));
    // Insert full-only lines before the closing banner.
    if let Some(pos) = body.rfind("\n──\n") {
        let (head, tail) = body.split_at(pos);
        body = format!("{head}\n{}\n{tail}", extra.join("\n"));
    } else {
        body.push('\n');
        body.push_str(&extra.join("\n"));
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_context() -> StelStatusContext<'static> {
        StelStatusContext {
            surface: "compact",
            version: "0.0.0-test",
            project_name: "symforge-test",
            project_root: Some("E:/project/symforge-test".to_string()),
            index_ready: true,
            index_trust: Some("Ready"),
            index_stale_because: None,
            git_head_lines: Vec::new(),
            index_files: 12,
            index_symbols: 48,
            ledger_events: 2,
            session_tokens: 128,
            last_ledger_decision: Some("serve".to_string()),
            last_ledger_route: Some("search_text".to_string()),
            trailing_run: None,
            calibration: summarize_calibration(&[]),
            durable_ledger: DurableLedgerState::Unavailable,
            daemon_env_surface: None,
            orphaned_daemon_pid: None,
        }
    }

    /// An orphaned daemon answers normally and looks healthy from the outside,
    /// so the disclosure line is the ONLY thing that can warn a caller. It must
    /// appear exactly on divergence and never otherwise — a line that cried
    /// wolf on every healthy status would be trained away immediately.
    #[test]
    fn orphaned_daemon_is_disclosed_and_silent_otherwise() {
        let mut ctx = sample_context();
        let healthy = format_stel_status(&StelStatusRequest::default(), &ctx);
        assert!(
            !healthy.contains("daemon_instance:"),
            "the recorded daemon must not carry an orphan disclosure:\n{healthy}"
        );

        ctx.orphaned_daemon_pid = Some(41228);
        let orphaned = format_stel_status(&StelStatusRequest::default(), &ctx);
        assert!(
            orphaned.contains("daemon_instance: ORPHANED pid=41228"),
            "an orphaned daemon must name itself:\n{orphaned}"
        );
        assert!(
            orphaned.contains("THIS process only"),
            "the disclosure must invalidate the figures below it, not merely \
             note the orphaning:\n{orphaned}"
        );
    }

    #[test]
    fn stale_ready_index_is_qualified_on_every_status_detail() {
        let mut ctx = sample_context();
        for detail in [
            StelStatusDetail::Compact,
            StelStatusDetail::Full,
            StelStatusDetail::Projects,
        ] {
            let request = StelStatusRequest {
                detail: Some(detail),
                ..StelStatusRequest::default()
            };
            let current = format_stel_status(&request, &ctx);
            assert!(!current.contains("index_trust"), "{current}");
            assert!(!current.contains("trust="), "{current}");
        }
        ctx.index_trust = Some("Ready (stale)");
        for (detail, needle) in [
            (StelStatusDetail::Compact, "index_trust: Ready (stale)"),
            (StelStatusDetail::Full, "index_trust: Ready (stale)"),
            (StelStatusDetail::Projects, "trust=\"Ready (stale)\""),
        ] {
            let request = StelStatusRequest {
                detail: Some(detail),
                ..StelStatusRequest::default()
            };
            let stale = format_stel_status(&request, &ctx);
            assert!(stale.contains(needle), "{stale}");
        }
    }

    #[test]
    fn compact_status_reports_required_operational_fields() {
        let body = format_stel_status(&StelStatusRequest::default(), &sample_context());
        for needle in [
            "── stel status ──",
            "surface: compact",
            "phase0_go: 07b42a8",
            "phase0_evidence: 08f7d14",
            "l1_planner: wired",
            "l2_economics: wired",
            "l3_bypass: wired",
            "handler_symforge: wired",
            "handler_status: wired",
            "handler_symforge_edit: preview-and-apply",
            "ledger_events: 2",
            // 012 D6-a: bound-root visibility line is present on the compact
            // surface so the answering project is never silent.
            "project_root: E:/project/symforge-test",
            "index_ready: true",
            "index_files: 12",
            "──",
        ] {
            assert!(body.contains(needle), "missing `{needle}` in:\n{body}");
        }
        // Roadmap labels are build facts: absent from the default output.
        for label in ["l4_ledger", "deferred:", "superseded:"] {
            assert!(!body.contains(label), "unexpected `{label}` in:\n{body}");
        }
        // Honest contract (010 TR-10): no blanket unconditional `active` literal
        // and the stale `ledger_persistence` deferred item is gone.
        assert!(
            !body.contains(": active"),
            "no subsystem may report a blanket `active` in:\n{body}"
        );
        assert!(
            !body.contains("ledger_persistence"),
            "ledger_persistence ships in serve mode; not deferred:\n{body}"
        );
        // 013 T038: the auto-tune ships (tuned state reachable); not deferred.
        assert!(
            !body.contains("calibration_auto_tune"),
            "calibration_auto_tune ships in 013 US2; not deferred:\n{body}"
        );
        assert!(
            !body.contains("── calibration (observational) ──"),
            "compact detail must not include calibration section"
        );
    }

    /// SF-TE-05: the core profile says that more tools exist and how they are
    /// listed; other profiles do not print the line.
    #[test]
    fn core_status_names_the_full_surface_opt_in() {
        let mut ctx = sample_context();
        ctx.surface = "core";
        let body = format_stel_status(&StelStatusRequest::default(), &ctx);
        assert!(body.contains("surface: core"), "{body}");
        assert!(
            body.contains("more_tools:") && body.contains("SYMFORGE_SURFACE=full"),
            "{body}"
        );
        for surface in ["full", "compact"] {
            ctx.surface = surface;
            let body = format_stel_status(&StelStatusRequest::default(), &ctx);
            assert!(!body.contains("more_tools:"), "{surface}: {body}");
        }
    }

    #[test]
    fn full_status_adds_session_and_ledger_summary() {
        let body = format_stel_status(
            &StelStatusRequest {
                detail: Some(StelStatusDetail::Full),
                reset_calibration: None,
                connection_surface: None,
            },
            &sample_context(),
        );
        for needle in [
            "project: symforge-test",
            "index_symbols: 48",
            "session_tokens: 128",
            "build_fact_l4_ledger: in_memory",
            "build_fact_deferred: b_results",
            "build_fact_superseded: multi_step_planner (client agentic loop + find-fusion)",
            "last_ledger_decision: serve",
            "last_ledger_route: search_text",
            "── calibration (observational) ──",
            "tuning:",
        ] {
            assert!(body.contains(needle), "missing `{needle}` in:\n{body}");
        }
    }

    #[test]
    fn full_status_renders_durable_ledger_summary_when_present() {
        // US3/T029: when a durable store summary is attached, the full status
        // body surfaces the restart-survival line with concrete totals.
        let ctx = sample_context().with_durable_ledger(DurableLedgerState::Durable(
            DurableLedgerSummary {
                total_events: 7,
                total_net_vs_manual: 4200,
                session_count: 3,
            },
        ));
        let body = format_stel_status(
            &StelStatusRequest {
                detail: Some(StelStatusDetail::Full),
                reset_calibration: None,
                connection_surface: None,
            },
            &ctx,
        );
        assert!(
            body.contains("durable_ledger: events=7 net_vs_manual=4200 sessions=3"),
            "durable ledger summary line missing in:\n{body}"
        );
    }

    #[test]
    fn full_status_reports_durable_ledger_unavailable_when_absent() {
        // No durable store wired (stdio/embed) -> honest "unavailable".
        let body = format_stel_status(
            &StelStatusRequest {
                detail: Some(StelStatusDetail::Full),
                reset_calibration: None,
                connection_surface: None,
            },
            &sample_context(),
        );
        assert!(
            body.contains("durable_ledger: unavailable"),
            "expected durable_ledger unavailable line in:\n{body}"
        );
    }

    #[test]
    fn full_status_reports_disabled_distinct_from_unavailable() {
        // N-3 / FR-008 (surface side): a wired-but-failing store reads as
        // `disabled (reason)`, which is textually distinct from `unavailable`.
        let ctx = sample_context().with_durable_ledger(DurableLedgerState::Disabled {
            reason: "summary query failed: no such table".to_string(),
        });
        let body = format_stel_status(
            &StelStatusRequest {
                detail: Some(StelStatusDetail::Full),
                reset_calibration: None,
                connection_surface: None,
            },
            &ctx,
        );
        assert!(
            body.contains("durable_ledger: disabled (summary query failed: no such table)"),
            "expected durable_ledger disabled(reason) line in:\n{body}"
        );
        // The disabled line must NOT collapse to the unavailable wording.
        assert!(
            !body.contains("durable_ledger: unavailable"),
            "a disabled (broken) store must not read as unavailable (off):\n{body}"
        );
    }

    #[test]
    fn from_server_reflects_empty_ledger() {
        let ledger = SessionLedger::new();
        let ctx = StelStatusContext::from_server("compact", "proj", None, false, 0, 0, &ledger, 0);
        assert_eq!(ctx.ledger_events, 0);
        assert_eq!(ctx.last_ledger_decision, None);
        assert_eq!(ctx.project_root, None);
        let body = format_stel_status(&StelStatusRequest::default(), &ctx);
        assert!(body.contains("ledger_events: 0"));
        assert!(body.contains("index_ready: false"));
    }

    #[test]
    fn unbound_project_root_reads_loudly_not_silently() {
        // 012 D6-a: a cold-start / never-retargeted session has no bound root.
        // The status MUST say so explicitly, never omit the line (silence would
        // let a wrong/empty binding masquerade as healthy).
        let ledger = SessionLedger::new();
        let ctx = StelStatusContext::from_server("compact", "proj", None, false, 0, 0, &ledger, 0);
        let body = format_stel_status(&StelStatusRequest::default(), &ctx);
        assert!(
            body.contains("project_root: (unbound)"),
            "an unbound session must surface `project_root: (unbound)`:\n{body}"
        );
    }

    #[test]
    fn bound_project_root_is_surfaced() {
        // 012 D6-a: when a workspace is bound, the answering root is visible so a
        // consumer can confirm which project produced the result.
        let ledger = SessionLedger::new();
        let ctx = StelStatusContext::from_server(
            "compact",
            "proj",
            Some("/home/u/repo".to_string()),
            true,
            10,
            40,
            &ledger,
            0,
        );
        let body = format_stel_status(&StelStatusRequest::default(), &ctx);
        assert!(
            body.contains("project_root: /home/u/repo"),
            "bound root must be surfaced verbatim:\n{body}"
        );
    }
}

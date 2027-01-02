use rmcp::model::{CallToolResult, ContentBlock, JsonObject, MetaObject};
use serde::{Deserialize, Serialize};
use std::future::Future;

pub const RESULT_STATUS_META_KEY: &str = "symforge/result_status";
pub const RESULT_STATUS_CONTRACT_VERSION: u8 = 1;

pub use crate::index_lifecycle::guidance::outcome::OutcomeClass;
#[cfg(test)]
pub(crate) use crate::index_lifecycle::guidance::outcome::read_outcome_cases;

/// `_meta` key carrying the selected-project trust evidence (Task 7).
pub const PROJECT_EVIDENCE_META_KEY: &str = "symforge/project_evidence";
pub const PROJECT_EVIDENCE_SET_META_KEY: &str = "symforge/project_evidence_set";

/// `_meta` key carrying the Feature 032 repeat-call notice
/// (`specs/032-repeat-call-breaker/contracts/repeat-notice.md`). Single-writer:
/// only the `call_tool` seam writes it, after project evidence attachment.
/// Absence is meaningful — no claim was possible or warranted.
pub const REPEAT_NOTICE_META_KEY: &str = "symforge/repeat_notice";
pub const REPEAT_NOTICE_CONTRACT_VERSION: u8 = 2;

/// Wire view under [`REPEAT_NOTICE_META_KEY`] (contract §1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepeatNoticeView {
    pub contract_version: u8,
    /// Total serves of this fingerprint in the current run (>= 3).
    pub repeat_count: u32,
    /// Tool name as dispatched.
    pub tool: String,
    /// Hex `RequestHash` fingerprint (diagnostic; lets a client correlate).
    pub request_hash: String,
    /// The `generation` of the witnessed (unchanged) `ProjectEvidence`.
    pub evidence_generation: u64,
}

/// Lenient typed reader for the `outcome_class` under [`RESULT_STATUS_META_KEY`].
///
/// Two writers produce that key with different shapes — [`ResultStatus`]'s
/// two fields and the wider edit-tools payload (`status`, `operations`) — so
/// this reads ONLY `outcome_class` and tolerates every other field.
/// Observation: the key's value on `meta`. Emits `None` ("unobservable",
/// never a default class) when the meta, the key, or an `outcome_class` in
/// the enum's serde spelling is absent.
pub fn observed_outcome_class(meta: Option<&MetaObject>) -> Option<OutcomeClass> {
    #[derive(Deserialize)]
    struct OutcomeClassOnly {
        outcome_class: OutcomeClass,
    }
    let value = meta?.0.get(RESULT_STATUS_META_KEY)?;
    serde_json::from_value::<OutcomeClassOnly>(value.clone())
        .ok()
        .map(|view| view.outcome_class)
}

/// HTTP response header carrying the daemon's selected-project evidence for a
/// proxied tool call (JSON-serialized [`ProjectEvidence`]). Out-of-band so the
/// human-readable body stays byte-identical for existing consumers.
pub const PROJECT_EVIDENCE_HEADER: &str = "x-symforge-project-evidence";

/// Machine-readable trust evidence identifying WHICH project (and which index
/// generation / load source) actually served a tool response (Task 7). Built by
/// the daemon from the resolved per-call runtime, or locally from the bound
/// index; attached to statused tool results under
/// [`PROJECT_EVIDENCE_META_KEY`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEvidence {
    pub project_id: String,
    pub project_name: String,
    pub canonical_root: Option<String>,
    pub generation: u64,
    pub index_state: String,
    /// SF-DOG-04 headline from the same publication as `index_state`
    /// (`Ready (stale)` when freshness is degraded). Empty from a daemon that
    /// predates the field.
    #[serde(default)]
    pub trust: String,
    pub load_source: String,
    pub index_files: usize,
    pub index_symbols: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_because: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets_warning: Option<String>,
    /// Changed paths not yet published, as counted for this answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_changes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freshness: Option<AnswerFreshness>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerFreshnessState {
    Current,
    Unconfirmed,
    SnapshotOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerFreshness {
    pub state: AnswerFreshnessState,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl AnswerFreshness {
    pub(crate) fn snapshot_only() -> Self {
        Self {
            state: AnswerFreshnessState::SnapshotOnly,
            scope: "publication".to_owned(),
            reason: Some("working_tree_unchecked".to_owned()),
        }
    }
}

/// Match a daemon receipt to a project selector without turning an ID/name
/// collision into authority for the wrong project. Omission accepts the
/// daemon session's active project; canonical IDs keep the daemon's ID-first
/// resolution rule.
pub fn project_evidence_matches_selector(
    evidence: &ProjectEvidence,
    selector: Option<&str>,
) -> bool {
    let Some(root) = evidence.canonical_root.as_deref() else {
        return false;
    };
    let computed = crate::daemon::project_key(std::path::Path::new(root));
    if computed != evidence.project_id {
        return false;
    }
    let Some(selector) = selector.filter(|value| !value.trim().is_empty()) else {
        return true;
    };
    if selector.starts_with("project-v1-") {
        evidence.project_id == selector
    } else {
        evidence.project_id == selector || evidence.project_name == selector
    }
}

#[derive(Default)]
struct ResponseEvidence {
    project: Option<ProjectEvidence>,
    projects: Vec<ProjectEvidence>,
}

tokio::task_local! {
    /// Selected-project evidence for the tool call currently being rendered.
    /// Scoped once per `tools/call` dispatch by [`with_project_evidence_scope`],
    /// seeded with the LOCAL bound-project evidence, and overwritten by the
    /// daemon proxy layer when the daemon answered (the daemon's receipt names
    /// the project that actually served — which may be an explicitly routed
    /// sibling, not the local home). Same bound-to-the-future pattern as the
    /// D23 connection-surface task-local.
    static PROJECT_EVIDENCE: std::cell::RefCell<ResponseEvidence>;
}

/// Run one `tools/call` dispatch with the evidence slot bound.
pub async fn with_project_evidence_scope<F, T>(seed: Option<ProjectEvidence>, future: F) -> T
where
    F: Future<Output = T>,
{
    PROJECT_EVIDENCE
        .scope(
            std::cell::RefCell::new(ResponseEvidence {
                project: seed,
                projects: Vec::new(),
            }),
            future,
        )
        .await
}

/// Overwrite the in-scope evidence with the daemon's receipt for this call.
/// No-op outside a dispatch scope (direct unit-test calls, hook paths).
pub fn record_project_evidence(evidence: ProjectEvidence) {
    let _ = PROJECT_EVIDENCE.try_with(|cell| {
        *cell.borrow_mut() = ResponseEvidence {
            project: Some(evidence),
            projects: Vec::new(),
        };
    });
}

pub(crate) fn record_project_evidence_set(projects: Vec<ProjectEvidence>) {
    let _ = PROJECT_EVIDENCE.try_with(|cell| {
        *cell.borrow_mut() = ResponseEvidence {
            project: None,
            projects,
        };
    });
}

pub(crate) fn current_project_evidence_set() -> Vec<ProjectEvidence> {
    PROJECT_EVIDENCE
        .try_with(|cell| cell.borrow().projects.clone())
        .unwrap_or_default()
}

/// Move the in-scope evidence to the publication a `status` or `health` body
/// was rendered from, which can be newer than the one the call was seeded with,
/// so `structuredContent` and the daemon receipt carry the secrets headline the
/// body led with. A call seeded before the index had a root names no project,
/// so it takes the rendered one. No-op outside a dispatch scope or for another
/// project.
pub fn record_rendered_evidence(rendered: ProjectEvidence) {
    let _ = PROJECT_EVIDENCE.try_with(|cell| {
        if let Some(evidence) = cell.borrow_mut().project.as_mut()
            && (evidence.project_id == rendered.project_id
                || (evidence.project_id == super::repeat::UNBOUND_PROJECT_ID
                    && evidence.canonical_root.is_none()))
        {
            *evidence = ProjectEvidence {
                project_name: std::mem::take(&mut evidence.project_name),
                canonical_root: evidence.canonical_root.take().or(rendered.canonical_root),
                pending_changes: evidence.pending_changes,
                ..rendered
            };
        }
    });
}

/// Put the count of unpublished paths an answer saw on the in-scope
/// evidence, which is what `structuredContent` copies. Zero is left out.
pub fn record_pending_changes(count: usize) {
    let _ = PROJECT_EVIDENCE.try_with(|cell| {
        if let Some(evidence) = cell.borrow_mut().project.as_mut() {
            evidence.pending_changes = (count > 0).then_some(count);
        }
    });
}

pub(crate) fn pending_changes_in(meta: Option<&MetaObject>) -> usize {
    let Some(meta) = meta else { return 0 };
    let count = |evidence: &serde_json::Value| evidence.get("pending_changes")?.as_u64();
    let total: u64 = match meta
        .0
        .get(PROJECT_EVIDENCE_SET_META_KEY)
        .and_then(serde_json::Value::as_array)
    {
        Some(set) => set.iter().filter_map(count).sum(),
        None => meta
            .0
            .get(PROJECT_EVIDENCE_META_KEY)
            .and_then(count)
            .unwrap_or(0),
    };
    total as usize
}

pub(crate) fn set_pending_changes(meta: &mut Option<MetaObject>, count: usize) {
    if let Some(evidence) = meta
        .as_mut()
        .and_then(|meta| meta.0.get_mut(PROJECT_EVIDENCE_META_KEY))
        .and_then(serde_json::Value::as_object_mut)
    {
        evidence.insert("pending_changes".to_owned(), count.into());
    }
}

/// Stamp each in-scope evidence entry with its own project's unpublished count.
pub(crate) fn record_pending_by_project(counts: &[(String, usize)]) {
    let _ = PROJECT_EVIDENCE.try_with(|cell| {
        let mut evidence = cell.borrow_mut();
        let ResponseEvidence { project, projects } = &mut *evidence;
        for entry in project.iter_mut().chain(projects) {
            if let Some((_, count)) = counts.iter().find(|(id, _)| *id == entry.project_id) {
                entry.pending_changes = (*count > 0).then_some(*count);
            }
        }
    });
}

/// Clear any previously seeded or recorded evidence in the current dispatch.
///
/// A routed call uses this before crossing into another project so a missing,
/// malformed, or failed daemon receipt cannot fall back to the adapter's home
/// evidence and mislabel the response.
pub fn clear_project_evidence() {
    let _ = PROJECT_EVIDENCE.try_with(|cell| *cell.borrow_mut() = ResponseEvidence::default());
}

/// Evidence for the response currently being built, if a dispatch scope is
/// active and populated.
pub fn current_project_evidence() -> Option<ProjectEvidence> {
    PROJECT_EVIDENCE
        .try_with(|cell| cell.borrow().project.clone())
        .ok()
        .flatten()
}

/// HTTP response header carrying a proxied read tool's [`ReadOutcome`]
/// (JSON). Out-of-band so the body stays byte-identical, exactly like
/// [`PROJECT_EVIDENCE_HEADER`].
pub const READ_OUTCOME_HEADER: &str = "x-symforge-read-outcome";

/// The outcome a read tool decided while producing its answer, from typed
/// state (index readiness, file presence, selector resolution) rather than from
/// the rendered text, which raw file content can imitate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadOutcome {
    Found,
    /// A search or listing that ran and matched nothing.
    Empty,
    NotFound,
    Ambiguous,
    InvalidRequest,
    /// The index could not serve; `retryable` when a load or refresh is under
    /// way and the same read can succeed shortly.
    Unavailable {
        retryable: bool,
    },
}

impl ReadOutcome {
    /// The outcome of an answer already typed as a class (a facade's own
    /// status). An internal failure carries no retry evidence here.
    pub fn from_class(class: OutcomeClass) -> Self {
        match class {
            OutcomeClass::Found => Self::Found,
            OutcomeClass::EmptyResult => Self::Empty,
            OutcomeClass::NotFound => Self::NotFound,
            OutcomeClass::Ambiguous => Self::Ambiguous,
            OutcomeClass::InvalidRequest => Self::InvalidRequest,
            OutcomeClass::InternalFailure => Self::Unavailable { retryable: false },
        }
    }

    pub fn class(self) -> OutcomeClass {
        match self {
            Self::Found => OutcomeClass::Found,
            Self::Empty => OutcomeClass::EmptyResult,
            Self::NotFound => OutcomeClass::NotFound,
            Self::Ambiguous => OutcomeClass::Ambiguous,
            Self::InvalidRequest => OutcomeClass::InvalidRequest,
            Self::Unavailable { .. } => OutcomeClass::InternalFailure,
        }
    }
}

tokio::task_local! {
    /// The typed outcome of the read currently being answered. Bound per read by
    /// [`with_read_outcome_scope`]; written by the read tool at the point it
    /// decides, or by the daemon proxy from [`READ_OUTCOME_HEADER`].
    static READ_OUTCOME: std::cell::RefCell<Option<ReadOutcome>>;
}

/// Run one read with an empty outcome slot and return what it recorded.
/// `None` means the handler recorded no typed outcome; covered proxy tools and
/// their callers must fail closed rather than classify the rendered body.
pub async fn with_read_outcome_scope<F>(future: F) -> (F::Output, Option<ReadOutcome>)
where
    F: Future,
{
    READ_OUTCOME
        .scope(std::cell::RefCell::new(None), async {
            let output = future.await;
            let outcome = READ_OUTCOME.with(|cell| *cell.borrow());
            (output, outcome)
        })
        .await
}

/// [`with_read_outcome_scope`] that also hands the outcome to the enclosing
/// scope, so the `call_tool` seam sees the outcome a statused tool decided.
pub async fn read_with_outcome<F>(future: F) -> (F::Output, Option<ReadOutcome>)
where
    F: Future,
{
    let (output, outcome) = with_read_outcome_scope(future).await;
    if let Some(outcome) = outcome {
        record_read_outcome(outcome);
    }
    (output, outcome)
}

/// Record the typed outcome of the current read. No-op outside a scope.
pub fn record_read_outcome(outcome: ReadOutcome) {
    let _ = READ_OUTCOME.try_with(|cell| *cell.borrow_mut() = Some(outcome));
}

/// FR-319 (spec 025): central evidence attachment at the trait-boundary seam.
///
/// Called on every `tools/call` and `resources/read` result AFTER the router /
/// resource renderer returns. Single-writer rule: if the statused path
/// (`into_call_tool_result`) already wrote [`PROJECT_EVIDENCE_META_KEY`], the
/// result stays byte-identical. Otherwise the in-scope evidence is attached.
/// When no trustworthy evidence is available, attach the explicit marker
/// `{"bound": false, "reason": "project_evidence_unavailable"}`. This is
/// distinct from the full `project_id: "unbound"` evidence emitted when the
/// local adapter is observed but has no repository root.
pub fn attach_project_evidence_meta(meta: &mut Option<MetaObject>) {
    attach_project_evidence_set_meta(meta, &current_project_evidence_set());
    let meta = meta.get_or_insert_with(|| MetaObject(JsonObject::new()));
    if meta.0.contains_key(PROJECT_EVIDENCE_META_KEY) {
        return;
    }
    let value = match current_project_evidence().map(|e| serde_json::to_value(&e)) {
        Some(Ok(value)) => value,
        // Missing/cleared (or unserializable — cannot happen for
        // ProjectEvidence): disclose loudly rather than omitting the key or
        // mislabeling the state as an observed local-unbound workspace.
        _ => serde_json::json!({
            "bound": false,
            "reason": "project_evidence_unavailable",
        }),
    };
    meta.0.insert(PROJECT_EVIDENCE_META_KEY.to_string(), value);
}

pub(crate) fn attach_project_evidence_set_meta(
    meta: &mut Option<MetaObject>,
    evidence: &[ProjectEvidence],
) {
    if !evidence.is_empty()
        && let Ok(value) = serde_json::to_value(evidence)
    {
        meta.get_or_insert_with(|| MetaObject(JsonObject::new()))
            .0
            .insert(PROJECT_EVIDENCE_SET_META_KEY.to_owned(), value);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultStatus {
    pub contract_version: u8,
    pub outcome_class: OutcomeClass,
}

impl ResultStatus {
    pub const fn new(outcome_class: OutcomeClass) -> Self {
        Self {
            contract_version: RESULT_STATUS_CONTRACT_VERSION,
            outcome_class,
        }
    }

    /// Mutation exit: `isError` is true for every outcome except `Found`.
    ///
    /// Reads keep [`Self::into_call_tool_result`], where an empty or not-found
    /// result is still a successful query. A mutation that found nothing to
    /// change performed no change, and hosts that keep only `isError` +
    /// content must not see it as success.
    pub fn into_mutation_call_tool_result(self, human_text: impl Into<String>) -> CallToolResult {
        let is_error = !matches!(self.outcome_class, OutcomeClass::Found);
        self.into_call_tool_result_with(human_text, is_error)
    }

    pub fn into_call_tool_result(self, human_text: impl Into<String>) -> CallToolResult {
        let is_error = self.outcome_class.is_error();
        self.into_call_tool_result_with(human_text, is_error)
    }

    fn into_call_tool_result_with(
        self,
        human_text: impl Into<String>,
        is_error: bool,
    ) -> CallToolResult {
        let mut meta = JsonObject::new();
        meta.insert(
            RESULT_STATUS_META_KEY.to_string(),
            serde_json::to_value(self).expect("ResultStatus must serialize to JSON"),
        );
        // Task 7: attach the selected-project trust evidence for this call —
        // the daemon receipt when a proxy answered, else the local bound
        // project. Absent outside a dispatch scope (direct unit calls).
        if let Some(evidence) = current_project_evidence()
            && let Ok(value) = serde_json::to_value(&evidence)
        {
            meta.insert(PROJECT_EVIDENCE_META_KEY.to_string(), value);
        }

        if let Some(withheld) = crate::protocol::withheld::take_pending_withheld()
            && let Ok(value) = serde_json::to_value(&withheld)
        {
            meta.insert(
                crate::protocol::withheld::WITHHELD_META_KEY.to_string(),
                value,
            );
        }

        let content = vec![ContentBlock::text(human_text.into())];
        let result = if is_error {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        };
        result.with_meta(Some(MetaObject(meta)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rendered_evidence_requires_the_same_project() {
        let evidence = ProjectEvidence {
            project_id: "repo".to_string(),
            project_name: "repo".to_string(),
            canonical_root: None,
            generation: 1,
            index_state: "ready".to_string(),
            trust: "Ready".to_string(),
            load_source: "memory".to_string(),
            index_files: 1,
            index_symbols: 1,
            stale_because: None,
            secrets_warning: Some("original warning".to_string()),
            pending_changes: None,
            freshness: None,
        };
        with_project_evidence_scope(Some(evidence.clone()), async move {
            record_rendered_evidence(ProjectEvidence {
                project_id: "other".to_string(),
                secrets_warning: Some("other warning".to_string()),
                ..evidence.clone()
            });
            assert_eq!(current_project_evidence().as_ref(), Some(&evidence));

            for (generation, warning) in [(2, Some("current warning")), (3, None)] {
                let rendered = ProjectEvidence {
                    generation,
                    secrets_warning: warning.map(str::to_string),
                    ..evidence.clone()
                };
                record_rendered_evidence(rendered.clone());
                assert_eq!(current_project_evidence(), Some(rendered));
            }

            record_pending_changes(0);
            assert_eq!(
                current_project_evidence().and_then(|e| e.pending_changes),
                None
            );
            record_pending_changes(3);
            record_rendered_evidence(evidence.clone());
            assert_eq!(
                current_project_evidence().and_then(|e| e.pending_changes),
                Some(3),
                "the render keeps the count the call recorded"
            );
        })
        .await;
    }

    #[test]
    fn project_evidence_selector_matching_preserves_nonblank_whitespace() {
        let root = std::path::Path::new("/work/repo");
        let evidence = ProjectEvidence {
            project_id: crate::daemon::project_key(root),
            project_name: "repo".to_string(),
            canonical_root: Some(root.display().to_string()),
            generation: 1,
            index_state: "ready".to_string(),
            trust: "Ready".to_string(),
            load_source: "memory".to_string(),
            index_files: 1,
            index_symbols: 1,
            stale_because: None,
            secrets_warning: None,
            pending_changes: None,
            freshness: None,
        };

        assert!(project_evidence_matches_selector(&evidence, Some("repo")));
        assert!(
            !project_evidence_matches_selector(&evidence, Some("repo ")),
            "a legal trailing space must not be normalized onto another project name"
        );
        assert!(project_evidence_matches_selector(&evidence, Some("   ")));
    }

    /// Feature 032: two writers produce `symforge/result_status` with
    /// different shapes — `ResultStatus`'s two fields and the wider edit-tools
    /// object (`status`, `operations`). The repeat seam reads ONLY
    /// `outcome_class` and must tolerate every other field; anything it cannot
    /// read is "unobservable", never a guess.
    #[test]
    fn observed_outcome_class_reads_only_outcome_class_and_tolerates_unknown_fields() {
        fn meta_with(value: serde_json::Value) -> MetaObject {
            let mut meta = JsonObject::new();
            meta.insert(RESULT_STATUS_META_KEY.to_string(), value);
            MetaObject(meta)
        }

        // Writer 1: the two-field `ResultStatus` shape, as actually emitted.
        let statused = ResultStatus::new(OutcomeClass::EmptyResult).into_call_tool_result("x");
        assert_eq!(
            observed_outcome_class(statused.meta.as_ref()),
            Some(OutcomeClass::EmptyResult)
        );

        // Writer 2: the wider edit-tools shape (`edit_tools::statused_edit_tool_result`).
        let wider = meta_with(serde_json::json!({
            "contract_version": 1,
            "outcome_class": "internal_failure",
            "status": "failed",
            "operations": [
                { "operation_index": 0, "status": "failed", "outcome_class": "internal_failure" }
            ],
        }));
        assert_eq!(
            observed_outcome_class(Some(&wider)),
            Some(OutcomeClass::InternalFailure)
        );

        // Unobservable: no meta, no key, malformed value, unknown spelling,
        // missing field — every one reads as `None`, never as a default class.
        assert_eq!(observed_outcome_class(None), None);
        assert_eq!(
            observed_outcome_class(Some(&MetaObject(JsonObject::new()))),
            None
        );
        assert_eq!(
            observed_outcome_class(Some(&meta_with(serde_json::json!("found")))),
            None
        );
        assert_eq!(
            observed_outcome_class(Some(&meta_with(serde_json::json!({
                "contract_version": 1,
                "outcome_class": "FOUND",
            })))),
            None,
            "the enum's real serde spelling is snake_case; anything else is unobservable"
        );
        assert_eq!(
            observed_outcome_class(Some(&meta_with(
                serde_json::json!({ "contract_version": 1 })
            ))),
            None
        );
    }
}

//! Pure-Rust Python 3.14-subset Code Mode sandbox (`monty` + `monty-types`).
//!
//! Exposes read-only repository intelligence queries over `CodeReadBackend`,
//! compiling cleanly behind `feature = "server"` with zero C/C++ or JS/V8
//! dependencies and zero filesystem/network egress.

pub mod backend;
pub mod catalog;
pub mod lean;
pub(crate) mod read_routes;
pub mod runner;
pub mod value;

use std::path::PathBuf;
use std::time::Duration;

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};

use crate::protocol::result_status::OutcomeClass;

pub use backend::{
    CodeBackendError, CodeReadBackend, CodeReadCompleteness, CodeReadResult, DaemonCodeBackend,
    DaemonCodeQueryRequest, DaemonCodeQueryResponse, LocalCodeBackend, SourceReceipt,
    WithheldFileEntry, WithheldReason, execute_op_on_generation,
};
pub(crate) use backend::{
    confirm_pinned_paths, execute_op_on_generation_until, is_exact_read, is_search_read,
    read_noting_pending,
};
pub use catalog::{
    CODE_READ_OPS, CODE_TOOL_OPS, CodeReadOp, CodeToolOp, render_idioms, render_stubs,
    render_stubs_filtered, render_tool_stubs,
};
pub use runner::{CodeModeRunner, execute_script};

/// Default maximum total interpreter CPU/wall feed time per script execution (10s).
pub const DEFAULT_MAX_FEED_DURATION: Duration = Duration::from_secs(10);
/// Hard ceiling on interpreter feed duration (30s).
pub const MAX_FEED_DURATION_CEILING: Duration = Duration::from_secs(30);
/// Default interpreter memory cap (64 MiB).
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;
/// Hard ceiling on interpreter memory cap (256 MiB).
pub const MAX_MEMORY_BYTES_CEILING: usize = 256 * 1024 * 1024;
/// Default recursion depth cap (safe on standard OS worker stacks without `stacker`).
pub const DEFAULT_MAX_RECURSION_DEPTH: usize = 150;
/// Hard ceiling on recursion depth.
pub const MAX_RECURSION_DEPTH_CEILING: usize = 200;
/// Default maximum host query invocations per script execution.
pub const DEFAULT_MAX_HOST_CALLS: usize = 64;
/// Hard ceiling on host query invocations per script execution.
pub const MAX_HOST_CALLS_CEILING: usize = 256;
/// Default maximum inline UTF-8 characters before spilling full output to disk.
pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 32_000;
/// Hard ceiling on inline UTF-8 characters (256 Ki chars).
pub const MAX_OUTPUT_CHARS_CEILING: usize = 256 * 1024;
/// Default time one execution may spend waiting for a loading index.
pub const DEFAULT_READY_WAIT: Duration = Duration::ZERO;
/// Hard ceiling on the per-execution index readiness wait.
pub const READY_WAIT_CEILING: Duration = Duration::from_secs(10);

/// Resource limits enforced on a single stateless `CodeModeRunner` invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeModeLimits {
    pub max_feed_duration: Duration,
    pub max_memory_bytes: usize,
    pub max_recursion_depth: usize,
    pub max_host_calls: usize,
    pub max_output_chars: usize,
    /// Whether oversized outputs may spill full JSON payloads to local temp files.
    /// True for CLI and local stdio MCP; false on shared/HTTP MCP transports.
    pub allow_spill_files: bool,
    pub lean_output: bool,
    /// Total time one execution may spend retrying calls while the index loads.
    pub ready_wait: Duration,
}

impl Default for CodeModeLimits {
    fn default() -> Self {
        Self {
            max_feed_duration: DEFAULT_MAX_FEED_DURATION,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_recursion_depth: DEFAULT_MAX_RECURSION_DEPTH,
            max_host_calls: DEFAULT_MAX_HOST_CALLS,
            max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
            allow_spill_files: true,
            lean_output: false,
            ready_wait: DEFAULT_READY_WAIT,
        }
    }
}

impl CodeModeLimits {
    /// Clamps caller-supplied overrides to hard ceilings and non-zero floors.
    #[must_use]
    pub fn clamped(self) -> Self {
        let max_feed_duration = self
            .max_feed_duration
            .clamp(Duration::from_millis(1), MAX_FEED_DURATION_CEILING);
        Self {
            max_feed_duration,
            max_memory_bytes: self
                .max_memory_bytes
                .clamp(64 * 1024, MAX_MEMORY_BYTES_CEILING),
            max_recursion_depth: self
                .max_recursion_depth
                .clamp(8, MAX_RECURSION_DEPTH_CEILING),
            max_host_calls: self.max_host_calls.clamp(1, MAX_HOST_CALLS_CEILING),
            max_output_chars: self.max_output_chars.clamp(256, MAX_OUTPUT_CHARS_CEILING),
            allow_spill_files: self.allow_spill_files,
            lean_output: self.lean_output,
            ready_wait: self
                .ready_wait
                .min(READY_WAIT_CEILING)
                .min(max_feed_duration),
        }
    }
}

/// Input to a stateless script execution.
#[derive(Debug, Clone)]
pub struct ExecuteRequest {
    pub code: String,
    pub limits: CodeModeLimits,
    /// Optional custom spill directory (defaults to `std::env::temp_dir()`).
    pub spill_dir: Option<PathBuf>,
}

impl ExecuteRequest {
    #[must_use]
    pub fn new(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            limits: CodeModeLimits::default(),
            spill_dir: None,
        }
    }
}

/// Execution status tag in the JSON envelope returned by `symforge code run` and `code_execute`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecuteStatus {
    Ok,
    Error,
}

/// Structured error details when a script fails at syntax, runtime, or resource-limit enforcement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecuteErrorInfo {
    pub kind: String,
    pub exception_type: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traceback: Option<String>,
}

/// One incomplete or refused host call. The index is one-based in host-call order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeReadNotice {
    pub call: usize,
    pub op: CodeReadOp,
    #[serde(flatten)]
    pub completeness: CodeReadCompleteness,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld: Vec<crate::protocol::withheld::WithheldMeta>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub omitted_rows_each: bool,
    #[serde(default, skip_serializing_if = "no_more_calls")]
    pub more_calls: usize,
}

fn no_more_calls(count: &usize) -> bool {
    *count == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeReadReceipt {
    pub call: usize,
    pub op: CodeReadOp,
    #[serde(flatten)]
    pub receipt: SourceReceipt,
}

/// Structured JSON outcome of one `CodeModeRunner` execution.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ExecuteOutcome {
    pub status: ExecuteStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    pub stdout: String,
    pub calls: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<CodeReadNotice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipts: Vec<CodeReadReceipt>,
    pub duration_ms: u64,
    pub output_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spill_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ExecuteErrorInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<serde_json::Value>,
    #[serde(skip)]
    pub failed_calls: usize,
    #[serde(skip)]
    pub missed_calls: usize,
    #[serde(skip)]
    pub failure_kinds: Vec<String>,
    #[serde(skip)]
    pub lean_text: Option<String>,
}

impl ExecuteOutcome {
    /// Wire status: a completed script whose host operations all failed with an
    /// error class must not serialize as `"status":"ok"`.
    #[must_use]
    pub fn wire_status(&self) -> ExecuteStatus {
        if self.status == ExecuteStatus::Ok && self.outcome_class().is_error() {
            ExecuteStatus::Error
        } else {
            self.status
        }
    }

    pub(crate) fn common_project_evidence(
        &self,
    ) -> Option<crate::protocol::result_status::ProjectEvidence> {
        let mut sources = self.receipts.iter().filter_map(|row| row.receipt.project());
        let first = sources.next()?;
        let root = first.canonical_root.as_deref()?;
        if !crate::protocol::result_status::project_evidence_matches_selector(first, None) {
            return None;
        }
        let mut common = first.clone();
        for source in sources {
            if source.canonical_root.as_deref() != Some(root)
                || source.generation != first.generation
                || source.project_id != first.project_id
            {
                return None;
            }
            if source.freshness != first.freshness {
                common.freshness = None;
            }
        }
        Some(common)
    }

    #[must_use]
    pub fn outcome_class(&self) -> OutcomeClass {
        match self.status {
            ExecuteStatus::Ok
                if self.calls > 0 && self.failed_calls + self.missed_calls >= self.calls =>
            {
                let all_failed = self.failed_calls >= self.calls;
                self.failure_kinds
                    .iter()
                    .map(|kind| failure_class(kind))
                    .filter(|class| {
                        all_failed
                            || matches!(
                                class,
                                OutcomeClass::NotFound
                                    | OutcomeClass::EmptyResult
                                    | OutcomeClass::Ambiguous
                            )
                    })
                    .max_by_key(|class| failure_rank(*class))
                    .unwrap_or(if all_failed {
                        OutcomeClass::InternalFailure
                    } else {
                        OutcomeClass::EmptyResult
                    })
            }
            ExecuteStatus::Ok => OutcomeClass::Found,
            ExecuteStatus::Error
                if self
                    .error
                    .as_ref()
                    .is_some_and(|error| error.kind == runner::DAEMON_TRANSPORT) =>
            {
                OutcomeClass::InternalFailure
            }
            ExecuteStatus::Error => OutcomeClass::InvalidRequest,
        }
    }
}

impl Serialize for ExecuteOutcome {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("ExecuteOutcome", 14)?;
        state.serialize_field("status", &self.wire_status())?;
        if let Some(value) = &self.value {
            state.serialize_field("value", value)?;
        }
        state.serialize_field("stdout", &self.stdout)?;
        state.serialize_field("calls", &self.calls)?;
        if !self.notices.is_empty() {
            state.serialize_field("notices", &self.notices)?;
        }
        if !self.receipts.is_empty() {
            state.serialize_field("receipts", &self.receipts)?;
        }
        state.serialize_field("duration_ms", &self.duration_ms)?;
        state.serialize_field("output_bytes", &self.output_bytes)?;
        if let Some(truncated) = &self.truncated {
            state.serialize_field("truncated", truncated)?;
        }
        if let Some(spill_path) = &self.spill_path {
            state.serialize_field("spill_path", spill_path)?;
        }
        if let Some(total_bytes) = &self.total_bytes {
            state.serialize_field("total_bytes", total_bytes)?;
        }
        if let Some(error) = &self.error {
            state.serialize_field("error", error)?;
        }
        if !self.notes.is_empty() {
            state.serialize_field("notes", &self.notes)?;
        }
        if let Some(partial) = &self.partial {
            state.serialize_field("partial", partial)?;
        }
        state.end()
    }
}

fn failure_class(kind: &str) -> OutcomeClass {
    match kind {
        "not_found" => OutcomeClass::NotFound,
        runner::EMPTY_RESULT => OutcomeClass::EmptyResult,
        "ambiguous_symbol" | "incomplete" => OutcomeClass::Ambiguous,
        "invalid_request" | "invalid_path" | "policy_withheld" | runner::NOT_AVAILABLE => {
            OutcomeClass::InvalidRequest
        }
        _ => OutcomeClass::InternalFailure,
    }
}

fn failure_rank(class: OutcomeClass) -> u8 {
    match class {
        OutcomeClass::InternalFailure => 4,
        OutcomeClass::InvalidRequest => 3,
        OutcomeClass::Ambiguous => 2,
        OutcomeClass::NotFound => 1,
        _ => 0,
    }
}

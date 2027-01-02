//! Stateless pure-Rust `MontyRepl` execution driver with capability containment,
//! resource enforcement, host-call counting, and lossless output spilling.

use crate::live_index::store::CATCHING_UP;
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use monty::{MontyRepl, ReplProgress, ReplStartError};
use monty_types::{
    CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, NameLookupResult,
    NamedValues, OsPolicy, PrintWriter, ResourceLimits, ResourceTracker, SleepMode,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use super::backend::{CodeBackendError, CodeReadBackend};
use super::catalog::{CodeReadOp, CodeToolOp};
use super::lean::{render_lean, render_lean_with_stdout};
use super::value::{drop_json_iteratively, json_to_monty, kwargs_to_json_object, monty_to_json};
use super::{CodeModeLimits, ExecuteErrorInfo, ExecuteOutcome, ExecuteRequest, ExecuteStatus};

/// Maximum spill files retained per process before evicting the oldest.
const MAX_RETAINED_SPILL_FILES: usize = 32;

static SPILL_RING: LazyLock<Mutex<VecDeque<PathBuf>>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(MAX_RETAINED_SPILL_FILES)));
/// Stateless Code Mode runner holding default limits.
#[derive(Debug, Clone, Default)]
pub struct CodeModeRunner {
    limits: CodeModeLimits,
}

impl CodeModeRunner {
    #[must_use]
    pub fn new(limits: CodeModeLimits) -> Self {
        Self {
            limits: limits.clamped(),
        }
    }

    #[must_use]
    pub fn limits(&self) -> CodeModeLimits {
        self.limits
    }

    pub fn execute(&self, code: &str, backend: &dyn CodeReadBackend) -> ExecuteOutcome {
        execute_script(
            &ExecuteRequest {
                code: code.to_owned(),
                limits: self.limits,
                spill_dir: None,
            },
            backend,
        )
    }

    pub fn execute_with_tools(
        &self,
        code: &str,
        backend: &dyn CodeReadBackend,
        tool_backend: &dyn CodeToolBackend,
    ) -> ExecuteOutcome {
        execute_script_with_tools(
            &ExecuteRequest {
                code: code.to_owned(),
                limits: self.limits,
                spill_dir: None,
            },
            backend,
            tool_backend,
        )
    }
}

fn read_receipt_project(receipts: &[super::CodeReadReceipt], call: usize) -> Option<&str> {
    receipts
        .iter()
        .find(|receipt| receipt.call == call)?
        .receipt
        .project()
        .map(|project| project.project_id.as_str())
}

/// Executes one Python snippet inside a fresh, zero-egress `MontyRepl`.
pub fn execute_script(request: &ExecuteRequest, backend: &dyn CodeReadBackend) -> ExecuteOutcome {
    execute_script_with_tools(request, backend, &UnavailableCodeToolBackend)
}

#[derive(Debug)]
pub struct CodeToolResult {
    pub value: Value,
    pub invalidate_generation: bool,
    pub rebinds_project: bool,
    pub notes: Vec<String>,
}

pub trait CodeToolBackend: Send + Sync {
    fn supports_tools(&self) -> bool {
        false
    }

    fn empty_index_note(&self) -> Option<&'static str> {
        None
    }

    fn execute_tool(
        &self,
        op: CodeToolOp,
        kwargs: Map<String, Value>,
        deadline: Instant,
    ) -> Result<CodeToolResult, CodeBackendError>;
}

struct UnavailableCodeToolBackend;

impl CodeToolBackend for UnavailableCodeToolBackend {
    fn execute_tool(
        &self,
        op: CodeToolOp,
        _kwargs: Map<String, Value>,
        _deadline: Instant,
    ) -> Result<CodeToolResult, CodeBackendError> {
        Err(CodeBackendError::refusal(
            "not_available",
            format!("{} requires an MCP server request context", op.as_str()),
        ))
    }
}

pub fn execute_script_with_tools(
    request: &ExecuteRequest,
    backend: &dyn CodeReadBackend,
    tool_backend: &dyn CodeToolBackend,
) -> ExecuteOutcome {
    let limits = request.limits.clamped();
    let mut notices = Vec::new();
    let mut trail = Trail::new(limits.ready_wait);
    let mut outcome =
        execute_script_inner(request, backend, tool_backend, &mut notices, &mut trail);
    outcome.notices = notices;
    if (trail.failure_kinds.iter().any(|kind| kind == "index_empty")
        || trail
            .notes
            .iter()
            .any(|note| note.text.starts_with(super::backend::NO_FILES_INDEXED)))
        && let Some(hint) = tool_backend.empty_index_note()
    {
        trail.note_action(hint);
    }
    trail.finish(&mut outcome, &limits);
    outcome
}

const MAX_NOTE_LINES: usize = 10;
const MAX_NOTE_CHARS: usize = 240;
const NOTE_TAIL_CHARS: usize = 60;
const READY_POLL: Duration = Duration::from_millis(200);
const INDEX_LOADING: &str = "index_loading";
pub(crate) const EMPTY_RESULT: &str = "empty_result";
pub(crate) const NOT_AVAILABLE: &str = "not_available";
pub(crate) const DAEMON_TRANSPORT: &str = "daemon_transport";
const DAEMON_TRANSPORT_PREFIX: &str = "daemon_transport: ";

struct CallNote {
    call: usize,
    op: &'static str,
    more: usize,
    others: Vec<&'static str>,
    text: String,
}

struct Trail {
    notes: Vec<CallNote>,
    receipts: Vec<super::CodeReadReceipt>,
    loose: Vec<String>,
    kept: Vec<(String, Value)>,
    kept_bytes: usize,
    skipped: Vec<String>,
    outside_calls: usize,
    failed_calls: usize,
    missed_calls: usize,
    failure_kinds: Vec<String>,
    ready_wait: Duration,
    ready_left: Duration,
}

impl Trail {
    fn new(ready_wait: Duration) -> Self {
        Self {
            notes: Vec::new(),
            receipts: Vec::new(),
            loose: Vec::new(),
            kept: Vec::new(),
            kept_bytes: 0,
            skipped: Vec::new(),
            outside_calls: 0,
            failed_calls: 0,
            missed_calls: 0,
            failure_kinds: Vec::new(),
            ready_wait,
            ready_left: ready_wait,
        }
    }

    fn fail_outside(&mut self, message: &str) {
        self.outside_calls += 1;
        self.failed_calls += 1;
        if !self.failure_kinds.iter().any(|seen| seen == NOT_AVAILABLE) {
            self.failure_kinds.push(NOT_AVAILABLE.to_owned());
        }
        if !self.loose.iter().any(|seen| seen == message) {
            self.loose.push(message.to_owned());
        }
    }

    fn note(&mut self, call: usize, op: &'static str, text: String) {
        // The catching-up count moves between calls; it is still one note.
        let catching_up = text.starts_with(CATCHING_UP);
        if let Some(seen) = self
            .notes
            .iter_mut()
            .find(|note| note.text == text || (catching_up && note.text.starts_with(CATCHING_UP)))
        {
            seen.text = text;
            seen.more += 1;
            if seen.op != op && !seen.others.contains(&op) {
                seen.others.push(op);
            }
        } else {
            self.notes.push(CallNote {
                call,
                op,
                more: 0,
                others: Vec::new(),
                text,
            });
        }
    }

    fn keep(&mut self, call: usize, op: CodeReadOp, value: &Value, budget: usize) {
        self.keep_named(call, op.as_str(), value, budget);
    }

    fn keep_named(&mut self, call: usize, name: &str, value: &Value, budget: usize) {
        let left = budget.saturating_sub(self.kept_bytes);
        let mut counter = ByteBudget { left };
        let kept = if serde_json::to_writer(&mut counter, value).is_ok() {
            self.kept_bytes += left - counter.left;
            value.clone()
        } else {
            Value::String(match value {
                Value::Array(rows) => format!("{} rows (not kept)", rows.len()),
                _ => "value not kept: over the size budget".to_owned(),
            })
        };
        self.kept.push((format!("call {call} {name}"), kept));
    }

    fn count_failure(&mut self, kind: &str) {
        self.failed_calls += 1;
        self.count_kind(kind);
    }

    fn count_kind(&mut self, kind: &str) {
        if !self.failure_kinds.iter().any(|seen| seen == kind) {
            self.failure_kinds.push(kind.to_owned());
        }
    }

    fn note_named(&mut self, call: usize, name: &str, text: String) {
        let line = format!("call {call} {name}: {text}");
        if !self.loose.iter().any(|seen| seen == &line) {
            self.loose.push(line);
        }
    }

    fn note_action(&mut self, action: &'static str) {
        if !self.loose.iter().any(|seen| seen == action) {
            self.loose.push(action.to_owned());
        }
    }

    fn fail(
        &mut self,
        call: usize,
        op: CodeReadOp,
        kind: &str,
        message: &str,
        budget: usize,
    ) -> Value {
        self.count_failure(kind);
        let text = match kind {
            INDEX_LOADING if self.ready_wait.is_zero() => {
                "index still loading; run the script again shortly (status shows progress)."
                    .to_owned()
            }
            INDEX_LOADING => format!(
                "index still loading after this script waited {} in total; run the script again shortly (status shows progress).",
                describe_wait(self.ready_wait - self.ready_left)
            ),
            "index_degraded" => format!("{message}; status shows details."),
            _ if message.starts_with(&format!("{kind}:")) => message.to_owned(),
            _ => format!("{kind}: {message}"),
        };
        self.note(call, op.as_str(), text);
        let value = failure_value(op, kind, message);
        self.keep(call, op, &value, budget);
        value
    }

    fn finish(self, outcome: &mut ExecuteOutcome, limits: &CodeModeLimits) {
        let mut lines: Vec<String> = self
            .notes
            .iter()
            .take(MAX_NOTE_LINES)
            .map(|note| {
                let also = note.others.join(", ");
                let more = match (note.more, also.is_empty()) {
                    (0, _) => String::new(),
                    (1, true) => " (+1 more call)".to_owned(),
                    (1, false) => format!(" (+1 more call, also {also})"),
                    (n, true) => format!(" (+{n} more calls)"),
                    (n, false) => format!(" (+{n} more calls, also {also})"),
                };
                format!("call {} {}{more}: {}", note.call, note.op, note.text)
            })
            .collect();
        let execution = std::mem::take(&mut outcome.notes);
        if self.notes.len() > MAX_NOTE_LINES {
            lines.push(format!("+{} more notes", self.notes.len() - MAX_NOTE_LINES));
        }
        lines.extend(self.loose);
        if !self.skipped.is_empty() {
            lines.push(skipped_calls_note(limits.max_host_calls, &self.skipped));
        }
        lines.extend(execution);
        outcome.notes = lines.into_iter().map(cap_note).collect();
        outcome.receipts = self.receipts;
        outcome.calls += self.outside_calls;
        outcome.failed_calls = self.failed_calls;
        outcome.missed_calls = self.missed_calls;
        outcome.failure_kinds = self.failure_kinds;
        if outcome.status == ExecuteStatus::Error {
            let timed_out = outcome
                .error
                .as_ref()
                .is_some_and(|error| error.kind == "timeout");
            if limits.lean_output {
                outcome.lean_text = Some(stopped_lean_text(
                    outcome,
                    if timed_out { &[] } else { &self.kept },
                ));
            }
            if timed_out {
                for (_, value) in self.kept {
                    drop_json_iteratively(value);
                }
            } else if !self.kept.is_empty() {
                outcome.partial = Some(Value::Object(self.kept.into_iter().collect()));
            }
        } else {
            for (_, value) in self.kept {
                drop_json_iteratively(value);
            }
            let failed = outcome.outcome_class().is_error();
            if let Some(text) = outcome.lean_text.as_mut() {
                if failed {
                    text.insert_str(
                        0,
                        "Error: host operation failed; the result below is unavailable.\n",
                    );
                }
                push_note_lines(text, &outcome.notes);
            }
        }
    }
}

struct ByteBudget {
    left: usize,
}

impl Write for ByteBudget {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.left {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        self.left -= buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn describe_wait(wait: Duration) -> String {
    if wait.subsec_millis() == 0 {
        format!("{} s", wait.as_secs())
    } else {
        format!("{} ms", wait.as_millis())
    }
}

enum Callable {
    Op(CodeReadOp),
    Alias(CodeReadOp),
    Tool(CodeToolOp),
    Outside(String),
}

fn callable(name: &str, include_tools: bool) -> Option<Callable> {
    if let Some(op) = CodeReadOp::from_name(name) {
        return Some(Callable::Op(op));
    }
    if let Some(op) = CodeReadOp::from_cli_name(name) {
        return Some(Callable::Alias(op));
    }
    if include_tools && let Some(op) = CodeToolOp::from_name(name) {
        return Some(Callable::Tool(op));
    }
    let known = crate::cli::init::SYMFORGE_TOOL_NAMES
        .iter()
        .any(|tool| tool.strip_prefix("mcp__symforge__") == Some(name));
    known.then(|| {
        Callable::Outside(
            match crate::protocol::surface_probe::route_outside_code_mode(name) {
                Some(route) => {
                    format!("{name} is not a code-mode function; {route} outside code_execute.")
                }
                None => format!(
                    "{name} is an MCP tool, not a code-mode function; call it outside code_execute."
                ),
            },
        )
    })
}

fn near_name_error(name: &str) -> Option<MontyException> {
    let mut names: Vec<&'static str> = super::catalog::CODE_READ_OPS
        .iter()
        .map(|desc| desc.name)
        .collect();
    names.extend(super::catalog::CODE_TOOL_OPS.iter().map(|desc| desc.name));
    let near = crate::protocol::tool_contract::did_you_mean(name, &names)?;
    Some(MontyException::new(
        ExcType::NameError,
        Some(format!(
            "name '{name}' is not defined; the code function is {near}"
        )),
    ))
}

fn failure_value(op: CodeReadOp, kind: &str, message: &str) -> Value {
    if op.descriptor().return_type.starts_with("list[") {
        json!([])
    } else {
        json!({"error": kind, "message": message})
    }
}

fn protocol_tool_name(op: CodeReadOp) -> &'static str {
    match op {
        CodeReadOp::FileContext => "get_file_context",
        CodeReadOp::FileContent => "get_file_content",
        CodeReadOp::RepoMap => "get_repo_map",
        CodeReadOp::SymbolContext => "get_symbol_context",
        _ => op.as_str(),
    }
}

fn value_result(value: &Value) -> ExtFunctionResult {
    match json_to_monty(value) {
        Ok(obj) => ExtFunctionResult::Return(obj),
        Err(err) => ExtFunctionResult::Error(err.into_monty_exception(None)),
    }
}

fn missed_kind(op: CodeReadOp, result: &super::CodeReadResult) -> Option<&'static str> {
    match &result.value {
        Value::Array(rows)
            if op == CodeReadOp::GetSymbol
                && !rows.is_empty()
                && rows.iter().any(|row| row["refusal"] == "invalid_request")
                && rows.iter().all(|row| row["refusal"].is_string()) =>
        {
            Some("invalid_request")
        }
        Value::Array(rows)
            if op == CodeReadOp::GetSymbol
                && !rows.is_empty()
                && rows.iter().all(|row| {
                    matches!(
                        row["refusal"].as_str(),
                        Some("not_found" | "incomplete" | "policy_withheld")
                    )
                }) =>
        {
            if rows.iter().all(|row| row["refusal"] == "not_found") {
                Some("not_found")
            } else {
                Some("incomplete")
            }
        }
        Value::Array(rows) if rows.is_empty() => Some(EMPTY_RESULT),
        _ if result
            .notes
            .iter()
            .any(|note| note.starts_with(super::backend::NO_FILES_INDEXED)) =>
        {
            Some(EMPTY_RESULT)
        }
        _ => None,
    }
}

const SUBJECT_ARGS: [&str; 5] = ["query", "terms", "name", "path", "line"];

fn same_request_shape(earlier: &Map<String, Value>, now: &Map<String, Value>) -> bool {
    earlier.len() == now.len()
        && earlier.iter().all(|(key, value)| {
            now.get(key)
                .is_some_and(|other| SUBJECT_ARGS.contains(&key.as_str()) || other == value)
        })
}

fn skipped_calls_note(max_host_calls: usize, skipped: &[String]) -> String {
    let first = max_host_calls + 1;
    let last = max_host_calls + skipped.len();
    let range = if first == last {
        format!("call {first}")
    } else {
        format!("calls {first}-{last}")
    };
    let mut counts: Vec<(String, usize)> = Vec::new();
    for op in skipped {
        match counts.iter_mut().find(|(seen, _)| seen == op) {
            Some((_, count)) => *count += 1,
            None => counts.push((op.clone(), 1)),
        }
    }
    let ops = counts
        .iter()
        .map(|(op, count)| format!("{op} x{count}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "max_host_calls={max_host_calls} reached: {range} ({ops}) did not run and returned [] or an error dict; split the work across scripts."
    )
}

pub(crate) const fn protected_note(text: &'static str) -> &'static str {
    assert!(
        text.len() <= MAX_NOTE_CHARS,
        "split the recovery action into complete notes"
    );
    text
}
fn cap_note(line: String) -> String {
    let chars = line.chars().count();
    if chars <= MAX_NOTE_CHARS {
        return line;
    }
    let head: String = line
        .chars()
        .take(MAX_NOTE_CHARS - NOTE_TAIL_CHARS)
        .collect();
    let tail: String = line.chars().skip(chars - NOTE_TAIL_CHARS).collect();
    format!("{head} ... {tail}")
}

fn push_note_lines(text: &mut String, notes: &[String]) {
    if notes.is_empty() {
        return;
    }
    text.push('\n');
    for note in notes {
        text.push_str("\nNote: ");
        text.push_str(note);
    }
}

fn stopped_lean_text(outcome: &ExecuteOutcome, kept: &[(String, Value)]) -> String {
    let mut text = String::from("Script stopped");
    if let Some(error) = &outcome.error {
        let headline = format!("{}: {}", error.exception_type, error.message);
        text.push_str(": ");
        text.push_str(&headline);
        if let Some(traceback) = &error.traceback {
            let traceback = traceback.trim_end();
            let traceback = traceback
                .strip_suffix(headline.as_str())
                .unwrap_or(traceback)
                .trim_end();
            if !traceback.is_empty() {
                text.push('\n');
                text.push_str(traceback);
            }
        }
    }
    if !kept.is_empty() {
        text.push_str("\nCalls that ran (the script value was not built):");
        for (label, value) in kept {
            text.push('\n');
            text.push_str(label);
            text.push_str(":\n");
            text.push_str(&render_lean(value));
        }
    }
    if !outcome.stdout.is_empty() {
        text.push_str("\nstdout:\n");
        text.push_str(&outcome.stdout);
    }
    push_note_lines(&mut text, &outcome.notes);
    text
}

fn execute_script_inner(
    request: &ExecuteRequest,
    backend: &dyn CodeReadBackend,
    tool_backend: &dyn CodeToolBackend,
    notices: &mut Vec<super::CodeReadNotice>,
    trail: &mut Trail,
) -> ExecuteOutcome {
    let started = Instant::now();
    let limits = request.limits.clamped();
    let max_wall_duration = limits
        .max_feed_duration
        .saturating_mul(3)
        .max(Duration::from_secs(30));
    let deadline = started + max_wall_duration;

    let resource_limits = ResourceLimits::default()
        .max_feed_duration(limits.max_feed_duration)
        .max_turn_duration(limits.max_feed_duration)
        .max_memory(limits.max_memory_bytes)
        .max_recursion_depth(limits.max_recursion_depth)
        .max_suspensions(limits.max_host_calls.saturating_mul(4).max(64));

    let tracker = ResourceTracker::new(resource_limits);
    let mut notice_args = Vec::new();
    let os_policy = OsPolicy {
        sleep: SleepMode::Zero,
        ..OsPolicy::default()
    };

    let repl = MontyRepl::new("<symforge-code>", tracker, CompileOptions::default())
        .with_os_policy(os_policy);

    let mut stdout_buf = String::new();
    // Cap collected stdout at 4 MiB in-memory before spill/truncation handling.
    let max_print_bytes = limits.max_memory_bytes.min(4 * 1024 * 1024);
    let mut host_calls = 0usize;
    let mut suspension_steps = 0usize;
    let mut project_rebound = false;
    let max_suspension_steps = limits.max_host_calls.saturating_mul(8).max(128);

    let mut progress = match repl.feed_start(
        &request.code,
        NamedValues::new(),
        PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
    ) {
        Ok(p) => p,
        Err(err) => {
            return build_error_outcome(
                err,
                stdout_buf,
                host_calls,
                started.elapsed().as_millis() as u64,
                &limits,
                request.spill_dir.as_deref(),
                &notices[..],
            );
        }
    };

    loop {
        match progress {
            ReplProgress::Complete { repl: _repl, value } => {
                let duration_ms = started.elapsed().as_millis() as u64;
                match monty_to_json(&value) {
                    Ok(json_val) => {
                        return finalize_ok_outcome(
                            json_val,
                            stdout_buf,
                            host_calls,
                            duration_ms,
                            &limits,
                            request.spill_dir.as_deref(),
                            &notices[..],
                        );
                    }
                    Err(conv_err) => {
                        return build_conversion_error_outcome(
                            conv_err.to_string(),
                            stdout_buf,
                            host_calls,
                            duration_ms,
                            &limits,
                            request.spill_dir.as_deref(),
                            &notices[..],
                        );
                    }
                }
            }
            ReplProgress::NameLookup(lookup) => {
                suspension_steps += 1;
                if Instant::now() >= deadline {
                    let exc = wall_timeout_exception(max_wall_duration);
                    match lookup.abort(
                        exc,
                        PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                    ) {
                        Ok(next) => progress = next,
                        Err(err) => {
                            return build_error_outcome(
                                err,
                                stdout_buf,
                                host_calls,
                                started.elapsed().as_millis() as u64,
                                &limits,
                                request.spill_dir.as_deref(),
                                &notices[..],
                            );
                        }
                    }
                    continue;
                }
                if suspension_steps > max_suspension_steps {
                    let exc = suspension_limit_exception(max_suspension_steps);
                    match lookup.abort(
                        exc,
                        PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                    ) {
                        Ok(next) => progress = next,
                        Err(err) => {
                            return build_error_outcome(
                                err,
                                stdout_buf,
                                host_calls,
                                started.elapsed().as_millis() as u64,
                                &limits,
                                request.spill_dir.as_deref(),
                                &notices[..],
                            );
                        }
                    }
                    continue;
                }

                let unbound = lookup.object_id().is_none();
                let answer = match unbound
                    .then(|| callable(&lookup.name, tool_backend.supports_tools()))
                    .flatten()
                {
                    Some(Callable::Op(op) | Callable::Alias(op)) => {
                        let doc =
                            format!("{}\n{}", op.signature_one_liner(), op.descriptor().summary);
                        NameLookupResult::Value(MontyObject::function(
                            lookup.name.clone(),
                            Some(doc),
                        ))
                    }
                    Some(Callable::Tool(op)) => {
                        let desc = op.descriptor();
                        let doc =
                            format!("{}(*keyword arguments) -> str\n{}", desc.name, desc.summary);
                        NameLookupResult::Value(MontyObject::function(
                            lookup.name.clone(),
                            Some(doc),
                        ))
                    }
                    Some(Callable::Outside(message)) => NameLookupResult::Value(
                        MontyObject::function(lookup.name.clone(), Some(message)),
                    ),
                    None => match near_name_error(&lookup.name).filter(|_| unbound) {
                        Some(exc) => NameLookupResult::Error(exc),
                        None => NameLookupResult::Undefined,
                    },
                };

                progress = match lookup.resume(
                    answer,
                    PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                ) {
                    Ok(next) => next,
                    Err(err) => {
                        return build_error_outcome(
                            err,
                            stdout_buf,
                            host_calls,
                            started.elapsed().as_millis() as u64,
                            &limits,
                            request.spill_dir.as_deref(),
                            &notices[..],
                        );
                    }
                };
            }
            ReplProgress::FunctionCall(call) => {
                suspension_steps += 1;
                if Instant::now() >= deadline || suspension_steps > max_suspension_steps {
                    let exc = if suspension_steps > max_suspension_steps {
                        suspension_limit_exception(max_suspension_steps)
                    } else {
                        wall_timeout_exception(max_wall_duration)
                    };
                    match call.abort(
                        exc,
                        PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                    ) {
                        Ok(next) => progress = next,
                        Err(err) => {
                            return build_error_outcome(
                                err,
                                stdout_buf,
                                host_calls,
                                started.elapsed().as_millis() as u64,
                                &limits,
                                request.spill_dir.as_deref(),
                                &notices[..],
                            );
                        }
                    }
                    continue;
                }
                let callee = callable(&call.function_name, tool_backend.supports_tools());
                if let Some(Callable::Outside(message)) = &callee {
                    trail.fail_outside(message);
                    let value = json!({"error": NOT_AVAILABLE, "message": message});
                    progress = match call.resume(
                        value_result(&value),
                        PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                    ) {
                        Ok(next) => next,
                        Err(err) => {
                            return build_error_outcome(
                                err,
                                stdout_buf,
                                host_calls,
                                started.elapsed().as_millis() as u64,
                                &limits,
                                request.spill_dir.as_deref(),
                                &notices[..],
                            );
                        }
                    };
                    continue;
                }
                if let Some(Callable::Tool(op)) = &callee {
                    let op = *op;
                    let name = op.as_str();
                    if host_calls >= limits.max_host_calls {
                        trail.skipped.push(name.to_owned());
                        let value = json!({
                            "error": "host_call_limit",
                            "message": format!("max_host_calls={} reached; this call did not run", limits.max_host_calls),
                        });
                        progress = match call.resume(
                            value_result(&value),
                            PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                        ) {
                            Ok(next) => next,
                            Err(err) => {
                                return build_error_outcome(
                                    err,
                                    stdout_buf,
                                    host_calls,
                                    started.elapsed().as_millis() as u64,
                                    &limits,
                                    request.spill_dir.as_deref(),
                                    &notices[..],
                                );
                            }
                        };
                        continue;
                    }
                    let params = op.descriptor().params;
                    match kwargs_to_json_object(name, params, &call.args) {
                        Err(arg_err) => {
                            progress = match call.resume(
                                ExtFunctionResult::Error(arg_err.into_monty_exception(Some(name))),
                                PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                            ) {
                                Ok(next) => next,
                                Err(err) => {
                                    return build_error_outcome(
                                        err,
                                        stdout_buf,
                                        host_calls,
                                        started.elapsed().as_millis() as u64,
                                        &limits,
                                        request.spill_dir.as_deref(),
                                        &notices[..],
                                    );
                                }
                            };
                            continue;
                        }
                        Ok((kwargs, bound)) => {
                            host_calls += 1;
                            let call_no = host_calls;
                            if !bound.is_empty() {
                                trail.note_named(
                                    call_no,
                                    name,
                                    format!(
                                        "Bound positional arguments to {}.",
                                        bound
                                            .iter()
                                            .map(|name| format!("\"{name}\""))
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    ),
                                );
                            }
                            let result = if project_rebound {
                                Err(CodeBackendError::refusal(
                                    "fresh_run_required",
                                    "index_folder changed project routing; start a new script before making more host calls",
                                ))
                            } else {
                                if op.invalidates_generation() {
                                    backend.invalidate_cached_generation();
                                }
                                tool_backend.execute_tool(op, kwargs, deadline)
                            };
                            let value = match result {
                                Ok(result) => {
                                    if result.invalidate_generation {
                                        backend.invalidate_cached_generation();
                                    }
                                    project_rebound |= result.rebinds_project;
                                    for note in result.notes {
                                        trail.note(call_no, op.as_str(), note);
                                    }
                                    result.value
                                }
                                Err(err) => {
                                    trail.failed_calls += 1;
                                    trail.count_kind(&err.kind);
                                    for note in &err.notes {
                                        trail.note(call_no, op.as_str(), note.clone());
                                    }
                                    let action = if op == CodeToolOp::IndexFolder
                                        && err.kind == "operator_policy"
                                    {
                                        tool_backend.empty_index_note()
                                    } else {
                                        None
                                    };
                                    let reason = action
                                        .and_then(|hint| err.message.strip_suffix(hint))
                                        .unwrap_or(&err.message)
                                        .trim_end();
                                    trail.note_named(
                                        call_no,
                                        name,
                                        format!("{}: {reason}", err.kind),
                                    );
                                    if let Some(hint) = action {
                                        trail.note_action(hint);
                                    }
                                    json!({"error": err.kind, "message": err.message})
                                }
                            };
                            trail.keep_named(call_no, name, &value, limits.max_output_chars);
                            let converted = json_to_monty(&value);
                            drop_json_iteratively(value);
                            let result = match converted {
                                Ok(value) => ExtFunctionResult::Return(value),
                                Err(err) => {
                                    ExtFunctionResult::Error(err.into_monty_exception(None))
                                }
                            };
                            progress = match call.resume(
                                result,
                                PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                            ) {
                                Ok(next) => next,
                                Err(err) => {
                                    return build_error_outcome(
                                        err,
                                        stdout_buf,
                                        host_calls,
                                        started.elapsed().as_millis() as u64,
                                        &limits,
                                        request.spill_dir.as_deref(),
                                        &notices[..],
                                    );
                                }
                            };
                            continue;
                        }
                    }
                }
                let alias =
                    matches!(callee, Some(Callable::Alias(_))).then(|| call.function_name.clone());
                let Some(Callable::Op(op) | Callable::Alias(op)) = callee else {
                    let result = match near_name_error(&call.function_name) {
                        Some(exc) => ExtFunctionResult::Error(exc),
                        None => ExtFunctionResult::NotFound(call.function_name.clone()),
                    };
                    progress = match call.resume(
                        result,
                        PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                    ) {
                        Ok(next) => next,
                        Err(err) => {
                            return build_error_outcome(
                                err,
                                stdout_buf,
                                host_calls,
                                started.elapsed().as_millis() as u64,
                                &limits,
                                request.spill_dir.as_deref(),
                                &notices[..],
                            );
                        }
                    };
                    continue;
                };

                if host_calls >= limits.max_host_calls {
                    trail.skipped.push(op.as_str().to_owned());
                    let skipped = failure_value(
                        op,
                        "host_call_limit",
                        &format!(
                            "max_host_calls={} reached; this call did not run",
                            limits.max_host_calls
                        ),
                    );
                    progress = match call.resume(
                        value_result(&skipped),
                        PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                    ) {
                        Ok(next) => next,
                        Err(err) => {
                            return build_error_outcome(
                                err,
                                stdout_buf,
                                host_calls,
                                started.elapsed().as_millis() as u64,
                                &limits,
                                request.spill_dir.as_deref(),
                                &notices[..],
                            );
                        }
                    };
                    continue;
                }

                let sig_hint = op.signature_one_liner();
                let params: Vec<&'static str> =
                    op.descriptor().params.iter().map(|p| p.name).collect();
                let mut backend_timed_out = false;
                let ext_result = match kwargs_to_json_object(op.as_str(), &params, &call.args) {
                    Err(arg_err) => {
                        ExtFunctionResult::Error(arg_err.into_monty_exception(Some(&sig_hint)))
                    }
                    Ok((kwargs, bound)) => {
                        host_calls += 1;
                        let call_no = host_calls;
                        if let Some(alias) = &alias {
                            trail.note(
                                call_no,
                                op.as_str(),
                                format!("{alias} is {} in code mode.", op.as_str()),
                            );
                        }
                        if !bound.is_empty() {
                            let names: Vec<String> =
                                bound.iter().map(|name| format!("\"{name}\"")).collect();
                            trail.note(
                                call_no,
                                op.as_str(),
                                format!("Bound positional arguments to {}.", names.join(", ")),
                            );
                        }
                        let already_listed: std::collections::BTreeSet<String> = notices
                            .iter()
                            .flat_map(|notice| {
                                let scope = read_receipt_project(&trail.receipts, notice.call);
                                notice
                                    .completeness
                                    .withheld_listed
                                    .iter()
                                    .map(move |entry| {
                                        scope.map_or_else(
                                            || entry.path.clone(),
                                            |id| format!("{id}\0{}", entry.path),
                                        )
                                    })
                            })
                            .collect();
                        let mut attempt = if let Some(message) =
                            crate::protocol::surface_probe::allow_list_refusal(
                                protocol_tool_name(op),
                                None,
                            ) {
                            Err(CodeBackendError::refusal("not_available", message))
                        } else if project_rebound {
                            Err(CodeBackendError::refusal(
                                "fresh_run_required",
                                "index_folder changed project routing; start a new script before making more host calls",
                            ))
                        } else {
                            backend.execute_op_with_deadline(
                                op,
                                kwargs.clone(),
                                &already_listed,
                                deadline,
                            )
                        };
                        while matches!(&attempt, Err(err) if err.kind == INDEX_LOADING)
                            && !trail.ready_left.is_zero()
                            && Instant::now() < deadline
                        {
                            let pause = trail
                                .ready_left
                                .min(READY_POLL)
                                .min(deadline.saturating_duration_since(Instant::now()));
                            if pause.is_zero() {
                                break;
                            }
                            std::thread::sleep(pause);
                            trail.ready_left -= pause;
                            attempt = backend.execute_op_with_deadline(
                                op,
                                kwargs.clone(),
                                &already_listed,
                                deadline,
                            );
                        }
                        trail.receipts.push(super::CodeReadReceipt {
                            call: call_no,
                            op,
                            receipt: match &mut attempt {
                                Ok(result) => std::mem::take(&mut result.receipt),
                                Err(error) => error.receipt.take().unwrap_or_default(),
                            },
                        });
                        let scope = read_receipt_project(&trail.receipts, call_no);
                        let same_scope = |notice: &super::CodeReadNotice| {
                            read_receipt_project(&trail.receipts, notice.call) == scope
                        };
                        match attempt {
                            Ok(mut result) => {
                                let missed = missed_kind(op, &result);
                                result.withheld.retain(|meta| {
                                    !notices.iter().any(|notice| {
                                        same_scope(notice) && notice.withheld.contains(meta)
                                    })
                                });
                                result.completeness.withheld_listed.retain(|entry| {
                                    let key = scope.map_or_else(
                                        || entry.path.clone(),
                                        |id| format!("{id}\0{}", entry.path),
                                    );
                                    !already_listed.contains(&key)
                                });
                                result.completeness.withheld_listed.truncate(
                                    crate::live_index::search::WITHHELD_PATHS_LISTED
                                        .saturating_sub(already_listed.len()),
                                );
                                if !result.completeness.is_empty() || !result.withheld.is_empty() {
                                    let seen = notices.iter_mut().find(|notice| {
                                        let same_shape = notice_args.iter().any(|(call, args)| {
                                            *call == notice.call
                                                && same_request_shape(args, &kwargs)
                                        });
                                        let same = if same_shape
                                            && result.completeness.withheld_listed.is_empty()
                                        {
                                            super::CodeReadCompleteness {
                                                omitted_rows: notice.completeness.omitted_rows,
                                                truncated_rows: notice.completeness.truncated_rows,
                                                withheld_listed: notice
                                                    .completeness
                                                    .withheld_listed
                                                    .clone(),
                                                ..result.completeness.clone()
                                            } == notice.completeness
                                        } else {
                                            result.completeness.omitted_rows == 0
                                                && notice.completeness == result.completeness
                                        };
                                        same_scope(notice)
                                            && notice.op == op
                                            && result.withheld.is_empty()
                                            && notice.withheld.is_empty()
                                            && same
                                    });
                                    match seen {
                                        Some(seen) => {
                                            let now = &result.completeness;
                                            let kept = &mut seen.completeness;
                                            let uniform = (seen.omitted_rows_each
                                                || seen.more_calls == 0)
                                                && kept.omitted_rows == now.omitted_rows
                                                && kept.truncated_rows == now.truncated_rows;
                                            if !uniform {
                                                let calls = if seen.omitted_rows_each {
                                                    seen.more_calls + 1
                                                } else {
                                                    1
                                                };
                                                kept.omitted_rows = kept
                                                    .omitted_rows
                                                    .saturating_mul(calls)
                                                    .saturating_add(now.omitted_rows);
                                                kept.truncated_rows = kept
                                                    .truncated_rows
                                                    .saturating_mul(calls)
                                                    .saturating_add(now.truncated_rows);
                                            }
                                            seen.omitted_rows_each = uniform
                                                && (kept.omitted_rows > 0
                                                    || kept.truncated_rows > 0);
                                            seen.more_calls += 1;
                                        }
                                        None => {
                                            notice_args.push((call_no, kwargs.clone()));
                                            notices.push(super::CodeReadNotice {
                                                call: call_no,
                                                op,
                                                completeness: result.completeness,
                                                withheld: result.withheld,
                                                omitted_rows_each: false,
                                                more_calls: 0,
                                            });
                                        }
                                    }
                                }
                                for note in result.notes {
                                    trail.note(call_no, op.as_str(), note);
                                }
                                let val = result.value;
                                let converted = json_to_monty(&val);
                                match converted {
                                    Ok(obj) => {
                                        if let Some("invalid_request") = missed {
                                            trail.count_failure("invalid_request");
                                        } else if let Some(kind) = missed {
                                            trail.missed_calls += 1;
                                            trail.count_kind(kind);
                                        }
                                        trail.keep(call_no, op, &val, limits.max_output_chars);
                                        drop_json_iteratively(val);
                                        ExtFunctionResult::Return(obj)
                                    }
                                    Err(val_err) => {
                                        drop_json_iteratively(val);
                                        let failed = trail.fail(
                                            call_no,
                                            op,
                                            "output_conversion_error",
                                            &val_err.to_string(),
                                            limits.max_output_chars,
                                        );
                                        value_result(&failed)
                                    }
                                }
                            }
                            Err(backend_err) if backend_err.kind == DAEMON_TRANSPORT => {
                                ExtFunctionResult::Error(MontyException::new(
                                    ExcType::RuntimeError,
                                    Some(backend_err.to_string()),
                                ))
                            }
                            Err(mut backend_err) => {
                                backend_timed_out = backend_err.kind == "timeout";
                                backend_err.withheld.retain(|meta| {
                                    !notices.iter().any(|notice| {
                                        same_scope(notice) && notice.withheld.contains(meta)
                                    })
                                });
                                if !backend_err.withheld.is_empty() {
                                    notices.push(super::CodeReadNotice {
                                        call: call_no,
                                        op,
                                        completeness: super::CodeReadCompleteness::default(),
                                        withheld: std::mem::take(&mut backend_err.withheld),
                                        omitted_rows_each: false,
                                        more_calls: 0,
                                    });
                                }
                                for note in std::mem::take(&mut backend_err.notes) {
                                    trail.note(call_no, op.as_str(), note);
                                }
                                let failed = trail.fail(
                                    call_no,
                                    op,
                                    &backend_err.kind,
                                    &backend_err.message,
                                    limits.max_output_chars,
                                );
                                value_result(&failed)
                            }
                        }
                    }
                };

                if backend_timed_out || Instant::now() >= deadline {
                    let exc = wall_timeout_exception(max_wall_duration);
                    progress = match call.abort(
                        exc,
                        PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                    ) {
                        Ok(next) => next,
                        Err(err) => {
                            return build_error_outcome(
                                err,
                                stdout_buf,
                                host_calls,
                                started.elapsed().as_millis() as u64,
                                &limits,
                                request.spill_dir.as_deref(),
                                &notices[..],
                            );
                        }
                    };
                } else {
                    progress = match call.resume(
                        ext_result,
                        PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                    ) {
                        Ok(next) => next,
                        Err(err) => {
                            return build_error_outcome(
                                err,
                                stdout_buf,
                                host_calls,
                                started.elapsed().as_millis() as u64,
                                &limits,
                                request.spill_dir.as_deref(),
                                &notices[..],
                            );
                        }
                    };
                }
            }
            ReplProgress::OsCall(os_call) => {
                suspension_steps += 1;
                if Instant::now() >= deadline {
                    let exc = wall_timeout_exception(max_wall_duration);
                    match os_call.abort(
                        exc,
                        PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                    ) {
                        Ok(next) => progress = next,
                        Err(err) => {
                            return build_error_outcome(
                                err,
                                stdout_buf,
                                host_calls,
                                started.elapsed().as_millis() as u64,
                                &limits,
                                request.spill_dir.as_deref(),
                                &notices[..],
                            );
                        }
                    }
                    continue;
                }
                if suspension_steps > max_suspension_steps {
                    let exc = suspension_limit_exception(max_suspension_steps);
                    match os_call.abort(
                        exc,
                        PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                    ) {
                        Ok(next) => progress = next,
                        Err(err) => {
                            return build_error_outcome(
                                err,
                                stdout_buf,
                                host_calls,
                                started.elapsed().as_millis() as u64,
                                &limits,
                                request.spill_dir.as_deref(),
                                &notices[..],
                            );
                        }
                    }
                    continue;
                }

                // Zero-egress capability containment: all OS / FS / env / import calls
                // receive Monty's canonical `no_handler_result()` (`PermissionError` on FS,
                // `ModuleNotFoundError` on external imports, `RuntimeError` on unsupported OS).
                progress = match os_call.resume_with(
                    PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                    |fc| fc.no_handler_result(),
                ) {
                    Ok(next) => next,
                    Err(err) => {
                        return build_error_outcome(
                            err,
                            stdout_buf,
                            host_calls,
                            started.elapsed().as_millis() as u64,
                            &limits,
                            request.spill_dir.as_deref(),
                            &notices[..],
                        );
                    }
                };
            }
            ReplProgress::ResolveFutures(futures) => {
                let exc = MontyException::new(
                    ExcType::RuntimeError,
                    Some(
                        "unresolved external futures are not supported in synchronous Code Mode"
                            .to_owned(),
                    ),
                );
                match futures.abort(
                    exc,
                    PrintWriter::CollectString(&mut stdout_buf, Some(max_print_bytes)),
                ) {
                    Ok(next) => progress = next,
                    Err(err) => {
                        return build_error_outcome(
                            err,
                            stdout_buf,
                            host_calls,
                            started.elapsed().as_millis() as u64,
                            &limits,
                            request.spill_dir.as_deref(),
                            &notices[..],
                        );
                    }
                }
            }
        }
    }
}

fn wall_timeout_exception(max_wall: Duration) -> MontyException {
    MontyException::new(
        ExcType::TimeoutError,
        Some(format!(
            "total execution wall-clock limit exceeded ({}ms)",
            max_wall.as_millis()
        )),
    )
}

fn suspension_limit_exception(max_steps: usize) -> MontyException {
    MontyException::new(
        ExcType::RuntimeError,
        Some(format!("sandbox suspension limit exceeded ({max_steps})")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catching_up_counts_share_one_note_line() {
        let mut trail = Trail::new(Duration::ZERO);
        for (call, count) in [(1, 5), (2, 2)] {
            let text = format!("{CATCHING_UP}{count} changed path(s)");
            trail.note(call, "search_text", text);
        }

        assert_eq!(trail.notes.len(), 1);
        assert!(trail.notes[0].text.contains("2 changed"));
    }
    use serde_json::json;

    fn outcome(kind: &str) -> ExecuteOutcome {
        ExecuteOutcome {
            status: ExecuteStatus::Error,
            value: None,
            stdout: String::new(),
            calls: 1,
            notices: Vec::new(),
            receipts: Vec::new(),
            duration_ms: 30_001,
            output_bytes: 0,
            truncated: None,
            spill_path: None,
            total_bytes: None,
            error: Some(ExecuteErrorInfo {
                kind: kind.to_owned(),
                exception_type: "TimeoutError".to_owned(),
                message: "total execution wall-clock limit exceeded (30000ms)".to_owned(),
                traceback: None,
            }),
            notes: Vec::new(),
            partial: None,
            failed_calls: 0,
            missed_calls: 0,
            failure_kinds: Vec::new(),
            lean_text: None,
        }
    }

    #[test]
    fn release_review_medium_get_symbol_distinguishes_refused_and_mixed_batches() {
        use crate::protocol::result_status::OutcomeClass;

        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn target() {}\n").unwrap();
        let index = crate::live_index::LiveIndex::load(dir.path()).unwrap();
        let backend = crate::codemode::LocalCodeBackend::new(
            index,
            Some(dir.path().to_path_buf()),
            "symbol-batch-test",
            None,
        );

        let refused = execute_script(
            &ExecuteRequest::new(r#"get_symbol(targets=[{"path":"src/lib.rs"}])"#),
            &backend,
        );
        let row = &refused.value.as_ref().unwrap()[0];
        assert_eq!(row["refusal"], "invalid_request");
        assert!(row["source"].is_null());
        assert_eq!(refused.outcome_class(), OutcomeClass::InvalidRequest);

        let mixed_refusal = execute_script(
            &ExecuteRequest::new(
                r#"get_symbol(targets=[{"path":"src/lib.rs"}, {"path":"missing.rs", "name":"absent"}])"#,
            ),
            &backend,
        );
        let rows = mixed_refusal.value.as_ref().unwrap().as_array().unwrap();
        assert_eq!(rows[0]["refusal"], "invalid_request");
        assert_eq!(rows[1]["refusal"], "not_found");
        assert_eq!(mixed_refusal.outcome_class(), OutcomeClass::InvalidRequest);

        let mixed = execute_script(
            &ExecuteRequest::new(
                r#"get_symbol(targets=[{"path":"src/lib.rs"}, {"path":"src/lib.rs", "name":"target"}])"#,
            ),
            &backend,
        );
        let rows = mixed.value.as_ref().unwrap().as_array().unwrap();
        assert_eq!(rows[0]["refusal"], "invalid_request");
        assert!(rows[1]["source"].as_str().unwrap().contains("fn target"));
        assert_eq!(mixed.outcome_class(), OutcomeClass::Found);
    }

    #[test]
    fn timeout_drops_kept_results_while_other_errors_preserve_partial_output() {
        let payload = json!({"large": "x".repeat(20_000)});
        let mut timeout_trail = Trail::new(Duration::ZERO);
        timeout_trail.keep(1, CodeReadOp::DetectImpact, &payload, 32_000);
        let mut timeout = outcome("timeout");
        let limits = CodeModeLimits {
            lean_output: true,
            ..CodeModeLimits::default()
        };
        timeout_trail.finish(&mut timeout, &limits);
        assert!(timeout.partial.is_none());
        assert!(!timeout.lean_text.as_deref().unwrap().contains("large"));

        let mut error_trail = Trail::new(Duration::ZERO);
        error_trail.keep(1, CodeReadOp::DetectImpact, &payload, 32_000);
        let mut error = outcome("python_exception");
        error_trail.finish(&mut error, &CodeModeLimits::default());
        assert!(error.partial.is_some());
    }
}

fn classify_exception_kind(exc: &MontyException) -> &'static str {
    let ty = exc.exc_type().to_string();
    let msg = exc.message().unwrap_or("");
    match ty.as_str() {
        "TimeoutError" => "timeout",
        "MemoryError" => "memory_limit",
        "RecursionError" => "recursion_limit",
        "PermissionError" => "permission_denied",
        "SyntaxError" | "IndentationError" | "TabError" => "syntax_error",
        "NotImplementedError" => "unsupported_syntax",
        "RuntimeError" if msg.contains("suspension limit exceeded") => "suspension_limit",
        "RuntimeError" if msg.starts_with(DAEMON_TRANSPORT_PREFIX) => DAEMON_TRANSPORT,
        "TypeError" => "type_error",
        _ => "python_exception",
    }
}

fn build_error_outcome(
    err: Box<ReplStartError>,
    stdout_buf: String,
    calls: usize,
    duration_ms: u64,
    limits: &CodeModeLimits,
    spill_dir: Option<&Path>,
    notices: &[super::CodeReadNotice],
) -> ExecuteOutcome {
    let exc = err.error;
    let kind = classify_exception_kind(&exc).to_owned();
    let exception_type = exc.exc_type().to_string();
    let message = exc
        .message()
        .map(str::to_owned)
        .unwrap_or_else(|| exception_type.clone());
    let formatted_tb = Some(exc.to_string());

    finalize_error_with_stdout(
        ExecuteErrorInfo {
            kind,
            exception_type,
            message,
            traceback: formatted_tb,
        },
        stdout_buf,
        calls,
        duration_ms,
        limits,
        spill_dir,
        notices,
    )
}

fn build_conversion_error_outcome(
    message: String,
    stdout_buf: String,
    calls: usize,
    duration_ms: u64,
    limits: &CodeModeLimits,
    spill_dir: Option<&Path>,
    notices: &[super::CodeReadNotice],
) -> ExecuteOutcome {
    finalize_error_with_stdout(
        ExecuteErrorInfo {
            kind: "output_conversion_error".to_owned(),
            exception_type: "ValueError".to_owned(),
            message,
            traceback: None,
        },
        stdout_buf,
        calls,
        duration_ms,
        limits,
        spill_dir,
        notices,
    )
}

fn finalize_error_with_stdout(
    error_info: ExecuteErrorInfo,
    stdout_buf: String,
    calls: usize,
    duration_ms: u64,
    limits: &CodeModeLimits,
    spill_dir: Option<&Path>,
    notices: &[super::CodeReadNotice],
) -> ExecuteOutcome {
    let capped_stdout = cut_lines(&stdout_buf, limits.max_output_chars).to_owned();
    let stdout_truncated = capped_stdout.len() < stdout_buf.len();
    let (spill_path, total_bytes) = if stdout_truncated {
        let mut full = json!({
            "stdout": &stdout_buf,
            "error": &error_info,
        });
        if !notices.is_empty() {
            full["notices"] = json!(notices);
        }
        let bytes = serde_json::to_vec(&full).ok();
        drop_json_iteratively(full);
        match bytes {
            Some(raw) => {
                let len = raw.len();
                let path = if limits.allow_spill_files && !limits.lean_output {
                    write_spill_bytes(&raw, spill_dir)
                } else {
                    None
                };
                (path, Some(len))
            }
            None => (None, Some(stdout_buf.len())),
        }
    } else {
        (None, None)
    };
    let notes = stdout_cut_note(&capped_stdout, &stdout_buf, limits.max_output_chars)
        .into_iter()
        .collect();

    ExecuteOutcome {
        status: ExecuteStatus::Error,
        value: None,
        stdout: capped_stdout,
        calls,
        duration_ms,
        notices: Vec::new(),
        receipts: Vec::new(),
        output_bytes: stdout_buf.len(),
        truncated: stdout_truncated.then_some(true),
        total_bytes,
        spill_path,
        error: Some(error_info),
        notes,
        partial: None,
        failed_calls: 0,
        missed_calls: 0,
        failure_kinds: Vec::new(),
        lean_text: None,
    }
}

fn finalize_ok_outcome(
    value: Value,
    stdout_buf: String,
    calls: usize,
    duration_ms: u64,
    limits: &CodeModeLimits,
    spill_dir: Option<&Path>,
    notices: &[super::CodeReadNotice],
) -> ExecuteOutcome {
    let value_json_str = serde_json::to_string(&value).unwrap_or_else(|_| "null".to_owned());
    let value_chars = value_json_str.chars().count();
    let total_bytes = value_json_str.len().saturating_add(stdout_buf.len());
    let lean_text = limits
        .lean_output
        .then(|| render_lean_with_stdout(&value, &stdout_buf));
    let stdout_buf_chars = stdout_buf.chars().count();
    let inline_chars = match &lean_text {
        Some(text) => text.chars().count(),
        None => value_chars.saturating_add(stdout_buf_chars),
    };

    if inline_chars <= limits.max_output_chars {
        return ExecuteOutcome {
            status: ExecuteStatus::Ok,
            value: Some(value),
            stdout: stdout_buf,
            calls,
            duration_ms,
            notices: Vec::new(),
            receipts: Vec::new(),
            output_bytes: total_bytes,
            truncated: None,
            spill_path: None,
            total_bytes: None,
            error: None,
            notes: Vec::new(),
            partial: None,
            failed_calls: 0,
            missed_calls: 0,
            failure_kinds: Vec::new(),
            lean_text,
        };
    }

    #[derive(Serialize)]
    struct SpillEnvelope<'a> {
        value: &'a RawValue,
        stdout: &'a str,
        calls: usize,
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        notices: &'a [super::CodeReadNotice],
        duration_ms: u64,
        total_bytes: usize,
    }

    let spill_path = if limits.allow_spill_files && !limits.lean_output {
        RawValue::from_string(value_json_str)
            .ok()
            .and_then(|raw_val| {
                let env = SpillEnvelope {
                    value: &raw_val,
                    stdout: &stdout_buf,
                    calls,
                    notices,
                    duration_ms,
                    total_bytes,
                };
                serde_json::to_vec(&env).ok()
            })
            .and_then(|bytes| write_spill_bytes(&bytes, spill_dir))
    } else {
        None
    };

    drop(lean_text);
    let max = limits.max_output_chars;
    let mut notes = Vec::new();
    let value_room = inline_chars.saturating_sub(stdout_buf_chars);
    let stdout = cut_lines(&stdout_buf, (max / 2).max(max.saturating_sub(value_room)));
    let stdout_note = stdout_cut_note(stdout, &stdout_buf, max);
    let stdout = stdout.to_owned();
    let stdout_chars = stdout.chars().count();
    let fit = if limits.lean_output {
        let label = if stdout.is_empty() {
            0
        } else {
            LEAN_STDOUT_LABEL.len()
        };
        fit_value(value, max.saturating_sub(stdout_chars + label), &|v| {
            render_lean(v).chars().count()
        })
    } else {
        fit_value(value, max.saturating_sub(stdout_chars), &json_chars)
    };
    if let Some(shown) = fit.shown() {
        notes.push(format!(
            "value cut to fit {max} chars: {shown}; narrow with limit=, path_prefix= or slicing."
        ));
    }
    notes.extend(stdout_note);
    let lean_text = limits
        .lean_output
        .then(|| render_lean_with_stdout(&fit.value, &stdout));

    ExecuteOutcome {
        status: ExecuteStatus::Ok,
        value: Some(fit.value),
        stdout,
        calls,
        duration_ms,
        notices: Vec::new(),
        receipts: Vec::new(),
        output_bytes: total_bytes,
        truncated: Some(true),
        spill_path,
        total_bytes: Some(total_bytes),
        error: None,
        notes,
        partial: None,
        failed_calls: 0,
        missed_calls: 0,
        failure_kinds: Vec::new(),
        lean_text,
    }
}

const LEAN_STDOUT_LABEL: &str = "\nstdout:\n";

struct CharCount(usize);

impl Write for CharCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.iter().filter(|byte| (**byte as i8) >= -0x40).count();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_chars<T: Serialize + ?Sized>(value: &T) -> usize {
    let mut counter = CharCount(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

fn cut_lines(text: &str, max_chars: usize) -> &str {
    let Some((end, _)) = text.char_indices().nth(max_chars) else {
        return text;
    };
    let prefix = &text[..end];
    match prefix.rfind('\n') {
        Some(newline) if newline * 2 >= prefix.len() => &text[..=newline],
        _ => prefix,
    }
}

fn leading_text(text: &str, max_chars: usize) -> &str {
    let cut = cut_lines(text, max_chars);
    if cut.len() < text.len() {
        cut.strip_suffix('\n').unwrap_or(cut)
    } else {
        cut
    }
}

fn stdout_cut_note(kept: &str, original: &str, max: usize) -> Option<String> {
    (kept.len() < original.len()).then(|| {
        let (kept, total, unit) = text_shown(kept, original);
        format!("stdout cut to fit {max} chars: {kept} of {total} {unit} shown.")
    })
}

fn text_shown(kept: &str, original: &str) -> (usize, usize, &'static str) {
    let whole_lines = kept.is_empty()
        || kept.ends_with('\n')
        || original[kept.len()..].is_empty()
        || original[kept.len()..].starts_with('\n');
    if whole_lines {
        (kept.lines().count(), original.lines().count(), "lines")
    } else {
        (kept.chars().count(), original.chars().count(), "chars")
    }
}

#[derive(Clone, PartialEq)]
enum Step {
    Key(String),
    Index(usize),
}

struct Shown {
    path: Vec<Step>,
    kept: usize,
    total: usize,
    unit: &'static str,
    dropped: Option<String>,
}

impl Shown {
    fn render(&self) -> String {
        let mut path = String::new();
        for step in &self.path {
            match step {
                Step::Key(key) if path.is_empty() => path.push_str(key),
                Step::Key(key) => {
                    path.push('.');
                    path.push_str(key);
                }
                Step::Index(index) => path.push_str(&format!("[{index}]")),
            }
        }
        let mut shown = format!("{} of {} {} shown", self.kept, self.total, self.unit);
        if let Some(key) = &self.dropped {
            match self.total - self.kept - 1 {
                0 => shown.push_str(&format!(" (dropped {key})")),
                more => shown.push_str(&format!(" (dropped {key} +{more} more)")),
            }
        }
        if path.is_empty() {
            shown
        } else {
            format!("{path}: {shown}")
        }
    }
}

struct Fit {
    value: Value,
    cuts: Vec<Shown>,
}

impl Fit {
    fn shown(&self) -> Option<String> {
        let parts: Vec<String> = self.cuts.iter().map(Shown::render).collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

fn fit_value(mut value: Value, budget: usize, measure: &dyn Fn(&Value) -> usize) -> Fit {
    let mut cuts: Vec<Shown> = Vec::new();
    loop {
        let size = measure(&value);
        if size <= budget {
            break;
        }
        let Some(path) = cut_target(&value, size - budget, measure) else {
            break;
        };
        let Some(found) = cut_at(&mut value, &path, budget, measure) else {
            break;
        };
        for shown in found {
            match cuts.iter_mut().find(|seen| seen.path == shown.path) {
                Some(seen) => *seen = shown,
                None => cuts.push(shown),
            }
        }
    }
    cuts.retain(|shown| slot(&value, &shown.path).is_some());
    Fit { value, cuts }
}

fn cut_target(
    value: &Value,
    overshoot: usize,
    measure: &dyn Fn(&Value) -> usize,
) -> Option<Vec<Step>> {
    let mut path = Vec::new();
    let mut node = value;
    let mut size = measure(value);
    while let Some((step, child, child_size)) = bulk_child(node, measure) {
        if child_size * 2 <= size || child_size < overshoot.saturating_add(2) || !cuttable(child) {
            break;
        }
        path.push(step);
        node = child;
        size = child_size;
    }
    cuttable(node).then_some(path)
}

fn bulk_child<'a>(
    node: &'a Value,
    measure: &dyn Fn(&Value) -> usize,
) -> Option<(Step, &'a Value, usize)> {
    match node {
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| (Step::Index(index), item, measure(item)))
            .max_by_key(|(_, _, size)| *size),
        Value::Object(map) => map
            .iter()
            .map(|(key, item)| (key, item, measure(item)))
            .max_by_key(|(_, _, size)| *size)
            .map(|(key, item, size)| (Step::Key(key.clone()), item, size)),
        _ => None,
    }
}

fn cuttable(node: &Value) -> bool {
    match node {
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::String(text) => !text.is_empty(),
        _ => false,
    }
}

fn slot<'a>(mut node: &'a Value, path: &[Step]) -> Option<&'a Value> {
    for step in path {
        node = match (node, step) {
            (Value::Array(items), Step::Index(index)) => items.get(*index)?,
            (Value::Object(map), Step::Key(key)) => map.get(key)?,
            _ => return None,
        };
    }
    Some(node)
}

fn slot_mut<'a>(mut node: &'a mut Value, path: &[Step]) -> Option<&'a mut Value> {
    for step in path {
        node = match (node, step) {
            (Value::Array(items), Step::Index(index)) => items.get_mut(*index)?,
            (Value::Object(map), Step::Key(key)) => map.get_mut(key)?,
            _ => return None,
        };
    }
    Some(node)
}

fn cut_at(
    value: &mut Value,
    path: &[Step],
    budget: usize,
    measure: &dyn Fn(&Value) -> usize,
) -> Option<Vec<Shown>> {
    let original = std::mem::take(slot_mut(value, path)?);
    let span = json_chars(&original);
    let mut fits = |room: usize| {
        if let Some(slot) = slot_mut(value, path) {
            *slot = leading(&original, room, &mut path.to_vec(), &mut Vec::new());
        }
        measure(value) <= budget
    };
    let (mut low, mut high) = (0usize, span.saturating_sub(1));
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if fits(mid) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let mut found = Vec::new();
    let kept = leading(&original, low, &mut path.to_vec(), &mut found);
    *slot_mut(value, path)? = kept;
    drop_json_iteratively(original);
    Some(found)
}

fn leading(node: &Value, room: usize, path: &mut Vec<Step>, found: &mut Vec<Shown>) -> Value {
    match node {
        Value::Array(items) => {
            let children = items
                .iter()
                .enumerate()
                .map(|(index, item)| (Step::Index(index), 0, item));
            let kept = leading_children(children, (items.len(), "rows"), room, path, found);
            Value::Array(kept.into_iter().map(|(_, item)| item).collect())
        }
        Value::Object(map) => {
            let children = map
                .iter()
                .map(|(key, item)| (Step::Key(key.clone()), json_chars(key) + 1, item));
            let kept = leading_children(children, (map.len(), "entries"), room, path, found);
            Value::Object(
                kept.into_iter()
                    .filter_map(|(step, item)| match step {
                        Step::Key(key) => Some((key, item)),
                        Step::Index(_) => None,
                    })
                    .collect(),
            )
        }
        Value::String(text) => {
            let (mut low, mut high) = (0usize, text.chars().count().min(room));
            while low < high {
                let mid = low + (high - low).div_ceil(2);
                if json_chars(leading_text(text, mid)) <= room {
                    low = mid;
                } else {
                    high = mid - 1;
                }
            }
            let kept = leading_text(text, low);
            if kept.len() < text.len() {
                let (kept_units, total, unit) = text_shown(kept, text);
                found.push(Shown {
                    path: path.clone(),
                    kept: kept_units,
                    total,
                    unit,
                    dropped: None,
                });
            }
            Value::String(kept.to_owned())
        }
        other => other.clone(),
    }
}

fn leading_children<'a>(
    children: impl Iterator<Item = (Step, usize, &'a Value)>,
    (total, unit): (usize, &'static str),
    room: usize,
    path: &mut Vec<Step>,
    found: &mut Vec<Shown>,
) -> Vec<(Step, Value)> {
    let mut children = children;
    let mut kept = Vec::new();
    let mut nested = Vec::new();
    let mut first_dropped = None;
    let mut used = 2;
    while let Some((step, overhead, item)) = children.next() {
        let need = usize::from(!kept.is_empty()) + overhead + json_chars(item);
        if used + need <= room {
            used += need;
            kept.push((step, item.clone()));
            continue;
        }
        if kept.is_empty() && room > used + overhead {
            path.push(step.clone());
            let partial = leading(item, room - used - overhead, path, &mut nested);
            path.pop();
            kept.push((step, partial));
            first_dropped = children.next().map(|(step, _, _)| step);
        } else {
            first_dropped = Some(step);
        }
        break;
    }
    if kept.len() < total {
        found.push(Shown {
            path: path.clone(),
            kept: kept.len(),
            total,
            unit,
            dropped: first_dropped.and_then(|step| match step {
                Step::Key(key) => Some(key),
                Step::Index(_) => None,
            }),
        });
    }
    found.append(&mut nested);
    kept
}

fn write_spill_bytes(bytes: &[u8], custom_dir: Option<&Path>) -> Option<String> {
    let base_dir = custom_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&base_dir);
    let mut tmp = tempfile::Builder::new()
        .prefix("symforge-code-spill-")
        .suffix(".json")
        .tempfile_in(&base_dir)
        .ok()?;
    tmp.write_all(bytes).ok()?;
    tmp.as_file().sync_data().ok();
    let (_file, kept_path) = tmp.keep().ok()?;

    let evicted = {
        let mut ring = SPILL_RING.lock();
        let old = if ring.len() >= MAX_RETAINED_SPILL_FILES {
            ring.pop_front()
        } else {
            None
        };
        ring.push_back(kept_path.clone());
        old
    };
    if let Some(old_path) = evicted {
        let _ = std::fs::remove_file(old_path);
    }

    Some(kept_path.to_string_lossy().replace('\\', "/"))
}

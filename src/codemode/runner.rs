//! Stateless pure-Rust `MontyRepl` execution driver with capability containment,
//! resource enforcement, host-call counting, and lossless output spilling.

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
use serde_json::{Value, json};

use super::backend::CodeReadBackend;
use super::catalog::CodeReadOp;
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
}

/// Executes one Python snippet inside a fresh, zero-egress `MontyRepl`.
pub fn execute_script(request: &ExecuteRequest, backend: &dyn CodeReadBackend) -> ExecuteOutcome {
    let limits = request.limits.clamped();
    let mut notices = Vec::new();
    let mut trail = Trail::new(limits.ready_wait);
    let mut outcome = execute_script_inner(request, backend, &mut notices, &mut trail);
    outcome.notices = notices;
    trail.finish(&mut outcome, &limits);
    outcome
}

const MAX_NOTE_LINES: usize = 10;
const MAX_NOTE_CHARS: usize = 240;
const NOTE_TAIL_CHARS: usize = 60;
const READY_POLL: Duration = Duration::from_millis(200);
const INDEX_LOADING: &str = "index_loading";
const DAEMON_TRANSPORT: &str = "daemon_transport";

struct CallNote {
    call: usize,
    op: CodeReadOp,
    more: usize,
    text: String,
}

struct Trail {
    notes: Vec<CallNote>,
    kept: Vec<(String, Value)>,
    kept_bytes: usize,
    skipped: Vec<CodeReadOp>,
    failed_calls: usize,
    failure_kinds: Vec<String>,
    ready_wait: Duration,
    ready_left: Duration,
}

impl Trail {
    fn new(ready_wait: Duration) -> Self {
        Self {
            notes: Vec::new(),
            kept: Vec::new(),
            kept_bytes: 0,
            skipped: Vec::new(),
            failed_calls: 0,
            failure_kinds: Vec::new(),
            ready_wait,
            ready_left: ready_wait,
        }
    }

    fn note(&mut self, call: usize, op: CodeReadOp, text: String) {
        if let Some(seen) = self.notes.iter_mut().find(|note| note.text == text) {
            seen.more += 1;
        } else {
            self.notes.push(CallNote {
                call,
                op,
                more: 0,
                text,
            });
        }
    }

    fn keep(&mut self, call: usize, op: CodeReadOp, value: &Value, budget: usize) {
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
        self.kept
            .push((format!("call {call} {}", op.as_str()), kept));
    }

    fn fail(
        &mut self,
        call: usize,
        op: CodeReadOp,
        kind: &str,
        message: &str,
        budget: usize,
    ) -> Value {
        self.failed_calls += 1;
        if !self.failure_kinds.iter().any(|seen| seen == kind) {
            self.failure_kinds.push(kind.to_owned());
        }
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
        self.note(call, op, text);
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
                let more = match note.more {
                    0 => String::new(),
                    1 => " (+1 more call)".to_owned(),
                    n => format!(" (+{n} more calls)"),
                };
                format!(
                    "call {} {}{more}: {}",
                    note.call,
                    note.op.as_str(),
                    note.text
                )
            })
            .collect();
        let execution = std::mem::take(&mut outcome.notes);
        if self.notes.len() > MAX_NOTE_LINES {
            lines.push(format!("+{} more notes", self.notes.len() - MAX_NOTE_LINES));
        }
        if !self.skipped.is_empty() {
            lines.push(skipped_calls_note(limits.max_host_calls, &self.skipped));
        }
        lines.extend(execution);
        outcome.notes = lines.into_iter().map(cap_note).collect();
        outcome.failed_calls = self.failed_calls;
        outcome.failure_kinds = self.failure_kinds;
        if outcome.status == ExecuteStatus::Error {
            if limits.lean_output {
                outcome.lean_text = Some(stopped_lean_text(outcome, &self.kept));
            }
            if !self.kept.is_empty() {
                outcome.partial = Some(Value::Object(self.kept.into_iter().collect()));
            }
        } else {
            for (_, value) in self.kept {
                drop_json_iteratively(value);
            }
            if let Some(text) = outcome.lean_text.as_mut() {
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

fn failure_value(op: CodeReadOp, kind: &str, message: &str) -> Value {
    if op.descriptor().return_type.starts_with("list[") {
        json!([])
    } else {
        json!({"error": kind, "message": message})
    }
}

fn value_result(value: &Value) -> ExtFunctionResult {
    match json_to_monty(value) {
        Ok(obj) => ExtFunctionResult::Return(obj),
        Err(err) => ExtFunctionResult::Error(err.into_monty_exception(None)),
    }
}

fn skipped_calls_note(max_host_calls: usize, skipped: &[CodeReadOp]) -> String {
    let first = max_host_calls + 1;
    let last = max_host_calls + skipped.len();
    let range = if first == last {
        format!("call {first}")
    } else {
        format!("calls {first}-{last}")
    };
    let mut counts: Vec<(CodeReadOp, usize)> = Vec::new();
    for op in skipped {
        match counts.iter_mut().find(|(seen, _)| seen == op) {
            Some((_, count)) => *count += 1,
            None => counts.push((*op, 1)),
        }
    }
    let ops = counts
        .iter()
        .map(|(op, count)| format!("{} x{count}", op.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "max_host_calls={max_host_calls} reached: {range} ({ops}) did not run and returned [] or an error dict; split the work across scripts."
    )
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
    if outcome.truncated == Some(true) {
        let saved = match &outcome.spill_path {
            Some(path) => format!(": {path}"),
            None => " not saved".to_owned(),
        };
        text.push_str(&format!(
            "\nstdout truncated ({} bytes); full output{saved}",
            outcome.output_bytes
        ));
    }
    push_note_lines(&mut text, &outcome.notes);
    text
}

fn execute_script_inner(
    request: &ExecuteRequest,
    backend: &dyn CodeReadBackend,
    notices: &mut Vec<super::CodeReadNotice>,
    trail: &mut Trail,
) -> ExecuteOutcome {
    let started = Instant::now();
    let limits = request.limits.clamped();
    let max_wall_duration = limits
        .max_feed_duration
        .saturating_mul(3)
        .max(Duration::from_secs(30));

    let resource_limits = ResourceLimits::default()
        .max_feed_duration(limits.max_feed_duration)
        .max_turn_duration(limits.max_feed_duration)
        .max_memory(limits.max_memory_bytes)
        .max_recursion_depth(limits.max_recursion_depth)
        .max_suspensions(limits.max_host_calls.saturating_mul(4).max(64));

    let tracker = ResourceTracker::new(resource_limits);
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
                if started.elapsed() > max_wall_duration {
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

                let answer = if lookup.object_id().is_none() {
                    if let Some(op) = CodeReadOp::from_name(&lookup.name) {
                        let doc =
                            format!("{}\n{}", op.signature_one_liner(), op.descriptor().summary);
                        NameLookupResult::Value(MontyObject::function(op.as_str(), Some(doc)))
                    } else {
                        NameLookupResult::Undefined
                    }
                } else {
                    NameLookupResult::Undefined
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
                if started.elapsed() > max_wall_duration || suspension_steps > max_suspension_steps
                {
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
                let Some(op) = CodeReadOp::from_name(&call.function_name) else {
                    let result = ExtFunctionResult::NotFound(call.function_name.clone());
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
                    trail.skipped.push(op);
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
                let ext_result = match kwargs_to_json_object(op.as_str(), &call.args) {
                    Err(arg_err) => {
                        ExtFunctionResult::Error(arg_err.into_monty_exception(Some(&sig_hint)))
                    }
                    Ok(kwargs) => {
                        host_calls += 1;
                        let call_no = host_calls;
                        let already_listed: std::collections::BTreeSet<String> = notices
                            .iter()
                            .flat_map(|notice| &notice.completeness.withheld_listed)
                            .map(|entry| entry.path.clone())
                            .collect();
                        let mut attempt = backend.execute_op_with_completeness(
                            op,
                            kwargs.clone(),
                            &already_listed,
                        );
                        while matches!(&attempt, Err(err) if err.kind == INDEX_LOADING)
                            && !trail.ready_left.is_zero()
                        {
                            let pause = trail.ready_left.min(READY_POLL);
                            std::thread::sleep(pause);
                            trail.ready_left -= pause;
                            attempt = backend.execute_op_with_completeness(
                                op,
                                kwargs.clone(),
                                &already_listed,
                            );
                        }
                        match attempt {
                            Ok(mut result) => {
                                result.withheld.retain(|meta| {
                                    !notices.iter().any(|notice| notice.withheld.contains(meta))
                                });
                                result
                                    .completeness
                                    .withheld_listed
                                    .retain(|entry| !already_listed.contains(&entry.path));
                                if !result.completeness.is_empty() || !result.withheld.is_empty() {
                                    notices.push(super::CodeReadNotice {
                                        call: call_no,
                                        op,
                                        completeness: result.completeness,
                                        withheld: result.withheld,
                                    });
                                }
                                for note in result.notes {
                                    trail.note(call_no, op, note);
                                }
                                let val = result.value;
                                let converted = json_to_monty(&val);
                                match converted {
                                    Ok(obj) => {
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
                                backend_err.withheld.retain(|meta| {
                                    !notices.iter().any(|notice| notice.withheld.contains(meta))
                                });
                                if !backend_err.withheld.is_empty() {
                                    notices.push(super::CodeReadNotice {
                                        call: call_no,
                                        op,
                                        completeness: super::CodeReadCompleteness::default(),
                                        withheld: std::mem::take(&mut backend_err.withheld),
                                    });
                                }
                                for note in std::mem::take(&mut backend_err.notes) {
                                    trail.note(call_no, op, note);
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

                if started.elapsed() > max_wall_duration {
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
                if started.elapsed() > max_wall_duration {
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
                let path = if limits.allow_spill_files {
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

    ExecuteOutcome {
        status: ExecuteStatus::Error,
        value: None,
        stdout: capped_stdout,
        calls,
        duration_ms,
        notices: Vec::new(),
        output_bytes: stdout_buf.len(),
        truncated: stdout_truncated.then_some(true),
        total_bytes,
        spill_path,
        error: Some(error_info),
        notes: Vec::new(),
        partial: None,
        failed_calls: 0,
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
    // Serialize `value` once to compact JSON, then drop the tree iteratively so we
    // never serialize it a second time or risk stack overflow on Drop.
    let value_json_str = serde_json::to_string(&value).unwrap_or_else(|_| "null".to_owned());
    let total_bytes = value_json_str.len().saturating_add(stdout_buf.len());
    let lean_text = limits
        .lean_output
        .then(|| render_lean_with_stdout(&value, &stdout_buf));
    let inline_chars = match &lean_text {
        Some(text) => text.chars().count(),
        None => value_json_str
            .chars()
            .count()
            .saturating_add(stdout_buf.chars().count()),
    };

    if inline_chars <= limits.max_output_chars {
        return ExecuteOutcome {
            status: ExecuteStatus::Ok,
            value: Some(value),
            stdout: stdout_buf,
            calls,
            duration_ms,
            notices: Vec::new(),
            output_bytes: total_bytes,
            truncated: None,
            spill_path: None,
            total_bytes: None,
            error: None,
            notes: Vec::new(),
            partial: None,
            failed_calls: 0,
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

    let max = limits.max_output_chars;
    let mut notes = Vec::new();
    let stdout = cut_lines(&stdout_buf, max / 2);
    let stdout_note = (stdout.len() < stdout_buf.len()).then(|| {
        format!(
            "stdout cut to fit {max} chars: {} of {} lines shown.",
            stdout.lines().count(),
            stdout_buf.lines().count()
        )
    });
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
            "value cut to fit {max} chars: {shown} shown; narrow with limit=, path_prefix= or slicing."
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
        output_bytes: total_bytes,
        truncated: Some(true),
        spill_path,
        total_bytes: Some(total_bytes),
        error: None,
        notes,
        partial: None,
        failed_calls: 0,
        failure_kinds: Vec::new(),
        lean_text,
    }
}

const LEAN_STDOUT_LABEL: &str = "\nstdout:\n";

fn json_chars(value: &Value) -> usize {
    serde_json::to_string(value).map_or(0, |text| text.chars().count())
}

fn json_len(value: &Value) -> usize {
    let mut counter = ByteBudget { left: usize::MAX };
    let _ = serde_json::to_writer(&mut counter, value);
    usize::MAX - counter.left
}

fn cut_lines(text: &str, max_chars: usize) -> &str {
    let Some((end, _)) = text.char_indices().nth(max_chars) else {
        return text;
    };
    let prefix = &text[..end];
    prefix
        .rfind('\n')
        .map_or(prefix, |newline| &text[..=newline])
}

struct Fit {
    value: Value,
    rows: (usize, usize),
    entries: (usize, usize),
    lines: (usize, usize),
}

impl Fit {
    fn shown(&self) -> Option<String> {
        let parts: Vec<String> = [
            (self.rows, "rows"),
            (self.entries, "entries"),
            (self.lines, "lines"),
        ]
        .into_iter()
        .filter(|((_, total), _)| *total > 0)
        .map(|((kept, total), unit)| format!("{kept} of {total} {unit}"))
        .collect();
        (!parts.is_empty()).then(|| parts.join(" and "))
    }
}

#[derive(Clone)]
enum Step {
    Key(String),
    Index(usize),
}

#[derive(Clone, Copy)]
enum Cut {
    Rows,
    Entries,
    Lines,
}

fn fit_value(mut value: Value, budget: usize, measure: &dyn Fn(&Value) -> usize) -> Fit {
    let mut fit = Fit {
        value: Value::Null,
        rows: (0, 0),
        entries: (0, 0),
        lines: (0, 0),
    };
    loop {
        let size = measure(&value);
        if size <= budget {
            break;
        }
        let Some((path, cut)) = trim_target(&value, size - budget) else {
            break;
        };
        let Some((kept, total)) = trim_at(&mut value, &path, budget, measure) else {
            break;
        };
        let tally = match cut {
            Cut::Rows => &mut fit.rows,
            Cut::Entries => &mut fit.entries,
            Cut::Lines => &mut fit.lines,
        };
        tally.0 += kept;
        tally.1 += total;
    }
    fit.value = value;
    fit
}

fn trim_target(value: &Value, overshoot: usize) -> Option<(Vec<Step>, Cut)> {
    let array = |node: &Value| matches!(node, Value::Array(items) if !items.is_empty());
    let long_text =
        |node: &Value| matches!(node, Value::String(text) if text.chars().count() >= overshoot);
    let object = |node: &Value| matches!(node, Value::Object(map) if !map.is_empty());
    let text = |node: &Value| matches!(node, Value::String(text) if !text.is_empty());
    largest_node(value, &array)
        .map(|path| (path, Cut::Rows))
        .or_else(|| largest_node(value, &long_text).map(|path| (path, Cut::Lines)))
        .or_else(|| largest_node(value, &object).map(|path| (path, Cut::Entries)))
        .or_else(|| largest_node(value, &text).map(|path| (path, Cut::Lines)))
}

fn largest_node(value: &Value, wanted: &dyn Fn(&Value) -> bool) -> Option<Vec<Step>> {
    let mut best: Option<(usize, Vec<Step>)> = None;
    let mut path = Vec::new();
    visit_nodes(value, &mut path, &mut |node, path| {
        if wanted(node) {
            let size = json_len(node);
            if best.as_ref().is_none_or(|(seen, _)| size > *seen) {
                best = Some((size, path.to_vec()));
            }
        }
    });
    best.map(|(_, path)| path)
}

fn visit_nodes(value: &Value, path: &mut Vec<Step>, seen: &mut dyn FnMut(&Value, &[Step])) {
    seen(value, path);
    match value {
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                path.push(Step::Index(index));
                visit_nodes(item, path, seen);
                path.pop();
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                path.push(Step::Key(key.clone()));
                visit_nodes(item, path, seen);
                path.pop();
            }
        }
        _ => {}
    }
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

fn leading(original: &Value, count: usize) -> Value {
    match original {
        Value::Array(items) => Value::Array(items[..count.min(items.len())].to_vec()),
        Value::Object(map) => Value::Object(
            map.iter()
                .take(count)
                .map(|(key, item)| (key.clone(), item.clone()))
                .collect(),
        ),
        Value::String(text) => {
            let cut = cut_lines(text, count);
            let cut = if cut.len() < text.len() {
                cut.strip_suffix('\n').unwrap_or(cut)
            } else {
                cut
            };
            Value::String(cut.to_owned())
        }
        other => other.clone(),
    }
}

fn units(value: &Value) -> usize {
    match value {
        Value::Array(items) => items.len(),
        Value::Object(map) => map.len(),
        Value::String(text) => text.lines().count(),
        _ => 0,
    }
}

fn trim_at(
    value: &mut Value,
    path: &[Step],
    budget: usize,
    measure: &dyn Fn(&Value) -> usize,
) -> Option<(usize, usize)> {
    let original = std::mem::take(slot_mut(value, path)?);
    let span = match &original {
        Value::String(text) => text.chars().count(),
        other => units(other),
    };
    let mut fits = |count: usize| {
        if let Some(slot) = slot_mut(value, path) {
            *slot = leading(&original, count);
        }
        measure(value) <= budget
    };
    let (mut low, mut high) = (0usize, span);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if fits(mid) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let kept = leading(&original, low);
    let shown = (units(&kept), units(&original));
    *slot_mut(value, path)? = kept;
    drop_json_iteratively(original);
    Some(shown)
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

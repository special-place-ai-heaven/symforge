//! #1021 IX-22 / IX-23: periodic checkpoint capture must not starve standalone
//! Code Mode reads or skip periodic intervals forever under guarded nested
//! traffic.
//!
//! The tests drive the real standalone MCP stdio binary. The pre-existing
//! release clamp keeps the periodic interval at 30 s; the deterministic
//! candidate seam `SYMFORGE_TEST_CHECKPOINT_INTERVAL_MS` shortens it in debug
//! builds. The baseline ignores that seam, so its cases use the real 30 s
//! interval and the fixture is large enough that dismissal reconciliation
//! naturally reindexes a multi-megabyte source file while holding the
//! activation lane. The candidate's shorter interval keeps the green run fast.

#![cfg(feature = "server")]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

const TEST_INTERVAL_MS: u64 = 400;
const PAYLOAD_FUNCTIONS: usize = 50_000;
const BARRIER_INTERVAL_MS: u64 = 12_000;
const PROBE_SCRIPT: &str = r#"search_symbols(query="checkpoint_probe")"#;
const RECONCILE_MARKER: &str = "reconcile_probe_marker_1021";
/// How long after the tick following the settle write the reconciled write may
/// take to land (#1098). A green run leaves the poll as soon as the write lands,
/// so the window only bounds how long a red run waits. Sized from data: the
/// whole test took 41.4 s on windows-native CI (PR 1135 run for 5b5976d6), so
/// the poll phase is at most that; locally on Windows it is 9.6-10.8 s idle and
/// 15.1-18.1 s with 4 Idle burners. 90 s is over 2x the CI whole-test time.
/// Per-phase times are printed on every run and in every failure message.
const RECONCILE_POLL_WINDOW: Duration = Duration::from_secs(90);
const READ_LATENCY_BOUND: Duration = Duration::from_millis(900);
const READ_TIMEOUT: Duration = Duration::from_secs(30);

static SERIAL: Mutex<()> = Mutex::new(());

fn serial_guard() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = symforge::process_util::hidden_command("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap_or_else(|error| panic!("spawn git {args:?} in {}: {error}", cwd.display()));
    assert!(
        output.status.success(),
        "git {args:?} in {} failed:\nstdout:\n{}\nstderr:\n{}",
        cwd.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn write_file(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture directory");
    }
    std::fs::write(path, contents).expect("write fixture file");
}

fn payload_source(functions: usize) -> String {
    let mut source = String::with_capacity(functions * 72);
    for index in 0..functions {
        source.push_str(&format!(
            "pub fn payload_{index:05}(value: usize) -> usize {{\n    value + {}\n}}\n\n",
            index % 997
        ));
    }
    source
}

struct Fixture {
    _base: TempDir,
    repo: PathBuf,
    external_store: PathBuf,
    external_payload: PathBuf,
    initial_payload: String,
    store_digest_after_change: Mutex<Option<String>>,
}

impl Fixture {
    fn new() -> Self {
        Self::with_payload_functions(PAYLOAD_FUNCTIONS)
    }

    fn with_payload_functions(functions: usize) -> Self {
        let base = TempDir::new().expect("fixture base");
        let base_root = std::fs::canonicalize(base.path()).expect("canonical fixture base");
        let repo = base_root.join("repo");
        let external = base_root.join("external");
        std::fs::create_dir_all(&external).expect("create external directory");

        write_file(
            &repo,
            "src/lib.rs",
            "pub fn checkpoint_probe() -> &'static str {\n    \"checkpoint_probe\"\n}\n",
        );
        write_file(&repo, "src/payload.rs", &payload_source(functions));
        write_file(
            &repo,
            ".symforge/secret-dismissals.json",
            "{\"records\":[]}\n",
        );
        write_file(&repo, ".gitignore", "target/\n");

        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        git(&repo, &["config", "user.name", "SymForge Fixture"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        git(&repo, &["config", "core.autocrlf", "false"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "fixture baseline"]);

        let external_store = external.join("secret-dismissals.json");
        let external_payload = external.join("payload.rs");
        std::fs::hard_link(
            repo.join(".symforge/secret-dismissals.json"),
            &external_store,
        )
        .expect("hard-link dismissal store outside watched checkout");
        std::fs::hard_link(repo.join("src/payload.rs"), &external_payload)
            .expect("hard-link payload outside watched checkout");

        let initial_payload =
            std::fs::read_to_string(repo.join("src/payload.rs")).expect("read initial payload");
        Self {
            _base: base,
            repo,
            external_store,
            external_payload,
            initial_payload,
            store_digest_after_change: Mutex::new(None),
        }
    }

    fn changed_store_bytes() -> String {
        let record = r#"{"path":"src/payload.rs","line_digest":"d","rule_id":"r"}"#;
        let mut store = String::from("{\"records\":[");
        for index in 0..3_300 {
            if index > 0 {
                store.push(',');
            }
            store.push_str(record);
        }
        store.push_str("]}\n");
        assert!(
            store.len() < 256 * 1024,
            "dismissal store must stay under the loader cap: {} bytes",
            store.len()
        );
        store
    }

    fn write_changed_store_and_payload_through_external_links(&self) {
        std::fs::write(&self.external_store, Self::changed_store_bytes())
            .expect("write changed dismissal store through external hardlink");
        let mut changed_payload = self.initial_payload.clone();
        changed_payload.push_str(&format!(
            "pub fn {RECONCILE_MARKER}() -> &'static str {{\n    \"reconciled_1021\"\n}}\n"
        ));
        std::fs::write(&self.external_payload, changed_payload)
            .expect("write changed payload through external hardlink");
        let digest = symforge::knowledge::secret_dismissals::dismissal_store_digest(&self.repo);
        *self.store_digest_after_change.lock().unwrap() = Some(digest);
    }

    fn snapshot_path(&self) -> PathBuf {
        self.repo.join(".symforge/index.bin")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProjectIdentity {
    project_id: String,
    project_name: String,
    canonical_root: String,
}

fn project_identity(envelope: &Value, label: &str) -> Result<ProjectIdentity, String> {
    let receipts = envelope["receipts"]
        .as_array()
        .ok_or_else(|| format!("{label}: envelope has no receipts array: {envelope}"))?;
    let project = receipts
        .iter()
        .find_map(|receipt| {
            (receipt["source"] == json!("project"))
                .then(|| receipt.get("project"))
                .flatten()
                .filter(|project| project.is_object())
        })
        .ok_or_else(|| format!("{label}: no project receipt in {envelope}"))?;
    Ok(ProjectIdentity {
        project_id: project["project_id"]
            .as_str()
            .ok_or_else(|| format!("{label}: project missing project_id: {project}"))?
            .to_owned(),
        project_name: project["project_name"]
            .as_str()
            .ok_or_else(|| format!("{label}: project missing project_name: {project}"))?
            .to_owned(),
        canonical_root: project["canonical_root"]
            .as_str()
            .ok_or_else(|| format!("{label}: project missing canonical_root: {project}"))?
            .to_owned(),
    })
}

#[derive(Debug)]
struct ScriptReply {
    envelope: Value,
    text: String,
    elapsed: Duration,
}

struct Client {
    child: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    pending: Arc<Mutex<HashMap<u64, Sender<Value>>>>,
    next_id: AtomicU64,
    logs: Arc<Mutex<Vec<(Instant, String)>>>,
    stdout_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    stderr_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    finished: AtomicBool,
    _control_home: TempDir,
}

impl Client {
    fn start(fixture: &Fixture, extra_env: &[(&str, &str)]) -> Arc<Self> {
        let control_home = TempDir::new().expect("private SYMFORGE_HOME");
        let mut command = symforge::process_util::hidden_command(env!("CARGO_BIN_EXE_symforge"));
        command
            .current_dir(&fixture.repo)
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .env("SYMFORGE_NO_DAEMON", "1")
            .env("SYMFORGE_DAEMON_AUTOSPAWN", "off")
            .env("SYMFORGE_RECONCILE_INTERVAL", "0")
            .env("SYMFORGE_CHECKPOINT_INTERVAL_SECS", "30")
            .env(
                "SYMFORGE_TEST_CHECKPOINT_INTERVAL_MS",
                TEST_INTERVAL_MS.to_string(),
            )
            .env("SYMFORGE_HOME", control_home.path())
            .env("SYMFORGE_SURFACE", "code")
            .env("SYMFORGE_CODE_OUTPUT", "json")
            .env("SYMFORGE_WORKSPACE_ROOT", &fixture.repo)
            .env_remove("SYMFORGE_TOOLS");
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn standalone symforge MCP server");
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let stderr = child.stderr.take().expect("child stderr");

        let pending: Arc<Mutex<HashMap<u64, Sender<Value>>>> = Arc::new(Mutex::new(HashMap::new()));
        let logs: Arc<Mutex<Vec<(Instant, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let pending_reader = Arc::clone(&pending);
        let logs_reader = Arc::clone(&logs);

        let stdout_thread = std::thread::spawn(move || read_stdout(stdout, pending_reader));
        let stderr_thread = std::thread::spawn(move || read_stderr(stderr, logs_reader));

        let client = Arc::new(Self {
            child: Mutex::new(child),
            stdin: Mutex::new(Some(stdin)),
            pending,
            next_id: AtomicU64::new(1),
            logs,
            stdout_thread: Mutex::new(Some(stdout_thread)),
            stderr_thread: Mutex::new(Some(stderr_thread)),
            finished: AtomicBool::new(false),
            _control_home: control_home,
        });
        client.handshake();
        client.wait_ready();
        client
    }

    fn write_message(&self, message: Value) {
        let mut stdin_guard = self.stdin.lock().unwrap();
        let stdin = stdin_guard.as_mut().expect("child stdin still open");
        serde_json::to_writer(&mut *stdin, &message).expect("write JSON-RPC message");
        stdin.write_all(b"\n").expect("write newline");
        stdin.flush().expect("flush stdin");
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = channel();
        self.pending.lock().unwrap().insert(id, sender);
        self.write_message(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let message = match receiver.recv_timeout(timeout) {
            Ok(message) => message,
            Err(RecvTimeoutError::Timeout) => {
                self.pending.lock().unwrap().remove(&id);
                return Err(format!(
                    "{method} request {id} timed out after {timeout:?}; stderr tail:\n{}",
                    self.log_tail(40)
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.pending.lock().unwrap().remove(&id);
                return Err(format!(
                    "{method} request {id} lost its response channel; stderr tail:\n{}",
                    self.log_tail(40)
                ));
            }
        };
        if let Some(error) = message.get("error") {
            return Err(format!("JSON-RPC error for {method} request {id}: {error}"));
        }
        message
            .get("result")
            .cloned()
            .ok_or_else(|| format!("response {id} has no result: {message}"))
    }

    fn call_tool(&self, name: &str, arguments: Value, timeout: Duration) -> Result<Value, String> {
        self.request(
            "tools/call",
            json!({"name": name, "arguments": arguments}),
            timeout,
        )
    }

    fn script_json(&self, code: &str, timeout: Duration) -> Result<ScriptReply, String> {
        let started = Instant::now();
        let tool = self.call_tool("code_execute", json!({"code": code}), timeout)?;
        let elapsed = started.elapsed();
        let text = tool["content"]
            .as_array()
            .and_then(|blocks| blocks.first())
            .and_then(|block| block["text"].as_str())
            .ok_or_else(|| format!("MCP tool result has no text content: {tool}"))?
            .to_owned();
        if tool["isError"] == json!(true) {
            return Err(format!("code_execute returned isError=true: {text}"));
        }
        let envelope: Value = serde_json::from_str(&text)
            .map_err(|error| format!("expected code_execute JSON envelope ({error}): {text}"))?;
        Ok(ScriptReply {
            envelope,
            text,
            elapsed,
        })
    }

    fn handshake(&self) {
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "checkpoint-fairness", "version": "0.1.0"},
                }),
                Duration::from_secs(30),
            )
            .unwrap_or_else(|error| panic!("initialize failed: {error}"));
        assert!(result.is_object(), "unexpected initialize result: {result}");
        self.write_message(json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {},
        }));
    }

    fn wait_ready(&self) -> ScriptReply {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let last = match self.script_json(PROBE_SCRIPT, Duration::from_secs(30)) {
                Ok(reply)
                    if reply.envelope["status"] == json!("ok")
                        && reply.text.contains("checkpoint_probe") =>
                {
                    return reply;
                }
                Ok(reply) => format!("unexpected reply: {}", reply.text),
                Err(error) => error,
            };
            assert!(
                Instant::now() < deadline,
                "standalone index never became ready; last={last}; stderr tail:\n{}",
                self.log_tail(40)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn log_tail(&self, count: usize) -> String {
        let logs = self.logs.lock().unwrap();
        let start = logs.len().saturating_sub(count);
        logs[start..]
            .iter()
            .map(|(_, line)| line.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn log_mark(&self) -> usize {
        self.logs.lock().unwrap().len()
    }

    fn lines_since(&self, mark: usize) -> Vec<String> {
        let logs = self.logs.lock().unwrap();
        logs.iter()
            .skip(mark)
            .map(|(_, line)| line.clone())
            .collect()
    }

    fn periodic_write_count_since(&self, mark: usize) -> usize {
        self.lines_since(mark)
            .into_iter()
            .filter(|line| line.contains("periodic checkpoint wrote .symforge/index.bin"))
            .count()
    }

    fn periodic_failures_since(&self, mark: usize) -> Vec<String> {
        self.lines_since(mark)
            .into_iter()
            .filter(|line| line.contains("periodic checkpoint failed"))
            .collect()
    }

    fn wait_for_periodic_write_after(&self, mark: usize, wait: Duration) -> (Instant, String) {
        let deadline = Instant::now() + wait;
        loop {
            {
                let logs = self.logs.lock().unwrap();
                if let Some((at, line)) = logs.iter().skip(mark).find(|(_, line)| {
                    line.contains("periodic checkpoint wrote .symforge/index.bin")
                }) {
                    return (*at, line.clone());
                }
            }
            assert!(
                Instant::now() < deadline,
                "periodic checkpoint write log never appeared; stderr tail:\n{}",
                self.log_tail(60)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_enabled_timing(&self, wait: Duration) -> (Instant, Duration) {
        let deadline = Instant::now() + wait;
        loop {
            {
                let logs = self.logs.lock().unwrap();
                if let Some((at, line)) = logs
                    .iter()
                    .find(|(_, line)| line.contains("periodic checkpointing enabled"))
                {
                    let interval = parse_enabled_interval(line);
                    return (*at, interval);
                }
            }
            assert!(
                Instant::now() < deadline,
                "periodic checkpointing enabled log never appeared; stderr tail:\n{}",
                self.log_tail(40)
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn shutdown(&self) {
        if self.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stdin.lock().unwrap().take();
        let mut child = self.child.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(_) => break,
            }
        }
        drop(child);
        if let Some(thread) = self.stdout_thread.lock().unwrap().take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.stderr_thread.lock().unwrap().take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(stdin) = self.stdin.lock().unwrap().take() {
            drop(stdin);
        }
        if !self.finished.load(Ordering::SeqCst) {
            let mut child = self.child.lock().unwrap();
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn read_stdout(stdout: ChildStdout, pending: Arc<Mutex<HashMap<u64, Sender<Value>>>>) {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Ok(message) = serde_json::from_str::<Value>(line.trim())
                    && let Some(id) = message.get("id").and_then(Value::as_u64)
                    && let Some(sender) = pending.lock().unwrap().remove(&id)
                {
                    let _ = sender.send(message);
                }
            }
        }
    }
    pending.lock().unwrap().clear();
}

fn read_stderr(stderr: ChildStderr, logs: Arc<Mutex<Vec<(Instant, String)>>>) {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => logs
                .lock()
                .unwrap()
                .push((Instant::now(), line.trim_end().to_owned())),
        }
    }
}

fn parse_enabled_interval(line: &str) -> Duration {
    let secs = line
        .split("interval_secs=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(30);
    if secs == 0 {
        Duration::from_millis(TEST_INTERVAL_MS)
    } else {
        Duration::from_secs(secs)
    }
}

fn snapshot_contains_marker(fixture: &Fixture) -> bool {
    std::fs::read(fixture.snapshot_path())
        .map(|bytes| {
            bytes
                .windows(RECONCILE_MARKER.len())
                .any(|window| window == RECONCILE_MARKER.as_bytes())
        })
        .unwrap_or(false)
}

fn assert_probe_reply(
    reply: &ScriptReply,
    baseline: &ProjectIdentity,
    label: &str,
) -> Result<(), String> {
    if reply.envelope["status"] != json!("ok") {
        return Err(format!("{label}: status not ok: {}", reply.text));
    }
    if !reply.text.contains("checkpoint_probe") {
        return Err(format!(
            "{label}: answer missing checkpoint_probe: {}",
            reply.text
        ));
    }
    let identity = project_identity(&reply.envelope, label)?;
    if &identity != baseline {
        return Err(format!(
            "{label}: project identity changed: got {identity:?}, baseline {baseline:?}"
        ));
    }
    if identity.canonical_root.is_empty() || identity.project_id.is_empty() {
        return Err(format!("{label}: invalid project identity: {identity:?}"));
    }
    Ok(())
}

fn sleep_until(deadline: Instant) {
    if let Some(remaining) = deadline.checked_duration_since(Instant::now())
        && !remaining.is_zero()
    {
        std::thread::sleep(remaining);
    }
}

fn wait_for_barrier(directory: &Path, stage: &str, wait: Duration) {
    let ready = directory.join(format!("{stage}.ready"));
    let deadline = Instant::now() + wait;
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "checkpoint barrier stage {stage:?} never became ready; files: {:?}",
            std::fs::read_dir(directory)
                .map(|entries| {
                    entries
                        .filter_map(Result::ok)
                        .map(|entry| entry.file_name())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn release_barrier(directory: &Path, stage: &str) {
    std::fs::write(directory.join(format!("{stage}.release")), b"")
        .unwrap_or_else(|error| panic!("release checkpoint barrier stage {stage:?}: {error}"));
}

/// The one periodic-checkpoint refusal that is fail-closed by design:
/// `build_snapshot` (src/live_index/persist.rs) bails with this text while the
/// changed source is not yet republished, and the next tick retries.
const BY_DESIGN_REFUSAL: &str =
    "source identity or version advanced while the published generation was checkpointed";

fn is_by_design_refusal(failure_line: &str) -> bool {
    failure_line.contains(BY_DESIGN_REFUSAL)
}

/// The first periodic failure line that is not the by-design source-identity refusal.
fn first_unexpected_failure(failures: &[String]) -> Option<&String> {
    failures.iter().find(|line| !is_by_design_refusal(line))
}

/// Where the error the live test reports first was seen.
#[derive(Debug, PartialEq, Eq)]
enum ErrorOrigin {
    /// In a poll iteration, where `poll_step` rejected it.
    SamePoll,
    /// Only in the failure lines collected after the poll ended.
    FinalOnly,
}

/// The unexpected error the live test must report first, shared by the live test and its regression
/// tests. `same_poll` is the line `poll_step` rejected inside the loop, if any; `final_failures` are
/// the lines collected after the loop. The error seen first in time wins: a same-poll error is never
/// replaced by a later line from the final collection.
fn first_error(
    same_poll: Option<&String>,
    final_failures: &[String],
) -> Option<(ErrorOrigin, String)> {
    if let Some(line) = same_poll {
        return Some((ErrorOrigin::SamePoll, line.clone()));
    }
    first_unexpected_failure(final_failures).map(|line| (ErrorOrigin::FinalOnly, line.clone()))
}

/// The judgement the live test makes after the poll, shared with its caller-level tests: the
/// unexpected error seen first is the primary failure, ahead of the missing-write check and the read
/// failures. `context` is appended to every message (timing, writes, latencies, log tail).
fn reconcile_verdict(
    periodic_progress: bool,
    same_poll_error: Option<&String>,
    final_failures: &[String],
    read_failures: &[String],
    context: &str,
) -> Result<(), String> {
    if let Some((origin, line)) = first_error(same_poll_error, final_failures) {
        let seen = match origin {
            ErrorOrigin::SamePoll => "rejected in the poll iteration that saw it",
            ErrorOrigin::FinalOnly => "first seen in the final collection",
        };
        let later = final_failures
            .iter()
            .filter(|other| !is_by_design_refusal(other) && other.as_str() != line)
            .count();
        return Err(format!(
            "periodic checkpoint failed for a reason other than the by-design source-identity refusal ({seen}): {line}; {later} other unexpected line(s) in the final collection; timing: {context}"
        ));
    }
    if !periodic_progress {
        return Err(format!(
            "periodic checkpoint did not write the reconciled snapshot; timing: {context}; failures={final_failures:?}"
        ));
    }
    if !read_failures.is_empty() {
        return Err(format!(
            "interactive reads failed during reconcile: {read_failures:?}; timing: {context}"
        ));
    }
    Ok(())
}

/// What one iteration of the reconcile poll decides from the periodic log and the snapshot.
#[derive(Debug, PartialEq, Eq)]
enum PollStep {
    /// The reconciled write landed and nothing unexpected was logged.
    Landed,
    /// Nothing decisive yet: poll again.
    KeepPolling,
    /// A periodic checkpoint failed for a reason other than the by-design refusal.
    Failed(String),
}

/// The decision the poll loop takes every iteration, shared by the loop and its regression
/// tests. `periodic_writes` counts the periodic writes logged since the change, `marker_in_snapshot`
/// is whether the reconciled marker is in the snapshot (only read when a write was logged), and
/// `failures` are the periodic failure lines logged since the change. An unexpected failure is
/// rejected first, so a landed write in the same poll cannot hide it.
fn poll_step(periodic_writes: usize, marker_in_snapshot: bool, failures: &[String]) -> PollStep {
    if let Some(other) = first_unexpected_failure(failures) {
        return PollStep::Failed(other.clone());
    }
    if periodic_writes > 0 && marker_in_snapshot {
        PollStep::Landed
    } else {
        PollStep::KeepPolling
    }
}

#[test]
fn only_the_source_identity_refusal_is_tolerated() {
    assert!(is_by_design_refusal(
        "WARN periodic checkpoint failed: source identity or version advanced while the published generation was checkpointed"
    ));
    assert!(!is_by_design_refusal(
        "WARN periodic checkpoint failed: injected disk full while writing the checkpoint"
    ));
    assert!(!is_by_design_refusal("WARN periodic checkpoint failed: "));
}

const REFUSAL_LINE: &str = "WARN periodic checkpoint failed: source identity or version advanced while the published generation was checkpointed";
const OTHER_LINE: &str =
    "WARN periodic checkpoint failed: injected disk full while writing the checkpoint";

#[test]
fn poll_step_fails_on_an_unexpected_error_even_when_the_write_landed() {
    let failures = vec![OTHER_LINE.to_string()];
    assert_eq!(
        poll_step(1, true, &failures),
        PollStep::Failed(OTHER_LINE.to_string()),
        "a landed write with the marker must not excuse another periodic checkpoint failure logged in the same poll"
    );
}

#[test]
fn poll_step_tolerates_the_source_identity_refusal_alongside_a_landed_write() {
    let failures = vec![REFUSAL_LINE.to_string()];
    assert_eq!(poll_step(1, true, &failures), PollStep::Landed);
}

#[test]
fn poll_step_keeps_polling_through_the_refusal_until_the_write_lands() {
    let failures = vec![REFUSAL_LINE.to_string()];
    assert_eq!(poll_step(0, false, &failures), PollStep::KeepPolling);
    assert_eq!(poll_step(1, false, &failures), PollStep::KeepPolling);
    assert_eq!(poll_step(1, true, &failures), PollStep::Landed);
}

#[test]
fn poll_step_first_marker_miss_then_hit_still_fails_on_a_later_error() {
    assert_eq!(poll_step(1, false, &[]), PollStep::KeepPolling);
    let failures = vec![OTHER_LINE.to_string()];
    assert_eq!(
        poll_step(1, true, &failures),
        PollStep::Failed(OTHER_LINE.to_string()),
        "the iteration that finally sees the marker must still reject an error logged since the miss"
    );
}

#[test]
fn poll_step_reports_the_first_unexpected_line_among_tolerated_ones() {
    let failures = vec![
        REFUSAL_LINE.to_string(),
        OTHER_LINE.to_string(),
        REFUSAL_LINE.to_string(),
    ];
    assert_eq!(
        poll_step(1, true, &failures),
        PollStep::Failed(OTHER_LINE.to_string())
    );
}

const OTHER_LINE_2: &str =
    "WARN periodic checkpoint failed: injected permission denied while renaming the checkpoint";

#[test]
fn first_error_reports_a_late_unexpected_error_even_after_the_write_landed() {
    let failures = vec![OTHER_LINE.to_string()];
    assert_eq!(
        first_error(None, &failures),
        Some((ErrorOrigin::FinalOnly, OTHER_LINE.to_string())),
        "an unexpected error first visible in the final collection must not be excused by the landed write"
    );
}

#[test]
fn first_error_reports_the_error_the_poll_rejected_as_the_primary_diagnostic() {
    let same_poll = OTHER_LINE.to_string();
    assert_eq!(
        first_error(Some(&same_poll), &[]),
        Some((ErrorOrigin::SamePoll, OTHER_LINE.to_string())),
        "an error rejected inside the poll must be what the test reports, not a generic missing-write message"
    );
}

#[test]
fn first_error_keeps_the_same_poll_error_ahead_of_a_different_later_one() {
    let same_poll = OTHER_LINE.to_string();
    let failures = vec![OTHER_LINE_2.to_string()];
    assert_eq!(
        first_error(Some(&same_poll), &failures),
        Some((ErrorOrigin::SamePoll, OTHER_LINE.to_string())),
        "two distinct errors: the one seen first in the poll is primary"
    );
}

#[test]
fn first_error_keeps_the_same_poll_error_when_the_final_list_repeats_it() {
    let same_poll = OTHER_LINE.to_string();
    let failures = vec![OTHER_LINE.to_string()];
    assert_eq!(
        first_error(Some(&same_poll), &failures),
        Some((ErrorOrigin::SamePoll, OTHER_LINE.to_string()))
    );
}

#[test]
fn first_error_reports_the_first_unexpected_final_line_among_tolerated_ones() {
    let failures = vec![
        REFUSAL_LINE.to_string(),
        OTHER_LINE.to_string(),
        REFUSAL_LINE.to_string(),
        OTHER_LINE_2.to_string(),
    ];
    assert_eq!(
        first_error(None, &failures),
        Some((ErrorOrigin::FinalOnly, OTHER_LINE.to_string()))
    );
}

#[test]
fn first_error_tolerates_the_source_identity_refusal() {
    let failures = vec![REFUSAL_LINE.to_string()];
    assert_eq!(first_error(None, &failures), None);
}

#[test]
fn first_error_accepts_an_empty_collection() {
    assert_eq!(first_error(None, &[]), None);
}

const PRIMARY_PREFIX: &str =
    "periodic checkpoint failed for a reason other than the by-design source-identity refusal";

#[test]
fn reconcile_verdict_reports_a_final_only_error_first_even_when_the_write_landed() {
    let failures = vec![OTHER_LINE.to_string()];
    let message =
        reconcile_verdict(true, None, &failures, &[], "ctx").expect_err("a late error must fail");
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (first seen in the final collection): {OTHER_LINE};"
        )),
        "the primary failure must lead the message: {message}"
    );
}

#[test]
fn reconcile_verdict_reports_a_same_poll_error_before_the_missing_progress() {
    let same_poll = OTHER_LINE.to_string();
    let message = reconcile_verdict(false, Some(&same_poll), &[], &[], "ctx")
        .expect_err("a same-poll error must fail");
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (rejected in the poll iteration that saw it): {OTHER_LINE};"
        )),
        "the same-poll error must lead the message, not the missing-write check: {message}"
    );
}

#[test]
fn reconcile_verdict_keeps_the_same_poll_error_ahead_of_a_different_later_one() {
    let same_poll = OTHER_LINE.to_string();
    let failures = vec![OTHER_LINE_2.to_string()];
    let message = reconcile_verdict(false, Some(&same_poll), &failures, &[], "ctx")
        .expect_err("two errors must fail");
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (rejected in the poll iteration that saw it): {OTHER_LINE}; 1 other unexpected line(s)"
        )),
        "the error seen first leads and the later one is counted: {message}"
    );
}

#[test]
fn reconcile_verdict_reports_missing_progress_when_no_error_was_logged() {
    let message = reconcile_verdict(false, None, &[], &[], "ctx").expect_err("no write must fail");
    assert!(
        message.starts_with("periodic checkpoint did not write the reconciled snapshot"),
        "{message}"
    );
}

#[test]
fn reconcile_verdict_accepts_a_landed_poll_with_only_the_tolerated_refusal() {
    let failures = vec![REFUSAL_LINE.to_string()];
    assert_eq!(reconcile_verdict(true, None, &failures, &[], "ctx"), Ok(()));
}

#[test]
fn reconcile_verdict_accepts_a_clean_landed_poll() {
    assert_eq!(reconcile_verdict(true, None, &[], &[], "ctx"), Ok(()));
}

#[test]
fn reconcile_verdict_reports_read_failures_after_progress_and_errors() {
    let reads = vec!["interactive read failed: timeout".to_string()];
    let message =
        reconcile_verdict(true, None, &[], &reads, "ctx").expect_err("read failures must fail");
    assert!(
        message.starts_with("interactive reads failed during reconcile"),
        "{message}"
    );
}

#[test]
fn slow_periodic_dismissal_reconcile_does_not_block_code_mode_reads() {
    let _serial = serial_guard();
    let test_started = Instant::now();
    let fixture = Fixture::new();
    let client = Client::start(
        &fixture,
        &[(
            "SYMFORGE_TOOLS",
            "code_execute,search_symbols,status,health",
        )],
    );
    let baseline_reply = client.wait_ready();
    let ready_after = test_started.elapsed();
    let baseline =
        project_identity(&baseline_reply.envelope, "baseline").expect("baseline identity");
    let (_enabled_at, interval) = client.wait_enabled_timing(Duration::from_secs(60));
    // Settle after a completed periodic write so the store+payload change cannot
    // race an earlier checkpoint that captured the old dismissal digest.
    let settle_mark = client.log_mark();
    let (write_at, _) =
        client.wait_for_periodic_write_after(settle_mark, interval * 2 + Duration::from_secs(60));
    let settled_after = test_started.elapsed();
    let next_tick = write_at + interval;
    let lead = Duration::from_millis(300).min(interval / 2);
    sleep_until(next_tick - lead);
    let change_mark = client.log_mark();
    fixture.write_changed_store_and_payload_through_external_links();
    let change_at = Instant::now();
    let deadline = next_tick + RECONCILE_POLL_WINDOW;
    let mut latencies = Vec::new();
    let mut read_failures = Vec::new();
    let mut periodic_progress = false;
    let mut same_poll_error: Option<String> = None;
    let mut last_probe_text = String::new();
    while Instant::now() < deadline {
        match client.script_json(PROBE_SCRIPT, READ_TIMEOUT) {
            Ok(reply) => {
                last_probe_text = reply.text.clone();
                latencies.push(reply.elapsed);
                if let Err(error) = assert_probe_reply(&reply, &baseline, "during reconcile") {
                    read_failures.push(error);
                }
            }
            Err(error) => read_failures.push(format!("interactive read failed: {error}")),
        }
        let writes = client.periodic_write_count_since(change_mark);
        let marker_in_snapshot = writes > 0 && snapshot_contains_marker(&fixture);
        // #1098: a periodic checkpoint that refuses while the changed source has
        // not been republished (build_snapshot's source-identity check) is
        // fail-closed by design and the next tick retries, so that refusal alone
        // is not terminal. `poll_step` is the decision, shared with its regression
        // tests. The tolerated refusals are reported below, and the test still
        // fails if no reconciled write ever lands.
        let failures = client.periodic_failures_since(change_mark);
        match poll_step(writes, marker_in_snapshot, &failures) {
            PollStep::Landed => {
                periodic_progress = true;
                break;
            }
            PollStep::Failed(other) => {
                same_poll_error = Some(other);
                break;
            }
            PollStep::KeepPolling => {}
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let max_latency = latencies.iter().copied().max();
    let writes = client.periodic_write_count_since(change_mark);
    let failures = client.periodic_failures_since(change_mark);
    // Per-phase times, printed on every run and repeated in every failure
    // message of this test, so a slow CI run shows where its time went. The
    // poll window ({RECONCILE_POLL_WINDOW:?}) is measured from the tick after the
    // settle write, not from the start of the test.
    let timing = format!(
        "ready={ready_after:?} settled={settled_after:?} interval={interval:?} change_to_poll_end={:?} (poll window {RECONCILE_POLL_WINDOW:?} from the next tick) reconciled_write_landed={periodic_progress} by_design_refusals={} reads={} max_read={max_latency:?}",
        change_at.elapsed(),
        failures
            .iter()
            .filter(|line| is_by_design_refusal(line))
            .count(),
        latencies.len()
    );
    eprintln!("1098 timing (poll phase): {timing}");
    if periodic_progress && !failures.is_empty() {
        eprintln!(
            "1098 periodic checkpoint refused before the reconciled write landed ({} refusals): {failures:?}",
            failures.len()
        );
    }
    let logs_tail = client.log_tail(30);
    let context = format!(
        "{timing}; writes={writes}, latencies={latencies:?}, last_probe={last_probe_text:?}, stderr tail:\n{logs_tail}"
    );
    if let Err(message) = reconcile_verdict(
        periodic_progress,
        same_poll_error.as_ref(),
        &failures,
        &read_failures,
        &context,
    ) {
        panic!("{message}");
    }
    assert!(
        !latencies.is_empty(),
        "no interactive read was issued during reconcile; stderr tail:\n{logs_tail}"
    );
    let max_latency = max_latency.expect("read latencies non-empty");
    assert!(
        max_latency <= READ_LATENCY_BOUND,
        "Code Mode read was blocked by dismissal reconciliation: max={max_latency:?} (bound {READ_LATENCY_BOUND:?}), latencies={latencies:?}, interval={interval:?}; timing: {timing}"
    );

    let expected_digest = fixture
        .store_digest_after_change
        .lock()
        .unwrap()
        .clone()
        .expect("store digest recorded");
    let snapshot = symforge::live_index::persist::load_snapshot_for_root(&fixture.repo).expect(
        "periodic snapshot must match the reconciled dismissal store and current source identity",
    );
    assert_eq!(
        snapshot.dismissal_store_digest, expected_digest,
        "periodic snapshot must carry the reconciled dismissal binding"
    );
    assert!(
        snapshot.files.contains_key("src/payload.rs"),
        "periodic snapshot must carry the original payload binding"
    );

    // #1098: the periodic snapshot already carries the marker, so the live
    // generation had it. An empty read right afterwards is the open #1098
    // question (a read that does not see a write that was already published),
    // not something to retry into a pass. The bounded wait only classifies the
    // gap (slow publication vs lost), and the test then FAILS on any miss with
    // every envelope in the message, so a run that hits the gap is never green.
    const MARKER_RETRY_WINDOW: Duration = Duration::from_secs(20);
    let marker_started = Instant::now();
    let mut miss_log: Vec<String> = Vec::new();
    let after_marker = loop {
        let reply = client
            .script_json(
                &format!(r#"search_symbols(query="{RECONCILE_MARKER}")"#),
                Duration::from_secs(30),
            )
            .expect("post-reconcile marker read");
        if reply.text.contains(RECONCILE_MARKER) || marker_started.elapsed() >= MARKER_RETRY_WINDOW
        {
            if !miss_log.is_empty() {
                let outcome = if reply.text.contains(RECONCILE_MARKER) {
                    "FOUND"
                } else {
                    "NOT found within the retry window"
                };
                panic!(
                    "#1098: the reindexed marker read was empty {} time(s) although the periodic snapshot already carried it; marker {outcome} after {:?}. Misses:\n{}\ntiming: {timing}",
                    miss_log.len(),
                    marker_started.elapsed(),
                    miss_log.join("\n")
                );
            }
            break reply;
        }
        miss_log.push(format!(
            "miss {} after {:?}; envelope={}",
            miss_log.len() + 1,
            marker_started.elapsed(),
            reply.envelope
        ));
        std::thread::sleep(Duration::from_millis(500));
    };
    eprintln!(
        "1098 timing (total): {timing}; marker_probe={:?} total={:?}",
        marker_started.elapsed(),
        test_started.elapsed()
    );
    assert_eq!(
        after_marker.envelope["status"],
        json!("ok"),
        "post-reconcile marker read failed: {}",
        after_marker.text
    );
    assert!(
        after_marker.text.contains(RECONCILE_MARKER),
        "reconciliation must reindex the changed payload in the original project: {}",
        after_marker.text
    );
    assert_eq!(
        project_identity(&after_marker.envelope, "post-reconcile marker").unwrap(),
        baseline,
        "original project binding must remain intact after reconcile"
    );

    let after_probe = client
        .script_json(PROBE_SCRIPT, Duration::from_secs(30))
        .expect("post-reconcile probe read");
    assert_probe_reply(&after_probe, &baseline, "post-reconcile probe")
        .expect("post-reconcile probe remains intact");

    client.shutdown();
}

#[test]
fn periodic_reconcile_does_not_write_old_project_after_project_switch() {
    let _serial = serial_guard();
    let fixture = Fixture::new();
    let second = TempDir::new().expect("second project");
    let second_root = std::fs::canonicalize(second.path()).expect("canonical second project");
    write_file(
        &second_root,
        "src/lib.rs",
        "pub fn project_b_probe() -> &'static str {\n    \"project_b_probe\"\n}\n",
    );
    write_file(&second_root, ".gitignore", "target/\n");
    git(&second_root, &["init", "-q", "-b", "main"]);
    git(
        &second_root,
        &["config", "user.email", "fixture@example.invalid"],
    );
    git(&second_root, &["config", "user.name", "SymForge Fixture"]);
    git(&second_root, &["config", "commit.gpgsign", "false"]);
    git(&second_root, &["config", "core.autocrlf", "false"]);
    git(&second_root, &["add", "-A"]);
    git(&second_root, &["commit", "-q", "-m", "fixture baseline"]);

    let barrier = TempDir::new().expect("checkpoint barrier directory");
    let barrier_dir = barrier.path().to_path_buf();
    // Only the re-check is held; later writes must pass the before-write stage.
    release_barrier(&barrier_dir, "before_write");
    let interval_ms = BARRIER_INTERVAL_MS.to_string();
    let barrier_literal = barrier_dir.to_string_lossy().into_owned();
    let extra_env = [
        (
            "SYMFORGE_TOOLS",
            "code_execute,index_folder,search_symbols,status,health",
        ),
        ("SYMFORGE_TEST_CHECKPOINT_INTERVAL_MS", interval_ms.as_str()),
        (
            "SYMFORGE_TEST_CHECKPOINT_BARRIER_DIR",
            barrier_literal.as_str(),
        ),
    ];
    let client = Client::start(&fixture, &extra_env);
    let baseline_reply = client.wait_ready();
    let baseline = project_identity(&baseline_reply.envelope, "project A baseline")
        .expect("baseline identity");

    // Hold the periodic task after dismissal reconcile but before its second
    // activation acquisition/project re-check, while the activation lane is free.
    wait_for_barrier(&barrier_dir, "recheck", Duration::from_secs(60));

    let second_literal = serde_json::to_string(&second_root).expect("second path literal");
    let switch_reply = client
        .script_json(
            &format!(
                "opened = index_folder(path={second_literal}, add=False)\n{{\"opened\": opened}}"
            ),
            Duration::from_secs(60),
        )
        .unwrap_or_else(|error| {
            panic!(
                "project switch failed while periodic re-check was held: {error}; stderr tail:\n{}",
                client.log_tail(60)
            )
        });
    assert_eq!(
        switch_reply.envelope["status"],
        json!("ok"),
        "project switch was rejected while periodic re-check was held: {}; stderr tail:\n{}",
        switch_reply.text,
        client.log_tail(60)
    );
    let switch_mark = client.log_mark();
    release_barrier(&barrier_dir, "recheck");

    let b_snapshot = second_root.join(".symforge/index.bin");
    let deadline = Instant::now() + Duration::from_millis(BARRIER_INTERVAL_MS * 2 + 30_000);
    let mut b_snapshot_ready = false;
    while Instant::now() < deadline {
        if std::fs::read(&b_snapshot).is_ok_and(|bytes| {
            bytes
                .windows(b"project_b_probe".len())
                .any(|window| window == b"project_b_probe")
        }) && client.periodic_write_count_since(switch_mark) > 0
        {
            b_snapshot_ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let failures = client.periodic_failures_since(switch_mark);
    assert!(
        failures.is_empty(),
        "project switch during the held periodic re-check allowed a stale save attempt: {failures:?}; stderr tail:\n{}",
        client.log_tail(80)
    );

    let b_probe = client
        .script_json(
            r#"search_symbols(query="project_b_probe")"#,
            Duration::from_secs(30),
        )
        .expect("probe after project switch");
    assert_eq!(
        b_probe.envelope["status"],
        json!("ok"),
        "switched project probe failed: {}; stderr tail:\n{}",
        b_probe.text,
        client.log_tail(60)
    );
    assert!(
        b_probe.text.contains("project_b_probe"),
        "switched project probe missing symbol: {}",
        b_probe.text
    );
    let switched =
        project_identity(&b_probe.envelope, "switched project").expect("switched identity");
    let expected_root = second_root.to_string_lossy().replace('\\', "/");
    let expected_root = expected_root
        .strip_prefix("//?/")
        .unwrap_or(&expected_root)
        .to_owned();
    assert_eq!(
        switched.canonical_root, expected_root,
        "active project did not stay on the switched checkout"
    );
    assert_ne!(
        switched.project_id, baseline.project_id,
        "project switch must bind a new project identity"
    );
    for query in [RECONCILE_MARKER, "checkpoint_probe"] {
        let stale = client
            .script_json(
                &format!(r#"search_symbols(query="{query}")"#),
                Duration::from_secs(30),
            )
            .expect("old-project query on switched project");
        assert_eq!(
            stale.envelope["status"],
            json!("ok"),
            "old-project query failed: {}",
            stale.text
        );
        assert!(
            !stale.text.contains(query),
            "old project's symbols leaked into the new project for query {query:?}: {}",
            stale.text
        );
    }

    let a_snapshot = std::fs::read(fixture.snapshot_path()).unwrap_or_default();
    assert!(
        !a_snapshot
            .windows(b"project_b_probe".len())
            .any(|window| window == b"project_b_probe"),
        "project B symbols were written into project A's snapshot; stderr tail:\n{}",
        client.log_tail(60)
    );
    let b_snapshot_bytes = std::fs::read(&b_snapshot).unwrap_or_default();
    assert!(
        !b_snapshot_bytes
            .windows(b"checkpoint_probe".len())
            .any(|window| window == b"checkpoint_probe"),
        "project A symbols were written into project B's snapshot"
    );
    assert!(
        b_snapshot_ready,
        "switched project did not write its own periodic snapshot; stderr tail:\n{}",
        client.log_tail(60)
    );

    client.shutdown();
}

#[test]
fn failed_periodic_checkpoint_log_names_dismissal_store_change() {
    let _serial = serial_guard();
    let fixture = Fixture::with_payload_functions(50);
    fixture.write_changed_store_and_payload_through_external_links();
    let barrier = TempDir::new().expect("checkpoint barrier directory");
    let barrier_dir = barrier.path().to_path_buf();
    // The re-check is not held for this test; only the write is delayed so the
    // store changes deterministically after periodic capture and before write.
    release_barrier(&barrier_dir, "recheck");
    let interval_ms = "5000";
    let barrier_literal = barrier_dir.to_string_lossy().into_owned();
    let extra_env = [
        ("SYMFORGE_TEST_CHECKPOINT_INTERVAL_MS", interval_ms),
        (
            "SYMFORGE_TEST_CHECKPOINT_BARRIER_DIR",
            barrier_literal.as_str(),
        ),
    ];
    let client = Client::start(&fixture, &extra_env);
    let _ = client.wait_ready();
    wait_for_barrier(&barrier_dir, "before_write", Duration::from_secs(30));

    let failure_mark = client.log_mark();
    std::fs::write(
        fixture.repo.join(".symforge/secret-dismissals.json"),
        b"{\"records\":[]}\n",
    )
    .expect("change dismissal store while periodic write is held");
    release_barrier(&barrier_dir, "before_write");

    let deadline = Instant::now() + Duration::from_secs(20);
    let failures = loop {
        let failures = client.periodic_failures_since(failure_mark);
        if failures
            .iter()
            .any(|line| line.contains("writing index snapshot tmp at"))
            || Instant::now() >= deadline
        {
            break failures;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let failure = failures
        .iter()
        .find(|line| line.contains("writing index snapshot tmp at"))
        .unwrap_or_else(|| {
            panic!(
                "periodic checkpoint did not fail after the dismissal store changed; failures={failures:?}; stderr tail:\n{}",
                client.log_tail(80)
            )
        });
    assert!(
        failure.contains("secret dismissal store changed during checkpoint"),
        "failed-save log must name the suppressed checkpoint reason; got {failure:?}; stderr tail:\n{}",
        client.log_tail(80)
    );

    let recovery_mark = client.log_mark();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut recovered = false;
    while Instant::now() < deadline {
        if client.periodic_write_count_since(recovery_mark) > 0 {
            recovered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        recovered,
        "periodic checkpoint did not recover after the dismissal store stopped changing; stderr tail:\n{}",
        client.log_tail(80)
    );
    client.shutdown();
}

#[test]
fn sustained_guarded_nested_traffic_does_not_starve_periodic_checkpoints() {
    let _serial = serial_guard();
    let fixture = Fixture::new();
    let client = Client::start(
        &fixture,
        &[(
            "SYMFORGE_TOOLS",
            "code_execute,explore,search_symbols,status,health",
        )],
    );
    let baseline_reply = client.wait_ready();
    let baseline = project_identity(&baseline_reply.envelope, "traffic baseline")
        .expect("traffic baseline identity");
    let (_enabled_at, interval) = client.wait_enabled_timing(Duration::from_secs(60));

    let traffic_script = format!(
        "{}final_answer = \"traffic_done\"\n{{\"answer\": final_answer}}",
        "explore(query=\"no_such_symbol_or_text_1021\", limit=1)\n".repeat(4)
    );
    // Prove the nested tool script is valid before using it as sustained load.
    let warmup = client
        .script_json(&traffic_script, Duration::from_secs(60))
        .unwrap_or_else(|error| panic!("nested traffic script failed: {error}"));
    assert_eq!(
        warmup.envelope["status"],
        json!("ok"),
        "nested traffic script not accepted: {}",
        warmup.text
    );
    assert!(
        warmup.elapsed >= Duration::from_millis(5),
        "nested traffic script must actually hold the activation lane, took {:?}",
        warmup.elapsed
    );

    let stop = Arc::new(AtomicBool::new(false));
    let active = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let traffic_errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut workers = Vec::new();
    for _ in 0..3 {
        let client = Arc::clone(&client);
        let stop = Arc::clone(&stop);
        let active = Arc::clone(&active);
        let completed = Arc::clone(&completed);
        let traffic_errors = Arc::clone(&traffic_errors);
        let script = traffic_script.clone();
        workers.push(std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                active.fetch_add(1, Ordering::SeqCst);
                let reply = client.script_json(&script, Duration::from_secs(120));
                active.fetch_sub(1, Ordering::SeqCst);
                match reply {
                    Ok(reply) if reply.envelope["status"] == json!("ok") => {
                        completed.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(_reply) if stop.load(Ordering::SeqCst) => break,
                    Ok(reply) => traffic_errors
                        .lock()
                        .unwrap()
                        .push(format!("traffic script returned error: {}", reply.text)),
                    Err(_error) if stop.load(Ordering::SeqCst) => break,
                    Err(error) => traffic_errors.lock().unwrap().push(error),
                }
            }
        }));
    }

    let active_deadline = Instant::now() + Duration::from_secs(60);
    while active.load(Ordering::SeqCst) < 3 {
        assert!(
            Instant::now() < active_deadline,
            "sustained nested traffic did not start; errors={:?}; stderr tail:\n{}",
            traffic_errors.lock().unwrap(),
            client.log_tail(40)
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let traffic_mark = client.log_mark();
    // The interactive read must make progress while the guarded nested
    // traffic is active, not wait until traffic drains.
    let read_reply = client
        .script_json(PROBE_SCRIPT, Duration::from_secs(15))
        .expect("interactive read during guarded nested traffic");
    assert_probe_reply(
        &read_reply,
        &baseline,
        "interactive read during guarded nested traffic",
    )
    .expect("interactive read answer/binding intact");
    assert!(
        !traffic_errors
            .lock()
            .unwrap()
            .iter()
            .any(|error| !error.is_empty()),
        "guarded nested traffic failed during the read: {:?}",
        traffic_errors.lock().unwrap()
    );

    let deadline = if interval >= Duration::from_secs(2) {
        Instant::now() + interval * 2 + Duration::from_secs(10)
    } else {
        Instant::now() + Duration::from_secs(20)
    };
    let mut writes = 0usize;
    let mut failures = Vec::new();
    while Instant::now() < deadline {
        writes = client.periodic_write_count_since(traffic_mark);
        failures = client.periodic_failures_since(traffic_mark);
        if writes >= 2 || !failures.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let traffic_completed = completed.load(Ordering::SeqCst);
    let still_active = active.load(Ordering::SeqCst);
    stop.store(true, Ordering::SeqCst);
    let errors_before_stop = traffic_errors.lock().unwrap().clone();
    client.shutdown();
    for worker in workers {
        let _ = worker.join();
    }

    assert!(
        errors_before_stop.is_empty(),
        "guarded nested traffic produced errors while active: {errors_before_stop:?}; stderr tail:\n{}",
        client.log_tail(30)
    );
    assert_eq!(
        failures,
        Vec::<String>::new(),
        "periodic checkpoint failed under guarded nested traffic: {failures:?}"
    );
    assert!(
        writes >= 2,
        "sustained guarded nested traffic starved periodic checkpoints: writes={writes} (need >=2 while traffic active), completed_traffic_scripts={traffic_completed}, active_at_stop={still_active}, interval={interval:?}, stderr tail:\n{}",
        client.log_tail(40)
    );
}

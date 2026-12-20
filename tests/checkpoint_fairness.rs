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

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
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
        self.request_until(method, params, timeout, None)
    }

    /// Like `request`, with an optional deadline shared by the whole operation: the receive wait is what is
    /// left of it AFTER the request was written, and nothing is waited for once it is used up.
    fn request_until(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        deadline: Option<Instant>,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = channel();
        self.pending.lock().unwrap().insert(id, sender);
        self.write_message(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let timeout = settle_receive(&self.pending, id, deadline, timeout, Instant::now())
            .map_err(|error| format!("{method} request {id}: {error}"))?;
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

    fn call_tool_until(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
        deadline: Option<Instant>,
    ) -> Result<Value, String> {
        self.request_until(
            "tools/call",
            json!({"name": name, "arguments": arguments}),
            timeout,
            deadline,
        )
    }

    fn script_json(&self, code: &str, timeout: Duration) -> Result<ScriptReply, String> {
        self.script_json_until(code, timeout, None)
    }

    fn script_json_until(
        &self,
        code: &str,
        timeout: Duration,
        deadline: Option<Instant>,
    ) -> Result<ScriptReply, String> {
        let started = Instant::now();
        let tool =
            self.call_tool_until("code_execute", json!({"code": code}), timeout, deadline)?;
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
        periodic_write_lines(&self.lines_since(mark))
    }

    fn periodic_failures_since(&self, mark: usize) -> Vec<String> {
        periodic_failure_lines(self.lines_since(mark))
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
    !is_task_panic(failure_line) && failure_line.contains(BY_DESIGN_REFUSAL)
}

/// How long the receive wait may be, decided AFTER the request was written. Without a deadline the
/// requested wait is kept as it was. With one, the wait is what is left of it at `now`, never more than
/// the requested wait, and `None` once nothing is left.
fn receive_wait(deadline: Option<Instant>, requested: Duration, now: Instant) -> Option<Duration> {
    match deadline {
        None => Some(requested),
        Some(deadline) => {
            let left = deadline.saturating_duration_since(now);
            if left.is_zero() {
                None
            } else {
                Some(left.min(requested))
            }
        }
    }
}

/// The send-to-receive decision of `Client::request_until`: the wait to use, or, when the deadline is used
/// up, an error after removing the request from the pending map so no response is waited for or kept.
fn settle_receive(
    pending: &Mutex<HashMap<u64, Sender<Value>>>,
    id: u64,
    deadline: Option<Instant>,
    requested: Duration,
    now: Instant,
) -> Result<Duration, String> {
    match receive_wait(deadline, requested, now) {
        Some(wait) => Ok(wait),
        None => {
            pending.lock().unwrap().remove(&id);
            Err("the deadline was used up after dispatch; no wait was started".to_string())
        }
    }
}

/// The measurements the live test prints in its timing line.
struct TimingInputs {
    ready_after: Duration,
    settled_after: Duration,
    interval: Duration,
    change_to_poll_end: Duration,
    poll_window: Duration,
    reads: usize,
    max_read: Option<Duration>,
}

/// The one timing formatter the live test prints and the tests assert on: the reconciled write counts as
/// landed when the poll observed both the write and the marker, and acceptance is its own field.
fn format_poll_timing(
    inputs: &TimingInputs,
    collection: &FinalCollection,
    outcome: &PollOutcome,
) -> String {
    let landed = outcome.observed.write && outcome.observed.marker;
    let refusals = collection
        .failures
        .iter()
        .filter(|line| is_by_design_refusal(line))
        .count();
    format!(
        "ready={:?} settled={:?} interval={:?} change_to_poll_end={:?} (poll window {:?} from the next tick) reconciled_write_landed={landed} accepted={} by_design_refusals={refusals} reads={} max_read={:?}",
        inputs.ready_after,
        inputs.settled_after,
        inputs.interval,
        inputs.change_to_poll_end,
        inputs.poll_window,
        outcome.progress,
        inputs.reads,
        inputs.max_read
    )
}

const PERIODIC_WRITE_MARK: &str = "periodic checkpoint wrote .symforge/index.bin";

/// How many periodic write lines the collected log lines hold.
fn periodic_write_lines(lines: &[String]) -> usize {
    lines
        .iter()
        .filter(|line| line.contains(PERIODIC_WRITE_MARK))
        .count()
}

/// The text both periodic checkpoint task-panic producers in `src/cli/entry.rs` log.
const TASK_PANIC_MARK: &str = "periodic checkpoint task panicked";

fn is_task_panic(line: &str) -> bool {
    line.contains(TASK_PANIC_MARK)
}

fn is_periodic_failure(line: &str) -> bool {
    line.contains("periodic checkpoint failed") || is_task_panic(line)
}

/// The periodic checkpoint failure lines among collected log lines: a failed checkpoint and a task panic.
fn periodic_failure_lines(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .filter(|line| is_periodic_failure(line))
        .collect()
}

/// The source of collected periodic log lines: the live client, or a scripted log in tests.
trait CheckpointLog {
    fn collected_since(&self, mark: usize) -> Vec<String>;
}

impl CheckpointLog for Client {
    fn collected_since(&self, mark: usize) -> Vec<String> {
        self.lines_since(mark)
    }
}

/// What the last poll iteration saw, kept apart from whether the poll accepted the result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PollObservation {
    write: bool,
    marker: bool,
}

/// How the poll loop ended: acceptance, the error it rejected, and what it observed.
#[derive(Debug, Default)]
struct PollOutcome {
    progress: bool,
    same_poll_error: Option<String>,
    observed: PollObservation,
}

/// The one final collection of the periodic log, shared by the printed report, the timing line and the
/// verdict.
#[derive(Debug)]
struct FinalCollection {
    failures: Vec<String>,
    writes: usize,
}

fn collect_final(log: &dyn CheckpointLog, mark: usize) -> FinalCollection {
    let lines = log.collected_since(mark);
    FinalCollection {
        writes: periodic_write_lines(&lines),
        failures: periodic_failure_lines(lines),
    }
}

/// The two strings the live test derives from the final collection: the timing line and the context
/// appended to every verdict message.
struct PollContext {
    timing: String,
    context: String,
}

struct PollReport {
    timing: String,
    report_lines: Vec<String>,
    verdict: Result<(), String>,
}

/// The tolerated refusals and the unexpected lines among the failure lines, counted apart.
fn refusal_report(failures: &[String]) -> Option<String> {
    if failures.is_empty() {
        return None;
    }
    let tolerated: Vec<&String> = failures
        .iter()
        .filter(|line| is_by_design_refusal(line))
        .collect();
    let unexpected = failures.len() - tolerated.len();
    Some(format!(
        "periodic checkpoint failure lines before the verdict: {} tolerated refusal(s) {tolerated:?}, {unexpected} unexpected line(s)",
        tolerated.len()
    ))
}

/// Everything the live test does after the poll, in one function the regression tests call too: one
/// collection of the log feeds the timing, the printed report and the verdict; what the poll observed
/// is reported apart from whether it accepted the result; the first cause leads the verdict.
fn finish_poll(
    log: &dyn CheckpointLog,
    mark: usize,
    outcome: &PollOutcome,
    read_failures: &[String],
    describe: &dyn Fn(&FinalCollection) -> PollContext,
) -> PollReport {
    let collection = collect_final(log, mark);
    let PollContext { timing, context } = describe(&collection);
    let mut report_lines = Vec::new();
    if let Some(line) = refusal_report(&collection.failures) {
        report_lines.push(line);
    }
    report_lines.push(format!(
        "poll observed write={}, marker={}; accepted={}",
        outcome.observed.write, outcome.observed.marker, outcome.progress
    ));
    let context = format!(
        "poll observed write={}, marker={}; {context}",
        outcome.observed.write, outcome.observed.marker
    );
    let verdict = reconcile_verdict(
        outcome.progress,
        outcome.same_poll_error.as_ref(),
        &collection.failures,
        read_failures,
        &context,
    );
    PollReport {
        timing,
        report_lines,
        verdict,
    }
}

/// The reindexed-marker probe after the reconcile, driven through this trait so tests can script replies
/// and elapsed time through the same loop the live test runs.
trait MarkerSource {
    fn elapsed(&self) -> Duration;
    fn read(&mut self, timeout: Duration) -> Result<ScriptReply, String>;
    fn sleep(&mut self, pause: Duration);
}

#[derive(Debug)]
enum MarkerEnd {
    /// The marker was in a reply.
    Found(ScriptReply),
    /// The budget ran out without the marker.
    Exhausted,
    /// A read failed (timeout or another error).
    Error(String),
}

#[derive(Debug)]
struct MarkerOutcome {
    /// Every empty reply, in order, each recorded exactly once, including one that crossed the deadline.
    misses: Vec<String>,
    end: MarkerEnd,
}

/// Probe for `marker` within `window`: each read is dispatched with at most the budget left at dispatch
/// time, no read or sleep happens once the budget is exhausted, the last sleep is cut to the time left,
/// and every empty reply is recorded in order.
fn run_marker_probe(
    source: &mut dyn MarkerSource,
    window: Duration,
    read_cap: Duration,
    pause: Duration,
    marker: &str,
) -> MarkerOutcome {
    let mut misses = Vec::new();
    loop {
        let remaining = window.saturating_sub(source.elapsed());
        if remaining.is_zero() {
            return MarkerOutcome {
                misses,
                end: MarkerEnd::Exhausted,
            };
        }
        match source.read(read_cap.min(remaining)) {
            Err(error) => {
                return MarkerOutcome {
                    misses,
                    end: MarkerEnd::Error(error),
                };
            }
            Ok(reply) if reply.text.contains(marker) => {
                return MarkerOutcome {
                    misses,
                    end: MarkerEnd::Found(reply),
                };
            }
            Ok(reply) => {
                misses.push(format!(
                    "miss {} after {:?}; envelope={}",
                    misses.len() + 1,
                    source.elapsed(),
                    reply.envelope
                ));
                let left = window.saturating_sub(source.elapsed());
                if left.is_zero() {
                    return MarkerOutcome {
                        misses,
                        end: MarkerEnd::Exhausted,
                    };
                }
                source.sleep(pause.min(left));
            }
        }
    }
}

/// The reply of a clean first hit, or the failure message for any miss, error or exhausted budget. A later
/// hit after a miss is still a failure (the open #1098 symptom is the miss itself). Earlier misses always
/// come first in the message, in order, before the way the probe ended.
fn marker_probe_verdict(
    outcome: MarkerOutcome,
    elapsed: Duration,
    timing: &str,
) -> Result<ScriptReply, String> {
    let MarkerOutcome { misses, end } = outcome;
    if let MarkerEnd::Error(error) = &end {
        if misses.is_empty() {
            return Err(format!(
                "post-reconcile marker read failed: {error}; timing: {timing}"
            ));
        }
        return Err(format!(
            "#1098: the reindexed marker read was empty {} time(s) before the read failed. Misses:\n{}\nthen the read failed: {error}\ntiming: {timing}",
            misses.len(),
            misses.join("\n")
        ));
    }
    if misses.is_empty() {
        return match end {
            MarkerEnd::Found(reply) => Ok(reply),
            _ => Err(format!(
                "post-reconcile marker probe ended without a reply or a miss record after {elapsed:?}; timing: {timing}"
            )),
        };
    }
    let outcome = if matches!(end, MarkerEnd::Found(_)) {
        "FOUND"
    } else {
        "NOT found within the retry window"
    };
    Err(format!(
        "#1098: the reindexed marker read was empty {} time(s) although the periodic snapshot already carried it; marker {outcome} after {elapsed:?}. Misses:\n{}\ntiming: {timing}",
        misses.len(),
        misses.join("\n")
    ))
}

/// The status, marker and project checks on a clean first hit, shared by the live test and its tests.
fn check_first_hit<T: PartialEq + std::fmt::Debug>(
    reply: &ScriptReply,
    identity: Result<T, String>,
    baseline: &T,
) -> Result<(), String> {
    if reply.envelope["status"] != json!("ok") {
        return Err(format!("post-reconcile marker read failed: {}", reply.text));
    }
    if !reply.text.contains(RECONCILE_MARKER) {
        return Err(format!(
            "reconciliation must reindex the changed payload in the original project: {}",
            reply.text
        ));
    }
    match identity {
        Ok(found) if &found == baseline => Ok(()),
        Ok(found) => Err(format!(
            "original project binding must remain intact after reconcile: found {found:?}, expected {baseline:?}"
        )),
        Err(error) => Err(format!(
            "post-reconcile marker identity unreadable: {error}"
        )),
    }
}

/// The real marker source: the client, a wall clock started when the probe began, and real sleeps.
struct LiveMarkerSource<'a> {
    client: &'a Client,
    started: Instant,
    deadline: Instant,
}

impl MarkerSource for LiveMarkerSource<'_> {
    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn read(&mut self, timeout: Duration) -> Result<ScriptReply, String> {
        self.client.script_json_until(
            &format!(r#"search_symbols(query="{RECONCILE_MARKER}")"#),
            timeout,
            Some(self.deadline),
        )
    }

    fn sleep(&mut self, pause: Duration) {
        std::thread::sleep(pause);
    }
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

/// What one poll iteration sees of the periodic log and the snapshot, after the interactive read.
struct PollSample {
    writes: usize,
    marker_in_snapshot: bool,
    failures: Vec<String>,
}

/// The reconcile poll's world, driven through this trait so tests can script the clock, the reads and the
/// log through the same loop the live test runs. `remaining` is the time left to the one absolute poll
/// deadline and is zero at or after it.
trait ReconcileSource {
    fn remaining(&self) -> Duration;
    fn read(&mut self, timeout: Duration);
    fn observe(&mut self) -> PollSample;
    fn sleep(&mut self, pause: Duration);
}

/// The reconcile poll loop of the live test, shared with its regression tests.
fn run_reconcile_poll(
    source: &mut dyn ReconcileSource,
    read_cap: Duration,
    pause: Duration,
) -> PollOutcome {
    let mut outcome = PollOutcome::default();
    loop {
        let budget = source.remaining();
        if budget.is_zero() {
            return outcome;
        }
        source.read(read_cap.min(budget));
        let sample = source.observe();
        outcome.observed = PollObservation {
            write: sample.writes > 0,
            marker: sample.marker_in_snapshot,
        };
        match poll_step(sample.writes, sample.marker_in_snapshot, &sample.failures) {
            PollStep::Landed => {
                outcome.progress = !source.remaining().is_zero();
                return outcome;
            }
            PollStep::Failed(other) => {
                outcome.same_poll_error = Some(other);
                return outcome;
            }
            PollStep::KeepPolling => {}
        }
        let left = source.remaining();
        if left.is_zero() {
            return outcome;
        }
        source.sleep(pause.min(left));
    }
}

/// The real reconcile source: the client, the snapshot, the one absolute deadline and real sleeps. It
/// records the interactive reads for the verdict.
struct LiveReconcileSource<'a> {
    client: &'a Client,
    fixture: &'a Fixture,
    baseline: &'a ProjectIdentity,
    change_mark: usize,
    deadline: Instant,
    latencies: Vec<Duration>,
    read_failures: Vec<String>,
    last_probe_text: String,
}

impl ReconcileSource for LiveReconcileSource<'_> {
    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn read(&mut self, timeout: Duration) {
        match self
            .client
            .script_json_until(PROBE_SCRIPT, timeout, Some(self.deadline))
        {
            Ok(reply) => {
                self.last_probe_text = reply.text.clone();
                self.latencies.push(reply.elapsed);
                if let Err(error) = assert_probe_reply(&reply, self.baseline, "during reconcile") {
                    self.read_failures.push(error);
                }
            }
            Err(error) => self
                .read_failures
                .push(format!("interactive read failed: {error}")),
        }
    }

    fn observe(&mut self) -> PollSample {
        let writes = self.client.periodic_write_count_since(self.change_mark);
        PollSample {
            writes,
            marker_in_snapshot: writes > 0 && snapshot_contains_marker(self.fixture),
            failures: self.client.periodic_failures_since(self.change_mark),
        }
    }

    fn sleep(&mut self, pause: Duration) {
        std::thread::sleep(pause);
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

const READ_CAP: Duration = Duration::from_secs(30);
const PAUSE: Duration = Duration::from_millis(500);
const WINDOW: Duration = Duration::from_secs(20);

/// A scripted marker source: a virtual clock that each reply and sleep advances, the recorded timeouts
/// and pauses, and replies served in order. No real sleep and no process.
struct ScriptedMarker {
    now: Duration,
    steps: VecDeque<(Duration, Result<ScriptReply, String>)>,
    events: Vec<String>,
}

impl ScriptedMarker {
    fn new(start: Duration, steps: Vec<(Duration, Result<ScriptReply, String>)>) -> Self {
        Self {
            now: start,
            steps: steps.into(),
            events: Vec::new(),
        }
    }
}

impl MarkerSource for ScriptedMarker {
    fn elapsed(&self) -> Duration {
        self.now
    }

    fn read(&mut self, timeout: Duration) -> Result<ScriptReply, String> {
        self.events.push(format!("read timeout={timeout:?}"));
        let (cost, result) = self
            .steps
            .pop_front()
            .expect("the probe asked for a read the script did not provide");
        self.now += cost;
        result
    }

    fn sleep(&mut self, pause: Duration) {
        self.events.push(format!("sleep {pause:?}"));
        self.now += pause;
    }
}

fn reply(text: &str) -> ScriptReply {
    ScriptReply {
        envelope: json!({"status": "ok"}),
        text: text.to_string(),
        elapsed: Duration::ZERO,
    }
}

fn reply_with_envelope(text: &str, envelope: Value) -> ScriptReply {
    ScriptReply {
        envelope,
        text: text.to_string(),
        elapsed: Duration::ZERO,
    }
}

#[test]
fn marker_probe_dispatches_every_read_with_the_budget_left_at_dispatch() {
    let mut source = ScriptedMarker::new(
        Duration::ZERO,
        vec![
            (Duration::from_secs(5), Ok(reply("{}"))),
            (Duration::from_secs(1), Ok(reply(RECONCILE_MARKER))),
        ],
    );
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    assert_eq!(
        source.events,
        vec![
            "read timeout=20s".to_string(),
            "sleep 500ms".to_string(),
            "read timeout=14.5s".to_string(),
        ],
        "the first read gets min(cap, window) and the next only what is left at its dispatch"
    );
    assert_eq!(outcome.misses.len(), 1);
}

#[test]
fn marker_probe_does_no_read_or_sleep_once_the_budget_is_exhausted() {
    let mut source = ScriptedMarker::new(WINDOW, vec![]);
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    assert!(source.events.is_empty(), "{:?}", source.events);
    assert!(outcome.misses.is_empty());
    assert!(matches!(outcome.end, MarkerEnd::Exhausted));
}

#[test]
fn marker_probe_sleeps_only_the_time_left_before_the_deadline() {
    let mut source = ScriptedMarker::new(
        Duration::ZERO,
        vec![(Duration::from_millis(19_800), Ok(reply("{}")))],
    );
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    assert_eq!(
        source.events,
        vec!["read timeout=20s".to_string(), "sleep 200ms".to_string()],
        "the last sleep is cut to the 200 ms left, and nothing runs after it"
    );
    assert_eq!(outcome.misses.len(), 1);
    assert!(matches!(outcome.end, MarkerEnd::Exhausted));
}

#[test]
fn marker_probe_records_an_empty_reply_that_crosses_the_deadline_exactly_once() {
    let mut source = ScriptedMarker::new(
        Duration::ZERO,
        vec![(Duration::from_secs(25), Ok(reply("{}")))],
    );
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    assert_eq!(outcome.misses.len(), 1, "{:?}", outcome.misses);
    assert!(matches!(outcome.end, MarkerEnd::Exhausted));
    assert_eq!(
        source.events,
        vec!["read timeout=20s".to_string()],
        "no sleep after the crossing reply"
    );
}

#[test]
fn marker_probe_records_a_second_empty_reply_that_crosses_the_deadline_once() {
    let mut source = ScriptedMarker::new(
        Duration::ZERO,
        vec![
            (
                Duration::from_secs(5),
                Ok(reply_with_envelope(
                    "{}",
                    json!({"status": "ok", "seq": 11}),
                )),
            ),
            (
                Duration::from_secs(20),
                Ok(reply_with_envelope(
                    "{}",
                    json!({"status": "ok", "seq": 22}),
                )),
            ),
        ],
    );
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    assert_eq!(outcome.misses.len(), 2, "{:?}", outcome.misses);
    assert!(matches!(outcome.end, MarkerEnd::Exhausted));
    let message = marker_probe_verdict(outcome, source.now, "ctx").expect_err("misses fail");
    let first = message
        .find("\"seq\":11")
        .expect("the first envelope is in the final output");
    let second = message
        .find("\"seq\":22")
        .expect("the crossing envelope is in the final output");
    assert!(first < second, "envelopes stay in order: {message}");
    for seq in ["\"seq\":11", "\"seq\":22"] {
        assert_eq!(message.matches(seq).count(), 1, "{seq} once: {message}");
    }
    assert_eq!(
        source.events,
        vec![
            "read timeout=20s".to_string(),
            "sleep 500ms".to_string(),
            "read timeout=14.5s".to_string(),
        ],
        "the crossing reply is recorded once and nothing runs after it"
    );
}

#[test]
fn marker_probe_lists_distinct_envelopes_in_order_once_each() {
    let mut source = ScriptedMarker::new(
        Duration::ZERO,
        vec![
            (
                Duration::from_secs(1),
                Ok(reply_with_envelope("{}", json!({"status": "ok", "seq": 1}))),
            ),
            (
                Duration::from_secs(1),
                Ok(reply_with_envelope("{}", json!({"status": "ok", "seq": 2}))),
            ),
            (
                Duration::from_secs(1),
                Ok(reply_with_envelope("{}", json!({"status": "ok", "seq": 3}))),
            ),
            (Duration::from_secs(1), Ok(reply(RECONCILE_MARKER))),
        ],
    );
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    assert_eq!(outcome.misses.len(), 3);
    let message = marker_probe_verdict(outcome, source.now, "ctx").expect_err("a miss fails");
    let one = message.find("\"seq\":1").expect("envelope 1");
    let two = message.find("\"seq\":2").expect("envelope 2");
    let three = message.find("\"seq\":3").expect("envelope 3");
    assert!(
        one < two && two < three,
        "envelopes must stay in order: {message}"
    );
    for seq in ["\"seq\":1", "\"seq\":2", "\"seq\":3"] {
        assert_eq!(message.matches(seq).count(), 1, "{seq} once: {message}");
    }
}

#[test]
fn marker_probe_records_an_empty_reply_that_lands_exactly_on_the_deadline() {
    let mut source = ScriptedMarker::new(
        Duration::ZERO,
        vec![(Duration::from_secs(20), Ok(reply("{}")))],
    );
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    assert_eq!(outcome.misses.len(), 1, "{:?}", outcome.misses);
    assert!(matches!(outcome.end, MarkerEnd::Exhausted));
    assert_eq!(source.events, vec!["read timeout=20s".to_string()]);
}

#[test]
fn marker_probe_keeps_a_miss_then_a_timeout_in_order() {
    let mut source = ScriptedMarker::new(
        Duration::ZERO,
        vec![
            (Duration::from_secs(2), Ok(reply("{}"))),
            (
                Duration::from_secs(30),
                Err("tools/call request 9 timed out after 17.5s".to_string()),
            ),
        ],
    );
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    assert_eq!(outcome.misses.len(), 1);
    let message = marker_probe_verdict(outcome, source.now, "ctx").expect_err("must fail");
    let miss = message
        .find("miss 1 after")
        .expect("the earlier miss is reported");
    let error = message
        .find("then the read failed: tools/call request 9 timed out after 17.5s")
        .expect("the timeout is reported");
    assert!(
        miss < error,
        "the miss must come before the error: {message}"
    );
}

#[test]
fn marker_probe_keeps_a_miss_then_another_error_in_order() {
    let mut source = ScriptedMarker::new(
        Duration::ZERO,
        vec![
            (Duration::from_secs(2), Ok(reply("{}"))),
            (
                Duration::from_secs(1),
                Err("JSON-RPC error for tools/call request 4: boom".to_string()),
            ),
        ],
    );
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    assert_eq!(outcome.misses.len(), 1);
    let message = marker_probe_verdict(outcome, source.now, "ctx").expect_err("must fail");
    let miss = message
        .find("miss 1 after")
        .expect("the earlier miss is reported");
    let error = message
        .find("then the read failed: JSON-RPC error for tools/call request 4: boom")
        .expect("the error is reported");
    assert!(miss < error, "{message}");
}

#[test]
fn marker_probe_reports_an_error_with_no_earlier_miss() {
    let mut source = ScriptedMarker::new(
        Duration::ZERO,
        vec![(Duration::from_secs(1), Err("boom".to_string()))],
    );
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    let message = marker_probe_verdict(outcome, source.now, "ctx").expect_err("must fail");
    assert!(
        message.starts_with("post-reconcile marker read failed: boom"),
        "{message}"
    );
}

#[test]
fn marker_probe_recovery_after_a_miss_still_fails() {
    let mut source = ScriptedMarker::new(
        Duration::ZERO,
        vec![
            (Duration::from_secs(1), Ok(reply("{}"))),
            (Duration::from_secs(1), Ok(reply(RECONCILE_MARKER))),
        ],
    );
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    let message = marker_probe_verdict(outcome, source.now, "ctx").expect_err("must fail");
    assert!(
        message.starts_with("#1098: the reindexed marker read was empty 1 time(s)")
            && message.contains("marker FOUND after"),
        "{message}"
    );
}

#[test]
fn marker_probe_accepts_a_clean_first_hit() {
    let mut source = ScriptedMarker::new(
        Duration::ZERO,
        vec![(Duration::from_secs(1), Ok(reply(RECONCILE_MARKER)))],
    );
    let outcome = run_marker_probe(&mut source, WINDOW, READ_CAP, PAUSE, RECONCILE_MARKER);
    let accepted =
        marker_probe_verdict(outcome, source.now, "ctx").expect("a clean first hit passes");
    assert!(accepted.text.contains(RECONCILE_MARKER));
}

#[test]
fn first_hit_check_accepts_status_marker_and_matching_project() {
    let hit = reply(RECONCILE_MARKER);
    assert_eq!(
        check_first_hit(&hit, Ok("project-a".to_string()), &"project-a".to_string()),
        Ok(())
    );
}

#[test]
fn first_hit_check_rejects_a_status_that_is_not_ok_first() {
    let hit = reply_with_envelope(RECONCILE_MARKER, json!({"status": "error"}));
    let message = check_first_hit(&hit, Ok("project-a".to_string()), &"project-b".to_string())
        .expect_err("a non-ok status must fail");
    assert!(
        message.starts_with("post-reconcile marker read failed:"),
        "{message}"
    );
}

#[test]
fn first_hit_check_rejects_a_reply_without_the_marker() {
    let hit = reply("{}");
    let message = check_first_hit(&hit, Ok("project-a".to_string()), &"project-a".to_string())
        .expect_err("a missing marker must fail");
    assert!(
        message.starts_with("reconciliation must reindex the changed payload"),
        "{message}"
    );
}

#[test]
fn first_hit_check_rejects_a_changed_project() {
    let hit = reply(RECONCILE_MARKER);
    let message = check_first_hit(&hit, Ok("project-b".to_string()), &"project-a".to_string())
        .expect_err("a changed project must fail");
    assert!(
        message.starts_with("original project binding must remain intact after reconcile"),
        "{message}"
    );
}

#[test]
fn first_hit_check_reports_an_unreadable_identity() {
    let hit = reply(RECONCILE_MARKER);
    let message = check_first_hit::<String>(
        &hit,
        Err("envelope has no receipts array".to_string()),
        &"project-a".to_string(),
    )
    .expect_err("an unreadable identity must fail");
    assert!(
        message.starts_with("post-reconcile marker identity unreadable:"),
        "{message}"
    );
}

#[test]
fn refusal_report_counts_zero_tolerated_refusals_for_unexpected_lines() {
    let failures = vec![OTHER_LINE.to_string()];
    let report = refusal_report(&failures).expect("a non-empty collection reports");
    assert!(
        report.contains("0 tolerated refusal(s)") && report.contains("1 unexpected line(s)"),
        "{report}"
    );
}

#[test]
fn refusal_report_separates_tolerated_from_unexpected_lines() {
    let failures = vec![
        REFUSAL_LINE.to_string(),
        OTHER_LINE.to_string(),
        REFUSAL_LINE.to_string(),
    ];
    let report = refusal_report(&failures).expect("a non-empty collection reports");
    assert!(
        report.contains("2 tolerated refusal(s)") && report.contains("1 unexpected line(s)"),
        "{report}"
    );
    assert_eq!(refusal_report(&[]), None);
}

const WRITE_LINE: &str = "INFO periodic checkpoint wrote .symforge/index.bin";

/// A scripted log for the true-caller tests; counts how often the final collection is taken.
struct ScriptedLog {
    lines: Vec<String>,
    collections: Cell<usize>,
}

impl ScriptedLog {
    fn new(lines: &[&str]) -> Self {
        Self {
            lines: lines.iter().map(|line| line.to_string()).collect(),
            collections: Cell::new(0),
        }
    }
}

impl CheckpointLog for ScriptedLog {
    fn collected_since(&self, _mark: usize) -> Vec<String> {
        self.collections.set(self.collections.get() + 1);
        self.lines.clone()
    }
}

fn plain_context(collection: &FinalCollection) -> PollContext {
    PollContext {
        timing: format!("timing writes={}", collection.writes),
        context: format!("context writes={}", collection.writes),
    }
}

fn landed() -> PollOutcome {
    PollOutcome {
        progress: true,
        same_poll_error: None,
        observed: PollObservation {
            write: true,
            marker: true,
        },
    }
}

#[test]
fn finish_poll_judges_the_collected_log_so_an_empty_final_input_is_caught() {
    let log = ScriptedLog::new(&[WRITE_LINE, OTHER_LINE]);
    let report = finish_poll(&log, 0, &landed(), &[], &plain_context);
    let message = report
        .verdict
        .expect_err("a late error in the log must fail");
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (first seen in the final collection): {OTHER_LINE};"
        )),
        "{message}"
    );
}

#[test]
fn finish_poll_collects_the_log_once_for_the_report_the_timing_and_the_verdict() {
    let log = ScriptedLog::new(&[WRITE_LINE, REFUSAL_LINE]);
    let report = finish_poll(&log, 0, &landed(), &[], &plain_context);
    assert_eq!(log.collections.get(), 1, "one shared final collection");
    assert_eq!(report.timing, "timing writes=1");
    assert_eq!(report.verdict, Ok(()));
    assert!(
        report
            .report_lines
            .iter()
            .any(|line| line.contains("1 tolerated refusal(s)")),
        "{:?}",
        report.report_lines
    );
}

#[test]
fn finish_poll_prints_zero_tolerated_refusals_for_an_unexpected_line() {
    let log = ScriptedLog::new(&[WRITE_LINE, OTHER_LINE]);
    let report = finish_poll(&log, 0, &landed(), &[], &plain_context);
    assert!(
        report
            .report_lines
            .iter()
            .any(|line| line.contains("0 tolerated refusal(s)") && line.contains("1 unexpected")),
        "{:?}",
        report.report_lines
    );
}

#[test]
fn finish_poll_prints_the_exact_count_of_two_tolerated_refusals() {
    let log = ScriptedLog::new(&[REFUSAL_LINE, WRITE_LINE, REFUSAL_LINE]);
    let report = finish_poll(&log, 0, &landed(), &[], &plain_context);
    assert!(
        report
            .report_lines
            .iter()
            .any(|line| line.contains("2 tolerated refusal(s)") && line.contains("0 unexpected")),
        "{:?}",
        report.report_lines
    );
    assert_eq!(report.verdict, Ok(()));
}

#[test]
fn finish_poll_reports_the_observed_write_apart_from_acceptance() {
    let log = ScriptedLog::new(&[WRITE_LINE]);
    let outcome = PollOutcome {
        progress: false,
        same_poll_error: Some(OTHER_LINE.to_string()),
        observed: PollObservation {
            write: true,
            marker: true,
        },
    };
    let report = finish_poll(&log, 0, &outcome, &[], &plain_context);
    assert!(
        report
            .report_lines
            .iter()
            .any(|line| line == "poll observed write=true, marker=true; accepted=false"),
        "{:?}",
        report.report_lines
    );
    let message = report.verdict.expect_err("a rejected poll fails");
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (rejected in the poll iteration that saw it): {OTHER_LINE};"
        )),
        "{message}"
    );
    assert!(
        message.contains("poll observed write=true, marker=true"),
        "{message}"
    );
}

#[test]
fn finish_poll_keeps_the_first_cause_first_with_two_distinct_errors() {
    let log = ScriptedLog::new(&[WRITE_LINE, OTHER_LINE_2]);
    let outcome = PollOutcome {
        progress: false,
        same_poll_error: Some(OTHER_LINE.to_string()),
        observed: PollObservation {
            write: true,
            marker: false,
        },
    };
    let message = finish_poll(&log, 0, &outcome, &[], &plain_context)
        .verdict
        .expect_err("two errors must fail");
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (rejected in the poll iteration that saw it): {OTHER_LINE}; 1 other unexpected line(s)"
        )),
        "{message}"
    );
}

#[test]
fn finish_poll_rejects_a_refusal_mixed_with_disk_full() {
    let log = ScriptedLog::new(&[WRITE_LINE, REFUSAL_LINE, OTHER_LINE]);
    let report = finish_poll(&log, 0, &landed(), &[], &plain_context);
    let message = report.verdict.expect_err("a mixed collection must fail");
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (first seen in the final collection): {OTHER_LINE};"
        )),
        "{message}"
    );
    assert!(
        report
            .report_lines
            .iter()
            .any(|line| line.contains("1 tolerated refusal(s)") && line.contains("1 unexpected")),
        "{:?}",
        report.report_lines
    );
}

#[test]
fn finish_poll_accepts_a_clean_landed_poll() {
    let log = ScriptedLog::new(&[WRITE_LINE]);
    let report = finish_poll(&log, 0, &landed(), &[], &plain_context);
    assert_eq!(report.verdict, Ok(()));
    assert!(
        report
            .report_lines
            .iter()
            .all(|line| !line.contains("tolerated")),
        "{:?}",
        report.report_lines
    );
}

#[test]
fn finish_poll_reports_a_missing_write_when_nothing_was_observed() {
    let log = ScriptedLog::new(&[]);
    let report = finish_poll(&log, 0, &PollOutcome::default(), &[], &plain_context);
    let message = report.verdict.expect_err("no write must fail");
    assert!(
        message.starts_with("periodic checkpoint did not write the reconciled snapshot")
            && message.contains("poll observed write=false, marker=false"),
        "{message}"
    );
}

#[test]
fn receive_wait_cuts_the_wait_by_the_time_dispatch_took() {
    let base = Instant::now();
    let wait = receive_wait(
        Some(base + Duration::from_secs(20)),
        Duration::from_secs(20),
        base + Duration::from_secs(3),
    );
    assert_eq!(wait, Some(Duration::from_secs(17)), "partial dispatch");
}

#[test]
fn receive_wait_is_none_once_dispatch_used_the_whole_budget() {
    let base = Instant::now();
    let deadline = Some(base + Duration::from_secs(20));
    assert_eq!(
        receive_wait(
            deadline,
            Duration::from_secs(20),
            base + Duration::from_secs(20)
        ),
        None
    );
    assert_eq!(
        receive_wait(
            deadline,
            Duration::from_secs(20),
            base + Duration::from_secs(21)
        ),
        None
    );
}

#[test]
fn receive_wait_never_exceeds_the_requested_wait() {
    let base = Instant::now();
    let wait = receive_wait(
        Some(base + Duration::from_secs(20)),
        Duration::from_secs(5),
        base + Duration::from_secs(3),
    );
    assert_eq!(wait, Some(Duration::from_secs(5)));
}

#[test]
fn receive_wait_keeps_a_request_without_a_deadline_unchanged() {
    let base = Instant::now();
    assert_eq!(
        receive_wait(
            None,
            Duration::from_secs(30),
            base + Duration::from_secs(25)
        ),
        Some(Duration::from_secs(30))
    );
}

#[test]
fn settle_receive_removes_the_pending_request_and_starts_no_wait_when_exhausted() {
    let base = Instant::now();
    let pending: Mutex<HashMap<u64, Sender<Value>>> = Mutex::new(HashMap::new());
    let (sender, _receiver) = channel::<Value>();
    pending.lock().unwrap().insert(7, sender);
    let result = settle_receive(
        &pending,
        7,
        Some(base + Duration::from_secs(20)),
        Duration::from_secs(20),
        base + Duration::from_secs(20),
    );
    assert!(result.is_err(), "{result:?}");
    assert!(
        !pending.lock().unwrap().contains_key(&7),
        "the exhausted request must not stay pending"
    );
}

#[test]
fn settle_receive_keeps_the_pending_request_and_waits_what_is_left_after_a_partial_dispatch() {
    let base = Instant::now();
    let pending: Mutex<HashMap<u64, Sender<Value>>> = Mutex::new(HashMap::new());
    let (sender, _receiver) = channel::<Value>();
    pending.lock().unwrap().insert(7, sender);
    let result = settle_receive(
        &pending,
        7,
        Some(base + Duration::from_secs(20)),
        Duration::from_secs(20),
        base + Duration::from_secs(3),
    );
    assert_eq!(result, Ok(Duration::from_secs(17)));
    assert!(pending.lock().unwrap().contains_key(&7));
}

fn scripted_timing() -> TimingInputs {
    TimingInputs {
        ready_after: Duration::from_secs(6),
        settled_after: Duration::from_secs(7),
        interval: Duration::from_millis(400),
        change_to_poll_end: Duration::from_secs(15),
        poll_window: Duration::from_secs(90),
        reads: 600,
        max_read: Some(Duration::from_millis(475)),
    }
}

#[test]
fn finish_poll_timing_shows_a_landed_write_that_the_poll_rejected_as_not_accepted() {
    let log = ScriptedLog::new(&[WRITE_LINE]);
    let outcome = PollOutcome {
        progress: false,
        same_poll_error: Some(OTHER_LINE.to_string()),
        observed: PollObservation {
            write: true,
            marker: true,
        },
    };
    let timing = scripted_timing();
    let report = finish_poll(&log, 0, &outcome, &[], &|collection| PollContext {
        timing: format_poll_timing(&timing, collection, &outcome),
        context: "ctx".to_string(),
    });
    assert!(
        report
            .timing
            .contains("reconciled_write_landed=true accepted=false"),
        "the emitted timing must show the observed write apart from acceptance: {}",
        report.timing
    );
    let message = report.verdict.expect_err("a rejected poll fails");
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (rejected in the poll iteration that saw it): {OTHER_LINE};"
        )),
        "{message}"
    );
}

#[test]
fn finish_poll_timing_shows_a_clean_landed_poll_as_landed_and_accepted() {
    let log = ScriptedLog::new(&[WRITE_LINE]);
    let outcome = landed();
    let timing = scripted_timing();
    let report = finish_poll(&log, 0, &outcome, &[], &|collection| PollContext {
        timing: format_poll_timing(&timing, collection, &outcome),
        context: "ctx".to_string(),
    });
    assert!(
        report
            .timing
            .contains("reconciled_write_landed=true accepted=true"),
        "{}",
        report.timing
    );
    assert_eq!(report.verdict, Ok(()));
}

#[test]
fn finish_poll_timing_shows_no_landed_write_when_nothing_was_observed() {
    let log = ScriptedLog::new(&[]);
    let outcome = PollOutcome::default();
    let timing = scripted_timing();
    let report = finish_poll(&log, 0, &outcome, &[], &|collection| PollContext {
        timing: format_poll_timing(&timing, collection, &outcome),
        context: "ctx".to_string(),
    });
    assert!(
        report
            .timing
            .contains("reconciled_write_landed=false accepted=false"),
        "{}",
        report.timing
    );
}

const PANIC_PREPARE_LINE: &str =
    "WARN periodic checkpoint task panicked: task 7 panicked with message `capture exploded`";
const PANIC_WRITE_LINE: &str =
    "WARN periodic checkpoint task panicked: task 9 panicked with message `write exploded`";

/// A task panic whose payload names the by-design refusal: it must still never be tolerated.
fn panic_with_refusal_text() -> String {
    format!(
        "WARN periodic checkpoint task panicked: task 3 panicked with message `{BY_DESIGN_REFUSAL}`"
    )
}

fn owned(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| line.to_string()).collect()
}

#[test]
fn task_panic_text_matches_both_producers_in_entry_rs() {
    let entry = include_str!("../src/cli/entry.rs");
    let producers = entry
        .matches("periodic checkpoint task panicked: {join_error}")
        .count();
    assert_eq!(producers, 2);
    for line in [PANIC_PREPARE_LINE, PANIC_WRITE_LINE] {
        assert!(line.contains("periodic checkpoint task panicked:"));
        assert!(!line.contains("periodic checkpoint failed"));
    }
}

#[test]
fn periodic_failure_lines_keep_both_task_panic_lines_and_drop_writes() {
    let lines = owned(&[
        WRITE_LINE,
        PANIC_PREPARE_LINE,
        REFUSAL_LINE,
        PANIC_WRITE_LINE,
    ]);
    let expected = owned(&[PANIC_PREPARE_LINE, REFUSAL_LINE, PANIC_WRITE_LINE]);
    assert_eq!(periodic_failure_lines(lines), expected);
}

#[test]
fn a_task_panic_is_never_a_by_design_refusal_even_when_its_payload_names_it() {
    let line = panic_with_refusal_text();
    assert!(!is_by_design_refusal(&line));
    let lines = std::slice::from_ref(&line);
    assert_eq!(first_unexpected_failure(lines), Some(&line));
}

#[test]
fn panic_then_successful_write_and_marker_still_fails_through_the_real_filter() {
    for panic_line in [
        PANIC_PREPARE_LINE.to_string(),
        PANIC_WRITE_LINE.to_string(),
        panic_with_refusal_text(),
    ] {
        for lines in [
            vec![panic_line.clone(), WRITE_LINE.to_string()],
            vec![WRITE_LINE.to_string(), panic_line.clone()],
        ] {
            let writes = periodic_write_lines(&lines);
            let failures = periodic_failure_lines(lines);
            let step = poll_step(writes, true, &failures);
            assert_eq!(step, PollStep::Failed(panic_line.clone()));
        }
    }
}

#[test]
fn finish_poll_fails_on_a_final_only_task_panic_after_an_accepted_poll() {
    for line in [PANIC_PREPARE_LINE, PANIC_WRITE_LINE] {
        let log = ScriptedLog::new(&[WRITE_LINE, line]);
        let report = finish_poll(&log, 0, &landed(), &[], &plain_context);
        let message = report
            .verdict
            .expect_err("a task panic in the log must fail");
        assert!(
            message.starts_with(&format!(
                "{PRIMARY_PREFIX} (first seen in the final collection): {line};"
            )),
            "{message}"
        );
    }
}

#[test]
fn finish_poll_keeps_the_earliest_error_and_counts_a_later_task_panic() {
    let log = ScriptedLog::new(&[PANIC_WRITE_LINE]);
    let outcome = PollOutcome {
        progress: false,
        same_poll_error: Some(OTHER_LINE.to_string()),
        observed: PollObservation::default(),
    };
    let report = finish_poll(&log, 0, &outcome, &[], &plain_context);
    let message = report.verdict.expect_err("the poll rejected an error");
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (rejected in the poll iteration that saw it): {OTHER_LINE};"
        )),
        "{message}"
    );
    assert!(
        message.contains("1 other unexpected line(s) in the final collection"),
        "{message}"
    );
}

#[test]
fn finish_poll_accepts_a_landed_poll_with_only_the_tolerated_refusal_in_the_log() {
    let log = ScriptedLog::new(&[REFUSAL_LINE, WRITE_LINE]);
    let report = finish_poll(&log, 0, &landed(), &[], &plain_context);
    assert_eq!(report.verdict, Ok(()));
    let first = report.report_lines.first().expect("a refusal report line");
    assert!(first.contains("1 tolerated refusal(s)"), "{first}");
}

const POLL_DEADLINE: Duration = Duration::from_secs(90);
const POLL_CAP: Duration = Duration::from_secs(30);
const POLL_PAUSE: Duration = Duration::from_millis(10);

fn poll_secs(count: u64) -> Duration {
    Duration::from_secs(count)
}

/// One scripted poll iteration: what the interactive read costs on the virtual clock, the log lines the
/// periodic log holds afterwards, and whether the snapshot carries the marker.
struct PollScriptStep {
    cost: Duration,
    lines: Vec<String>,
    marker: bool,
}

fn poll_script_step(cost: Duration, lines: &[&str], marker: bool) -> PollScriptStep {
    PollScriptStep {
        cost,
        lines: lines.iter().map(|line| line.to_string()).collect(),
        marker,
    }
}

/// A scripted reconcile source: a virtual clock that each read and sleep advances, the recorded timeouts
/// and pauses, and one scripted iteration per read. No real sleep, no process.
struct ScriptedReconcile {
    now: Duration,
    steps: VecDeque<PollScriptStep>,
    events: Vec<String>,
}

impl ScriptedReconcile {
    fn new(start: Duration, steps: Vec<PollScriptStep>) -> Self {
        Self {
            now: start,
            steps: steps.into(),
            events: Vec::new(),
        }
    }
}

impl ReconcileSource for ScriptedReconcile {
    fn remaining(&self) -> Duration {
        POLL_DEADLINE.saturating_sub(self.now)
    }

    fn read(&mut self, timeout: Duration) {
        self.events.push(format!("read timeout={timeout:?}"));
        let step = self.steps.front().expect("scripted poll exhausted");
        self.now += step.cost;
    }

    fn observe(&mut self) -> PollSample {
        let step = self.steps.pop_front().expect("scripted poll exhausted");
        let writes = periodic_write_lines(&step.lines);
        PollSample {
            writes,
            marker_in_snapshot: writes > 0 && step.marker,
            failures: periodic_failure_lines(step.lines),
        }
    }

    fn sleep(&mut self, pause: Duration) {
        self.events.push(format!("sleep {pause:?}"));
        self.now += pause;
    }
}

fn run_scripted_poll(source: &mut ScriptedReconcile) -> PollOutcome {
    run_reconcile_poll(source, POLL_CAP, POLL_PAUSE)
}

#[test]
fn reconcile_poll_caps_each_read_by_the_budget_left_at_dispatch() {
    let mut source = ScriptedReconcile::new(
        poll_secs(85),
        vec![
            poll_script_step(poll_secs(1), &[], false),
            poll_script_step(poll_secs(1), &[WRITE_LINE], true),
        ],
    );
    let outcome = run_scripted_poll(&mut source);
    assert_eq!(
        source.events,
        vec![
            "read timeout=5s".to_string(),
            "sleep 10ms".to_string(),
            "read timeout=3.99s".to_string(),
        ]
    );
    assert!(outcome.progress);
}

#[test]
fn reconcile_poll_cuts_the_last_sleep_to_the_time_left_and_then_stops() {
    let mut source = ScriptedReconcile::new(
        poll_secs(89),
        vec![poll_script_step(Duration::from_millis(995), &[], false)],
    );
    let outcome = run_scripted_poll(&mut source);
    assert_eq!(
        source.events,
        vec!["read timeout=1s".to_string(), "sleep 5ms".to_string()]
    );
    assert!(!outcome.progress);
}

#[test]
fn reconcile_poll_does_not_sleep_when_the_read_used_the_whole_budget() {
    let mut source = ScriptedReconcile::new(
        poll_secs(89),
        vec![poll_script_step(poll_secs(1), &[], false)],
    );
    let outcome = run_scripted_poll(&mut source);
    assert_eq!(source.events, vec!["read timeout=1s".to_string()]);
    assert!(!outcome.progress);
}

#[test]
fn reconcile_poll_never_starts_a_read_with_zero_budget() {
    let mut source = ScriptedReconcile::new(POLL_DEADLINE, Vec::new());
    let outcome = run_scripted_poll(&mut source);
    assert!(source.events.is_empty());
    assert!(!outcome.progress);
    assert_eq!(outcome.same_poll_error, None);
    assert_eq!(outcome.observed, PollObservation::default());
}

#[test]
fn reconcile_poll_rejects_a_write_and_marker_seen_after_the_deadline() {
    let mut source = ScriptedReconcile::new(
        poll_secs(85),
        vec![poll_script_step(poll_secs(6), &[WRITE_LINE], true)],
    );
    let outcome = run_scripted_poll(&mut source);
    assert_eq!(source.events, vec!["read timeout=5s".to_string()]);
    assert!(!outcome.progress);
    assert_eq!(outcome.same_poll_error, None);
    assert!(outcome.observed.write && outcome.observed.marker);
}

#[test]
fn reconcile_poll_rejects_a_landing_exactly_at_the_deadline() {
    let mut source = ScriptedReconcile::new(
        poll_secs(85),
        vec![poll_script_step(poll_secs(5), &[WRITE_LINE], true)],
    );
    let outcome = run_scripted_poll(&mut source);
    assert!(!outcome.progress);
    assert!(outcome.observed.write && outcome.observed.marker);
}

#[test]
fn reconcile_poll_accepts_a_landing_one_nanosecond_before_the_deadline() {
    let cost = poll_secs(5) - Duration::from_nanos(1);
    let mut source = ScriptedReconcile::new(
        poll_secs(85),
        vec![poll_script_step(cost, &[WRITE_LINE], true)],
    );
    let outcome = run_scripted_poll(&mut source);
    assert!(outcome.progress);
}

#[test]
fn reconcile_poll_reports_an_unexpected_error_even_after_the_deadline() {
    let mut source = ScriptedReconcile::new(
        poll_secs(85),
        vec![poll_script_step(
            poll_secs(6),
            &[WRITE_LINE, OTHER_LINE],
            true,
        )],
    );
    let outcome = run_scripted_poll(&mut source);
    assert_eq!(outcome.same_poll_error, Some(OTHER_LINE.to_string()));
    assert!(!outcome.progress);
}

#[test]
fn reconcile_poll_reports_a_task_panic_naming_the_refusal_even_after_the_deadline() {
    let panic_line = panic_with_refusal_text();
    let mut source = ScriptedReconcile::new(
        poll_secs(85),
        vec![poll_script_step(
            poll_secs(6),
            &[WRITE_LINE, panic_line.as_str()],
            true,
        )],
    );
    let outcome = run_scripted_poll(&mut source);
    assert_eq!(outcome.same_poll_error, Some(panic_line));
    assert!(!outcome.progress);
}

#[test]
fn reconcile_poll_does_not_accept_a_late_landing_beside_only_the_refusal() {
    let lines = [REFUSAL_LINE, WRITE_LINE];
    let mut source = ScriptedReconcile::new(
        poll_secs(85),
        vec![poll_script_step(poll_secs(6), &lines, true)],
    );
    let outcome = run_scripted_poll(&mut source);
    assert_eq!(outcome.same_poll_error, None);
    let log = ScriptedLog::new(&lines);
    let report = finish_poll(&log, 0, &outcome, &[], &plain_context);
    let message = report.verdict.expect_err("a late landing is not accepted");
    assert!(
        message.contains("did not write the reconciled snapshot"),
        "{message}"
    );
    assert!(
        message.contains("poll observed write=true, marker=true"),
        "{message}"
    );
    let expected = "poll observed write=true, marker=true; accepted=false";
    assert!(report.report_lines.iter().any(|line| line == expected));
}

#[test]
fn reconcile_poll_lands_early_with_one_read_at_the_full_cap() {
    let mut source = ScriptedReconcile::new(
        Duration::ZERO,
        vec![poll_script_step(poll_secs(1), &[WRITE_LINE], true)],
    );
    let outcome = run_scripted_poll(&mut source);
    assert_eq!(source.events, vec!["read timeout=30s".to_string()]);
    assert!(outcome.progress);
}

#[test]
fn reconcile_poll_keeps_polling_through_the_refusal_until_the_write_lands() {
    let mut source = ScriptedReconcile::new(
        Duration::ZERO,
        vec![
            poll_script_step(poll_secs(1), &[REFUSAL_LINE], false),
            poll_script_step(poll_secs(1), &[REFUSAL_LINE, WRITE_LINE], true),
        ],
    );
    let outcome = run_scripted_poll(&mut source);
    assert_eq!(
        source.events,
        vec![
            "read timeout=30s".to_string(),
            "sleep 10ms".to_string(),
            "read timeout=30s".to_string(),
        ]
    );
    assert!(outcome.progress);
    assert_eq!(outcome.same_poll_error, None);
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
    // #1098: a periodic checkpoint that refuses while the changed source has
    // not been republished (build_snapshot's source-identity check) is
    // fail-closed by design and the next tick retries, so that refusal alone
    // is not terminal. `run_reconcile_poll` is the loop and `poll_step` its
    // decision, both shared with their regression tests. The tolerated refusals
    // are reported below, and the test still fails if no reconciled write ever
    // lands.
    let mut source = LiveReconcileSource {
        client: &client,
        fixture: &fixture,
        baseline: &baseline,
        change_mark,
        deadline: next_tick + RECONCILE_POLL_WINDOW,
        latencies: Vec::new(),
        read_failures: Vec::new(),
        last_probe_text: String::new(),
    };
    let outcome = run_reconcile_poll(&mut source, READ_TIMEOUT, Duration::from_millis(10));
    let LiveReconcileSource {
        latencies,
        read_failures,
        last_probe_text,
        ..
    } = source;
    let max_latency = latencies.iter().copied().max();
    // Per-phase times, printed on every run and repeated in every failure
    // message of this test, so a slow CI run shows where its time went. The
    // poll window ({RECONCILE_POLL_WINDOW:?}) is measured from the tick after the
    // settle write, not from the start of the test. The timing, the printed
    // report and the verdict all come from the one final collection `finish_poll`
    // takes, the same function its regression tests call.
    let timing_inputs = TimingInputs {
        ready_after,
        settled_after,
        interval,
        change_to_poll_end: change_at.elapsed(),
        poll_window: RECONCILE_POLL_WINDOW,
        reads: latencies.len(),
        max_read: max_latency,
    };
    let report = finish_poll(
        &*client,
        change_mark,
        &outcome,
        &read_failures,
        &|collection| {
            let timing = format_poll_timing(&timing_inputs, collection, &outcome);
            let context = format!(
                "{timing}; writes={}, latencies={latencies:?}, last_probe={last_probe_text:?}, stderr tail:\n{}",
                collection.writes,
                client.log_tail(30)
            );
            PollContext { timing, context }
        },
    );
    let timing = report.timing.clone();
    eprintln!("1098 timing (poll phase): {timing}");
    for line in &report.report_lines {
        eprintln!("1098 {line}");
    }
    if let Err(message) = &report.verdict {
        panic!("{message}");
    }
    let logs_tail = client.log_tail(30);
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
    let after_marker = {
        let mut source = LiveMarkerSource {
            client: client.as_ref(),
            started: marker_started,
            deadline: marker_started + MARKER_RETRY_WINDOW,
        };
        let outcome = run_marker_probe(
            &mut source,
            MARKER_RETRY_WINDOW,
            Duration::from_secs(30),
            Duration::from_millis(500),
            RECONCILE_MARKER,
        );
        match marker_probe_verdict(outcome, marker_started.elapsed(), &timing) {
            Ok(reply) => reply,
            Err(message) => panic!("{message}"),
        }
    };
    eprintln!(
        "1098 timing (total): {timing}; marker_probe={:?} total={:?}",
        marker_started.elapsed(),
        test_started.elapsed()
    );
    if let Err(message) = check_first_hit(
        &after_marker,
        project_identity(&after_marker.envelope, "post-reconcile marker"),
        &baseline,
    ) {
        panic!("{message}");
    }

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

// ===== replay1135 private temporary overlay v2 (strip before final suite) =====
// Debug-only tests. Activation in the child is keyed by fixture root/mode plus a fixed sentinel
// file next to the fixture repo; the child never deletes any env-supplied or sentinel path.
// One-shot faults use process-local state in the child.

#[cfg(debug_assertions)]
const REPLAY_1135_ROOT_ENV: &str = "SYMFORGE_REPLAY_1135_ROOT";
#[cfg(debug_assertions)]
const REPLAY_1135_MODE_ENV: &str = "SYMFORGE_REPLAY_1135_MODE";
#[cfg(debug_assertions)]
const REPLAY_1135_SENTINEL_NAME: &str = "replay1135.sentinel";
#[cfg(debug_assertions)]
const REPLAY_1135_SUPPRESS_EVENT: &str =
    "replay1135 suppression intercepted periodic persistence attempt before write";

#[cfg(debug_assertions)]
fn replay_1135_sentinel_path(fixture: &Fixture) -> PathBuf {
    fixture
        .repo
        .parent()
        .expect("fixture repo must have a base directory")
        .join(REPLAY_1135_SENTINEL_NAME)
}

#[cfg(debug_assertions)]
fn replay_1135_start_client(fixture: &Fixture, mode: &'static str) -> Arc<Client> {
    let root_literal = fixture.repo.to_string_lossy().into_owned();
    let extra_env = [
        (
            "SYMFORGE_TOOLS",
            "code_execute,search_symbols,status,health",
        ),
        (REPLAY_1135_ROOT_ENV, root_literal.as_str()),
        (REPLAY_1135_MODE_ENV, mode),
    ];
    Client::start(fixture, &extra_env)
}

#[cfg(debug_assertions)]
fn replay_1135_project_evidence<'a>(envelope: &'a Value) -> Option<&'a Value> {
    envelope["receipts"].as_array()?.iter().find_map(|receipt| {
        if receipt["source"] != json!("project") {
            return None;
        }
        receipt.get("project").filter(|project| project.is_object())
    })
}

#[cfg(debug_assertions)]
fn replay_1135_project_generation(envelope: &Value) -> Option<u64> {
    replay_1135_project_evidence(envelope)?["generation"].as_u64()
}

#[cfg(debug_assertions)]
fn replay_1135_generation_from_text(text: &str) -> Option<u64> {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|envelope| replay_1135_project_generation(&envelope))
}

#[cfg(debug_assertions)]
fn replay_1135_project_fields(envelope: &Value) -> String {
    let Some(project) = replay_1135_project_evidence(envelope) else {
        return "project_receipt=missing".to_owned();
    };
    format!(
        "project_id={} project_name={} canonical_root={} generation={} index_state={} index_symbols={} index_files={} freshness={} trust={}",
        project["project_id"],
        project["project_name"],
        project["canonical_root"],
        project["generation"],
        project["index_state"],
        project["index_symbols"],
        project["index_files"],
        project["freshness"],
        project["trust"]
    )
}

#[cfg(debug_assertions)]
fn replay_1135_notice_fields(envelope: &Value) -> String {
    let Some(notices) = envelope["notices"].as_array() else {
        return "notices=none".to_owned();
    };
    if notices.is_empty() {
        return "notices=[]".to_owned();
    }
    let rows: Vec<String> = notices
        .iter()
        .map(|notice| {
            format!(
                "call={} op={} unparsed_files={} withheld_files={} omitted_rows={} omitted_rows_inexact={} withheld={}",
                notice["call"],
                notice["op"],
                notice["unparsed_files"],
                notice["withheld_files"],
                notice["omitted_rows"],
                notice["omitted_rows_inexact"],
                notice["withheld"]
            )
        })
        .collect();
    format!("notices=[{}]", rows.join("; "))
}

#[cfg(debug_assertions)]
struct Replay1135ReplyFacts {
    fields: String,
    status_ok: bool,
    found_marker: bool,
    same_project: bool,
    generation: Option<u64>,
}

#[cfg(debug_assertions)]
fn replay_1135_inspect_reply(
    reply: &ScriptReply,
    baseline: &ProjectIdentity,
    label: &str,
) -> Replay1135ReplyFacts {
    let envelope = &reply.envelope;
    let identity = project_identity(envelope, label);
    let same_project = matches!(&identity, Ok(found) if found == baseline);
    let status_ok = envelope["status"] == json!("ok");
    let found_marker = reply.text.contains(RECONCILE_MARKER);
    let generation = replay_1135_project_generation(envelope);
    let value = envelope.get("value").cloned().unwrap_or(Value::Null);
    let value_len = value.as_array().map(|rows| rows.len());
    let notice_fields = replay_1135_notice_fields(envelope);
    let project_fields = replay_1135_project_fields(envelope);
    let fields = format!(
        "status={} status_ok={status_ok} value={value} value_len={value_len:?} {notice_fields} {project_fields} identity={identity:?} same_project={same_project} generation={generation:?} elapsed={:?}",
        envelope["status"], reply.elapsed
    );
    Replay1135ReplyFacts {
        fields,
        status_ok,
        found_marker,
        same_project,
        generation,
    }
}

#[cfg(debug_assertions)]
struct Replay1135SnapshotFacts {
    summary: String,
    payload_present: bool,
    content_marker: bool,
    marker_symbol: bool,
}

#[cfg(debug_assertions)]
fn replay_1135_snapshot_facts(
    snapshot: Option<&symforge::live_index::persist::IndexSnapshot>,
    expected_digest: Option<&str>,
    byte_marker_at_poll_end: bool,
) -> Replay1135SnapshotFacts {
    let Some(snapshot) = snapshot else {
        return Replay1135SnapshotFacts {
            summary: format!("snapshot=None byte_marker_at_poll_end={byte_marker_at_poll_end}"),
            payload_present: false,
            content_marker: false,
            marker_symbol: false,
        };
    };
    let digest_matches =
        expected_digest.is_some_and(|expected| expected == snapshot.dismissal_store_digest);
    let Some(payload) = snapshot.files.get("src/payload.rs") else {
        return Replay1135SnapshotFacts {
            summary: format!(
                "snapshot=Some files={} payload_present=false byte_marker_at_poll_end={byte_marker_at_poll_end} digest={} expected_digest={expected_digest:?} digest_matches={digest_matches} project_id={}",
                snapshot.files.len(),
                snapshot.dismissal_store_digest,
                snapshot.project_id.0
            ),
            payload_present: false,
            content_marker: false,
            marker_symbol: false,
        };
    };
    let marker_symbol = payload
        .symbols
        .iter()
        .any(|symbol| symbol.name == RECONCILE_MARKER);
    let content_marker = payload
        .content
        .windows(RECONCILE_MARKER.len())
        .any(|window| window == RECONCILE_MARKER.as_bytes());
    let parse_status = format!("{:?}", payload.parse_status);
    let parse_diagnostic = payload
        .parse_diagnostic
        .as_ref()
        .map(|diagnostic| format!("{diagnostic:?}"));
    let summary = format!(
        "snapshot=Some files={} payload_present=true byte_marker_at_poll_end={byte_marker_at_poll_end} content_marker={content_marker} marker_symbol={marker_symbol} symbols={} parse_status={parse_status} parse_diagnostic={parse_diagnostic:?} digest={} expected_digest={expected_digest:?} digest_matches={digest_matches} project_id={} manifest_digest={}",
        snapshot.files.len(),
        payload.symbols.len(),
        snapshot.dismissal_store_digest,
        snapshot.project_id.0,
        snapshot.source_identity.manifest_digest
    );
    Replay1135SnapshotFacts {
        summary,
        payload_present: true,
        content_marker,
        marker_symbol,
    }
}

#[cfg(debug_assertions)]
fn replay_1135_snapshot_summary(fixture: &Fixture) -> String {
    let byte_marker = snapshot_contains_marker(fixture);
    let Some(snapshot) = symforge::live_index::persist::load_snapshot_for_root(&fixture.repo) else {
        return format!("snapshot=None byte_marker={byte_marker}");
    };
    let Some(payload) = snapshot.files.get("src/payload.rs") else {
        return format!(
            "snapshot=Some files={} payload=missing byte_marker={byte_marker} project_id={}",
            snapshot.files.len(),
            snapshot.project_id.0
        );
    };
    let marker_symbol = payload
        .symbols
        .iter()
        .any(|symbol| symbol.name == RECONCILE_MARKER);
    let content_marker = payload
        .content
        .windows(RECONCILE_MARKER.len())
        .any(|window| window == RECONCILE_MARKER.as_bytes());
    let parse_status = format!("{:?}", payload.parse_status);
    let parse_diagnostic = payload
        .parse_diagnostic
        .as_ref()
        .map(|diagnostic| format!("{diagnostic:?}"));
    format!(
        "snapshot files={} byte_marker={byte_marker} content_marker={content_marker} marker_symbol={marker_symbol} symbols={} parse_status={parse_status} parse_diagnostic={parse_diagnostic:?} project_id={}",
        snapshot.files.len(),
        payload.symbols.len(),
        snapshot.project_id.0
    )
}

#[cfg(debug_assertions)]
fn replay_1135_log_entries(client: &Client, mark: usize) -> Vec<(Instant, String)> {
    let logs = client.logs.lock().unwrap();
    logs.iter().skip(mark).cloned().collect()
}

#[cfg(debug_assertions)]
fn replay_1135_periodic_events(entries: &[(Instant, String)]) -> Vec<String> {
    entries
        .iter()
        .filter(|(_, line)| {
            line.contains(PERIODIC_WRITE_MARK)
                || line.contains("periodic checkpoint failed")
                || line.contains("periodic checkpoint task panicked")
        })
        .map(|(_, line)| line.clone())
        .collect()
}

#[cfg(debug_assertions)]
fn replay_1135_periodic_warnings(entries: &[(Instant, String)]) -> Vec<String> {
    entries
        .iter()
        .filter(|(_, line)| {
            line.contains("periodic checkpoint failed")
                || line.contains("periodic checkpoint task panicked")
        })
        .map(|(_, line)| line.clone())
        .collect()
}

#[cfg(debug_assertions)]
fn replay_1135_wait_for_line(client: &Client, mark: usize, needle: &str, wait: Duration) -> String {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(line) = client
            .lines_since(mark)
            .into_iter()
            .find(|line| line.contains(needle))
        {
            return line;
        }
        assert!(
            Instant::now() < deadline,
            "replay1135 line {needle:?} never appeared; stderr tail:\n{}",
            client.log_tail(60)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(debug_assertions)]
struct Replay1135Setup {
    client: Arc<Client>,
    baseline: ProjectIdentity,
    baseline_generation: Option<u64>,
    ready_after: Duration,
    interval: Duration,
    settled_at: Instant,
    settled_after: Duration,
    settled_line: String,
    sentinel: PathBuf,
}

#[cfg(debug_assertions)]
fn replay_1135_setup(fixture: &Fixture, mode: &'static str) -> Replay1135Setup {
    let started = Instant::now();
    let client = replay_1135_start_client(fixture, mode);
    let baseline_reply = client.wait_ready();
    let ready_after = started.elapsed();
    let baseline = project_identity(&baseline_reply.envelope, "replay1135 baseline")
        .expect("replay1135 baseline identity");
    let baseline_generation = replay_1135_project_generation(&baseline_reply.envelope);
    let (_enabled_at, interval) = client.wait_enabled_timing(Duration::from_secs(60));
    let sentinel = replay_1135_sentinel_path(fixture);
    assert!(
        !sentinel.exists(),
        "replay1135 sentinel must not exist before the fixture change: {}",
        sentinel.display()
    );
    let settle_mark = client.log_mark();
    let (settled_at, settled_line) = client.wait_for_periodic_write_after(
        settle_mark,
        interval * 2 + Duration::from_secs(60),
    );
    let settled_after = started.elapsed();
    Replay1135Setup {
        client,
        baseline,
        baseline_generation,
        ready_after,
        interval,
        settled_at,
        settled_after,
        settled_line,
        sentinel,
    }
}

#[cfg(debug_assertions)]
fn replay_1135_change_fixture(
    client: &Client,
    fixture: &Fixture,
    settled_at: Instant,
    interval: Duration,
    sentinel: Option<&Path>,
) -> (usize, Instant, Instant) {
    let next_tick = settled_at + interval;
    let lead = Duration::from_millis(300).min(interval / 2);
    sleep_until(next_tick - lead);
    let change_mark = client.log_mark();
    fixture.write_changed_store_and_payload_through_external_links();
    let change_at = Instant::now();
    if let Some(sentinel) = sentinel {
        std::fs::write(sentinel, b"armed at fixture change\n")
            .expect("write replay1135 sentinel");
    }
    (change_mark, change_at, next_tick)
}

#[cfg(debug_assertions)]
struct Replay1135Poll {
    outcome: PollOutcome,
    latencies: Vec<Duration>,
    read_failures: Vec<String>,
    last_probe_text: String,
    ended_at: Instant,
}

#[cfg(debug_assertions)]
fn replay_1135_poll(
    client: &Arc<Client>,
    fixture: &Fixture,
    baseline: &ProjectIdentity,
    change_mark: usize,
    next_tick: Instant,
) -> Replay1135Poll {
    let mut source = LiveReconcileSource {
        client: client.as_ref(),
        fixture,
        baseline,
        change_mark,
        deadline: next_tick + RECONCILE_POLL_WINDOW,
        latencies: Vec::new(),
        read_failures: Vec::new(),
        last_probe_text: String::new(),
    };
    let outcome = run_reconcile_poll(&mut source, READ_TIMEOUT, Duration::from_millis(10));
    let ended_at = Instant::now();
    let LiveReconcileSource {
        latencies,
        read_failures,
        last_probe_text,
        ..
    } = source;
    Replay1135Poll {
        outcome,
        latencies,
        read_failures,
        last_probe_text,
        ended_at,
    }
}

#[cfg(debug_assertions)]
fn replay_1135_finish(
    client: &Client,
    setup: &Replay1135Setup,
    change_mark: usize,
    change_at: Instant,
    poll: &Replay1135Poll,
) -> PollReport {
    let timing_inputs = TimingInputs {
        ready_after: setup.ready_after,
        settled_after: setup.settled_after,
        interval: setup.interval,
        change_to_poll_end: poll.ended_at.saturating_duration_since(change_at),
        poll_window: RECONCILE_POLL_WINDOW,
        reads: poll.latencies.len(),
        max_read: poll.latencies.iter().copied().max(),
    };
    finish_poll(
        client,
        change_mark,
        &poll.outcome,
        &poll.read_failures,
        &|collection| {
            let timing = format_poll_timing(&timing_inputs, collection, &poll.outcome);
            let context = format!(
                "{timing}; writes={}; poll_ended_at={:?}; last_probe={:?}; stderr tail:\n{}",
                collection.writes,
                poll.ended_at.saturating_duration_since(change_at),
                poll.last_probe_text,
                client.log_tail(40)
            );
            PollContext { timing, context }
        },
    )
}

#[cfg(debug_assertions)]
fn replay_1135_run_panic_case(mode: &'static str, panic_text: &str) {
    let _serial = serial_guard();
    let fixture = Fixture::new();
    let setup = replay_1135_setup(&fixture, mode);
    assert!(
        setup.settled_line.contains(PERIODIC_WRITE_MARK),
        "replay1135 {mode}: initial settlement was not a real periodic write: {}",
        setup.settled_line
    );
    let (change_mark, change_at, next_tick) = replay_1135_change_fixture(
        &setup.client,
        &fixture,
        setup.settled_at,
        setup.interval,
        Some(&setup.sentinel),
    );
    let poll = replay_1135_poll(
        &setup.client,
        &fixture,
        &setup.baseline,
        change_mark,
        next_tick,
    );
    let poll_ended_at = poll.ended_at;
    let writes_at_poll_end = setup.client.periodic_write_count_since(change_mark);
    let marker_at_poll_end = snapshot_contains_marker(&fixture);
    eprintln!(
        "replay1135 {mode}: poll_end change_to_poll_end={:?} poll_progress={} same_poll_error={:?} observed_write={} observed_marker={} writes_at_poll_end={} marker_at_poll_end={}",
        poll_ended_at.saturating_duration_since(change_at),
        poll.outcome.progress,
        poll.outcome.same_poll_error,
        poll.outcome.observed.write,
        poll.outcome.observed.marker,
        writes_at_poll_end,
        marker_at_poll_end
    );
    let later_write = setup.client.wait_for_periodic_write_after(
        change_mark,
        setup.interval * 4 + Duration::from_secs(60),
    );
    let marker_after_later_write = snapshot_contains_marker(&fixture);
    let entries = replay_1135_log_entries(&setup.client, change_mark);
    let events = replay_1135_periodic_events(&entries);
    let report = replay_1135_finish(&setup.client, &setup, change_mark, change_at, &poll);
    eprintln!(
        "replay1135 {mode}: poll_progress={} same_poll_error={:?} poll_end_to_later_write={:?} marker_after_later_write={} events={events:?}",
        poll.outcome.progress,
        poll.outcome.same_poll_error,
        later_write
            .0
            .saturating_duration_since(poll_ended_at),
        marker_after_later_write
    );
    for line in &report.report_lines {
        eprintln!("replay1135 {mode} report: {line}");
    }
    eprintln!("replay1135 {mode} timing: {}", report.timing);
    assert!(
        marker_after_later_write,
        "replay1135 {mode}: the one-shot fault must be followed by a real write that leaves the marker in the snapshot; events={events:?}; stderr tail:\n{}",
        setup.client.log_tail(60)
    );
    let message = match &report.verdict {
        Ok(()) => panic!(
            "replay1135 {mode}: the live probe accepted a task panic at the {mode} site; writes_at_poll_end={writes_at_poll_end} marker_at_poll_end={marker_at_poll_end} events={events:?}; stderr tail:\n{}",
            setup.client.log_tail(80)
        ),
        Err(message) => message.clone(),
    };
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (rejected in the poll iteration that saw it): "
        )),
        "replay1135 {mode}: {message}"
    );
    assert!(
        message.contains("periodic checkpoint task panicked"),
        "replay1135 {mode}: {message}"
    );
    assert!(message.contains(panic_text), "replay1135 {mode}: {message}");
    assert!(
        poll.outcome
            .same_poll_error
            .as_deref()
            .is_some_and(|line| line.contains(panic_text)),
        "replay1135 {mode}: poll did not reject the panic in the iteration that saw it: same_poll_error={:?}; events={events:?}",
        poll.outcome.same_poll_error
    );
    let panic_index = entries
        .iter()
        .position(|(_, line)| line.contains("periodic checkpoint task panicked"))
        .expect("replay1135 panic line in ordered log");
    let write_index = entries
        .iter()
        .position(|(_, line)| line.contains(PERIODIC_WRITE_MARK))
        .expect("replay1135 later write line in ordered log");
    assert!(
        panic_index < write_index,
        "replay1135 {mode}: the later write did not follow the panic in log order; events={events:?}"
    );
    setup.client.shutdown();
}

#[cfg(debug_assertions)]
#[test]
fn replay_1135_join_panic_prepare_site() {
    replay_1135_run_panic_case("prepare", "replay1135 injected prepare task panic");
}

#[cfg(debug_assertions)]
#[test]
fn replay_1135_join_panic_write_site() {
    replay_1135_run_panic_case("write", "replay1135 injected write task panic");
}

#[cfg(debug_assertions)]
#[test]
fn replay_1135_disk_full_warning_then_real_write_and_marker() {
    let _serial = serial_guard();
    let fixture = Fixture::new();
    let setup = replay_1135_setup(&fixture, "disk_full_after_write");
    assert!(
        setup.settled_line.contains(PERIODIC_WRITE_MARK),
        "replay1135 disk_full: initial settlement was not a real periodic write: {}",
        setup.settled_line
    );
    let (change_mark, change_at, next_tick) = replay_1135_change_fixture(
        &setup.client,
        &fixture,
        setup.settled_at,
        setup.interval,
        Some(&setup.sentinel),
    );
    let poll = replay_1135_poll(
        &setup.client,
        &fixture,
        &setup.baseline,
        change_mark,
        next_tick,
    );
    let poll_ended_at = poll.ended_at;
    let writes_at_poll_end = setup.client.periodic_write_count_since(change_mark);
    let marker_at_poll_end = snapshot_contains_marker(&fixture);
    let warning = poll.outcome.same_poll_error.clone();
    eprintln!(
        "replay1135 disk_full: poll_end change_to_poll_end={:?} poll_progress={} same_poll_error={:?} observed_write={} observed_marker={} writes_at_poll_end={} marker_at_poll_end={}",
        poll_ended_at.saturating_duration_since(change_at),
        poll.outcome.progress,
        poll.outcome.same_poll_error,
        poll.outcome.observed.write,
        poll.outcome.observed.marker,
        writes_at_poll_end,
        marker_at_poll_end
    );
    let later_write = setup.client.wait_for_periodic_write_after(
        change_mark,
        setup.interval * 4 + Duration::from_secs(60),
    );
    let marker_after_later_write = snapshot_contains_marker(&fixture);
    let entries = replay_1135_log_entries(&setup.client, change_mark);
    let events = replay_1135_periodic_events(&entries);
    let report = replay_1135_finish(&setup.client, &setup, change_mark, change_at, &poll);
    eprintln!(
        "replay1135 disk_full: poll_progress={} same_poll_error={:?} marker_at_poll_end={} later_write_at={:?} marker_after_later_write={} events={events:?}",
        poll.outcome.progress,
        poll.outcome.same_poll_error,
        marker_at_poll_end,
        later_write.0.saturating_duration_since(change_at),
        marker_after_later_write
    );
    for line in &report.report_lines {
        eprintln!("replay1135 disk_full report: {line}");
    }
    eprintln!("replay1135 disk_full timing: {}", report.timing);
    let warning_line = warning.expect(
        "replay1135 disk_full: the injected warning must be rejected in the poll iteration that saw it",
    );
    assert!(
        warning_line.contains(
            "periodic checkpoint failed: injected disk full while writing the checkpoint"
        ),
        "replay1135 disk_full: {warning_line}"
    );
    assert!(
        !poll.outcome.progress,
        "replay1135 disk_full: a later successful write must not accept the poll; events={events:?}"
    );
    assert!(
        marker_after_later_write,
        "replay1135 disk_full: the real write after the injected warning must leave the marker in the snapshot; events={events:?}; stderr tail:\n{}",
        setup.client.log_tail(60)
    );
    let message = match &report.verdict {
        Ok(()) => panic!(
            "replay1135 disk_full: the final verdict accepted the injected warning; events={events:?}; stderr tail:\n{}",
            setup.client.log_tail(80)
        ),
        Err(message) => message.clone(),
    };
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (rejected in the poll iteration that saw it): "
        )),
        "replay1135 disk_full: {message}"
    );
    assert!(
        message.contains("injected disk full while writing the checkpoint"),
        "replay1135 disk_full: {message}"
    );
    let warning_index = entries
        .iter()
        .position(|(_, line)| {
            line.contains("periodic checkpoint failed: injected disk full while writing the checkpoint")
        })
        .expect("replay1135 injected warning in ordered log");
    let write_index = entries
        .iter()
        .position(|(_, line)| line.contains(PERIODIC_WRITE_MARK))
        .expect("replay1135 later write line in ordered log");
    assert!(
        warning_index < write_index,
        "replay1135 disk_full: the later write did not follow the injected warning in log order; events={events:?}"
    );
    setup.client.shutdown();
}

#[cfg(debug_assertions)]
#[test]
fn replay_1135_final_only_warning_through_live_collector() {
    let _serial = serial_guard();
    let fixture = Fixture::new();
    let setup = replay_1135_setup(&fixture, "final_warning");
    let (change_mark, change_at, next_tick) = replay_1135_change_fixture(
        &setup.client,
        &fixture,
        setup.settled_at,
        setup.interval,
        None,
    );
    let poll = replay_1135_poll(
        &setup.client,
        &fixture,
        &setup.baseline,
        change_mark,
        next_tick,
    );
    let poll_ended_at = poll.ended_at;
    eprintln!(
        "replay1135 final_only: poll_end change_to_poll_end={:?} poll_progress={} same_poll_error={:?} observed_marker={} writes_at_poll_end={}",
        poll_ended_at.saturating_duration_since(change_at),
        poll.outcome.progress,
        poll.outcome.same_poll_error,
        poll.outcome.observed.marker,
        setup.client.periodic_write_count_since(change_mark)
    );
    assert!(
        poll.outcome.progress,
        "replay1135 final_only: natural poll did not land before arming the final warning: same_poll_error={:?}; stderr tail:\n{}",
        poll.outcome.same_poll_error,
        setup.client.log_tail(60)
    );
    assert!(
        poll.outcome.same_poll_error.is_none(),
        "replay1135 final_only: unexpected same-poll error before arming: {:?}",
        poll.outcome.same_poll_error
    );
    assert!(
        snapshot_contains_marker(&fixture),
        "replay1135 final_only: natural poll landed without snapshot marker"
    );
    let arm_mark = setup.client.log_mark();
    std::fs::write(&setup.sentinel, b"final-only warning\n")
        .expect("write replay1135 final sentinel");
    let warning_line = replay_1135_wait_for_line(
        &setup.client,
        arm_mark,
        "injected final-only disk full",
        setup.interval * 4 + Duration::from_secs(20),
    );
    let entries = replay_1135_log_entries(&setup.client, change_mark);
    let events = replay_1135_periodic_events(&entries);
    let report = replay_1135_finish(&setup.client, &setup, change_mark, change_at, &poll);
    eprintln!(
        "replay1135 final_only: poll_accepted={} same_poll_error={:?} warning={warning_line:?} events={events:?}",
        poll.outcome.progress, poll.outcome.same_poll_error
    );
    for line in &report.report_lines {
        eprintln!("replay1135 final_only report: {line}");
    }
    eprintln!("replay1135 final_only timing: {}", report.timing);
    let message = match &report.verdict {
        Ok(()) => panic!(
            "replay1135 final_only: the final collection accepted the live final-only warning; events={events:?}; stderr tail:\n{}",
            setup.client.log_tail(80)
        ),
        Err(message) => message.clone(),
    };
    assert!(
        message.starts_with(&format!(
            "{PRIMARY_PREFIX} (first seen in the final collection): "
        )),
        "replay1135 final_only: {message}"
    );
    assert!(
        message.contains("injected final-only disk full while writing the checkpoint"),
        "replay1135 final_only: {message}"
    );
    let write_index = entries
        .iter()
        .position(|(_, line)| line.contains(PERIODIC_WRITE_MARK))
        .expect("replay1135 landed write in ordered log");
    let warning_index = entries
        .iter()
        .position(|(_, line)| line.contains("injected final-only disk full"))
        .expect("replay1135 final-only warning in ordered log");
    assert!(
        warning_index > write_index,
        "replay1135 final_only: the final-only warning must follow the landed write; events={events:?}"
    );
    setup.client.shutdown();
}

#[cfg(debug_assertions)]
#[test]
fn replay_1135_no_write_post_change_full_window() {
    let _serial = serial_guard();
    let fixture = Fixture::new();
    let setup = replay_1135_setup(&fixture, "suppress_write");
    assert!(
        setup.settled_line.contains(PERIODIC_WRITE_MARK),
        "replay1135 no_write: initial settlement was not a real periodic write: {}",
        setup.settled_line
    );
    assert!(
        fixture.snapshot_path().is_file(),
        "replay1135 no_write: initial settled snapshot file missing"
    );
    assert!(
        !snapshot_contains_marker(&fixture),
        "replay1135 no_write: initial snapshot already carries the marker"
    );
    let (change_mark, change_at, next_tick) = replay_1135_change_fixture(
        &setup.client,
        &fixture,
        setup.settled_at,
        setup.interval,
        Some(&setup.sentinel),
    );
    let poll = replay_1135_poll(
        &setup.client,
        &fixture,
        &setup.baseline,
        change_mark,
        next_tick,
    );
    eprintln!("replay1135 no_write: poll.read_failures={:?}", poll.read_failures);
    let poll_ended_at = poll.ended_at;
    let elapsed_from_next_tick = poll_ended_at.saturating_duration_since(next_tick);
    let overrun = elapsed_from_next_tick.saturating_sub(RECONCILE_POLL_WINDOW);
    let writes = setup.client.periodic_write_count_since(change_mark);
    let marker_in_snapshot = snapshot_contains_marker(&fixture);
    let failures = setup.client.periodic_failures_since(change_mark);
    let entries = replay_1135_log_entries(&setup.client, change_mark);
    let events = replay_1135_periodic_events(&entries);
    let intercept_count = entries
        .iter()
        .filter(|(_, line)| line.contains(REPLAY_1135_SUPPRESS_EVENT))
        .count();
    eprintln!(
        "replay1135 no_write: poll_end change_to_poll_end={:?} elapsed_from_next_tick={elapsed_from_next_tick:?} window={RECONCILE_POLL_WINDOW:?} overrun={overrun:?} progress={} same_poll_error={:?} writes={writes} marker_in_snapshot={marker_in_snapshot} intercept_events={intercept_count} failures={failures:?} reads={} max_read={:?} read_failures={} events={events:?}",
        poll_ended_at.saturating_duration_since(change_at),
        poll.outcome.progress,
        poll.outcome.same_poll_error,
        poll.latencies.len(),
        poll.latencies.iter().copied().max(),
        poll.read_failures.len()
    );
    let snapshot_summary = replay_1135_snapshot_summary(&fixture);
    let report = replay_1135_finish(&setup.client, &setup, change_mark, change_at, &poll);
    for line in &report.report_lines {
        eprintln!("replay1135 no_write report: {line}");
    }
    eprintln!("replay1135 no_write timing: {}", report.timing);
    assert!(
        intercept_count > 0,
        "replay1135 no_write: suppression never intercepted a real post-settlement persistence attempt; events={events:?}; stderr tail:\n{}",
        setup.client.log_tail(80)
    );
    assert_eq!(
        writes, 0,
        "replay1135 no_write: suppressed persistence still logged a post-change write; intercept_events={intercept_count} events={events:?}"
    );
    assert!(
        !marker_in_snapshot,
        "replay1135 no_write: suppressed persistence left the marker in the snapshot; snapshot={snapshot_summary}"
    );
    assert!(
        !poll.outcome.progress,
        "replay1135 no_write: the missing-progress poll unexpectedly accepted"
    );
    assert!(
        poll.outcome.same_poll_error.is_none(),
        "replay1135 no_write: suppression must not synthesize a same-poll failure line: {:?}",
        poll.outcome.same_poll_error
    );
    assert!(
        first_unexpected_failure(&failures).is_none(),
        "replay1135 no_write: unexpected periodic warning during the no-write window: {failures:?}"
    );
    assert!(
        !poll.latencies.is_empty(),
        "replay1135 no_write: the poll did not issue any interactive read"
    );
    assert!(
        elapsed_from_next_tick >= RECONCILE_POLL_WINDOW,
        "replay1135 no_write: the poll ended before the full window: elapsed={elapsed_from_next_tick:?} window={RECONCILE_POLL_WINDOW:?}"
    );
    let message = match &report.verdict {
        Ok(()) => panic!(
            "replay1135 no_write: the missing-progress verdict accepted a no-write window; events={events:?}; stderr tail:\n{}",
            setup.client.log_tail(80)
        ),
        Err(message) => message.clone(),
    };
    assert!(
        message.starts_with("periodic checkpoint did not write the reconciled snapshot"),
        "replay1135 no_write: {message}"
    );
    assert!(
        report
            .timing
            .contains("reconciled_write_landed=false accepted=false"),
        "replay1135 no_write: {}",
        report.timing
    );
    setup.client.shutdown();
}

#[cfg(debug_assertions)]
#[test]
fn replay_1135_natural_1098_visibility_and_parse() {
    let _serial = serial_guard();
    let fixture = Fixture::new();
    let setup = replay_1135_setup(&fixture, "none");
    assert!(
        setup.settled_line.contains(PERIODIC_WRITE_MARK),
        "replay1135 natural: initial settlement was not a real periodic write: {}",
        setup.settled_line
    );
    assert!(
        fixture.snapshot_path().is_file(),
        "replay1135 natural: initial settled snapshot file missing"
    );
    assert!(
        !snapshot_contains_marker(&fixture),
        "replay1135 natural: initial snapshot already carries the marker"
    );
    let (change_mark, change_at, next_tick) = replay_1135_change_fixture(
        &setup.client,
        &fixture,
        setup.settled_at,
        setup.interval,
        None,
    );
    let poll = replay_1135_poll(
        &setup.client,
        &fixture,
        &setup.baseline,
        change_mark,
        next_tick,
    );
    let poll_ended_at = poll.ended_at;
    let writes_at_poll_end = setup.client.periodic_write_count_since(change_mark);
    let poll_marker_observed = poll.outcome.observed.marker;
    let poll_end_marker_bytes = snapshot_contains_marker(&fixture);
    let generation_at_poll_end = replay_1135_generation_from_text(&poll.last_probe_text);
    eprintln!(
        "replay1135 natural poll_end change_to_poll_end={:?} progress={} same_poll_error={:?} observed_write={} observed_marker={} poll_end_marker_bytes={} writes={} baseline_generation={:?} generation_at_poll_end={:?}",
        poll_ended_at.saturating_duration_since(change_at),
        poll.outcome.progress,
        poll.outcome.same_poll_error,
        poll.outcome.observed.write,
        poll_marker_observed,
        poll_end_marker_bytes,
        writes_at_poll_end,
        setup.baseline_generation,
        generation_at_poll_end
    );
    let report = replay_1135_finish(&setup.client, &setup, change_mark, change_at, &poll);
    for line in &report.report_lines {
        eprintln!("replay1135 natural report: {line}");
    }
    eprintln!("replay1135 natural timing: {}", report.timing);

    const MARKER_RETRY_WINDOW: Duration = Duration::from_secs(20);
    let expected_digest = fixture
        .store_digest_after_change
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    let snapshot_sample_started = Instant::now();
    let snapshot_writes_before = setup.client.periodic_write_count_since(change_mark);
    let pre_read_snapshot = symforge::live_index::persist::load_snapshot_for_root(&fixture.repo);
    let snapshot_sample_finished = Instant::now();
    let snapshot_writes_after = setup.client.periodic_write_count_since(change_mark);
    let snapshot_digest = pre_read_snapshot
        .as_ref()
        .map(|snapshot| snapshot.dismissal_store_digest.clone());
    let snapshot_payload_present = pre_read_snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.files.contains_key("src/payload.rs"));
    let snapshot_project_id = pre_read_snapshot
        .as_ref()
        .map(|snapshot| snapshot.project_id.0.to_string());
    let snapshot_sample_poll_offset =
        snapshot_sample_started.saturating_duration_since(poll_ended_at);
    let snapshot_sample_finished_poll_offset =
        snapshot_sample_finished.saturating_duration_since(poll_ended_at);

    let marker_started = Instant::now();
    let marker_deadline = marker_started + MARKER_RETRY_WINDOW;
    let mut marker_source = LiveMarkerSource {
        client: setup.client.as_ref(),
        started: marker_started,
        deadline: marker_deadline,
    };
    let first_remaining = MARKER_RETRY_WINDOW.saturating_sub(marker_source.elapsed());
    let first_read = if first_remaining.is_zero() {
        Err("marker retry window exhausted before the first live read".to_owned())
    } else {
        marker_source.read(Duration::from_secs(30).min(first_remaining))
    };
    let first_read_elapsed = marker_source.elapsed();
    let first_query_poll_offset = marker_started.saturating_duration_since(poll_ended_at);
    let writes_after_first_query = setup.client.periodic_write_count_since(change_mark);

    let first_facts = match &first_read {
        Ok(reply) => Some(replay_1135_inspect_reply(
            reply,
            &setup.baseline,
            "first live marker read",
        )),
        Err(_) => None,
    };
    let first_status_ok = first_facts
        .as_ref()
        .is_some_and(|facts| facts.status_ok);
    let first_found_marker = first_facts
        .as_ref()
        .is_some_and(|facts| facts.found_marker);
    let first_same_project = first_facts
        .as_ref()
        .is_some_and(|facts| facts.same_project);
    let first_generation = first_facts.as_ref().and_then(|facts| facts.generation);
    let first_empty_success = first_status_ok && !first_found_marker;
    let first_read_fields = first_facts.as_ref().map(|facts| facts.fields.clone());
    let first_read_failure = match &first_read {
        Err(error) => Some(format!("first live marker read error: {error}")),
        Ok(reply) => {
            if reply.envelope["status"] != json!("ok") {
                Some(format!(
                    "first live marker read status not ok: {}",
                    reply.text
                ))
            } else if !reply.text.contains(RECONCILE_MARKER) {
                let value = reply
                    .envelope
                    .get("value")
                    .cloned()
                    .unwrap_or(Value::Null);
                let notice_fields = replay_1135_notice_fields(&reply.envelope);
                Some(format!(
                    "first live marker read missed the published marker (empty success): same_project={first_same_project} value={value} {notice_fields}"
                ))
            } else {
                match check_first_hit(
                    reply,
                    project_identity(&reply.envelope, "first live marker read"),
                    &setup.baseline,
                ) {
                    Ok(()) => {
                        if replay_1135_project_generation(&reply.envelope).is_none() {
                            Some("first live marker read project receipt missing generation".to_owned())
                        } else {
                            None
                        }
                    }
                    Err(message) => Some(message),
                }
            }
        }
    };

    let mut raw_errors: Vec<String> = Vec::new();
    if let Err(error) = &first_read {
        raw_errors.push(format!("first_read error: {error}"));
    }
    let mut later_observations: Vec<String> = Vec::new();
    let mut later_attempts = 0usize;
    let mut later_found = false;
    let mut last_later_generation: Option<u64> = None;
    if first_empty_success && marker_source.elapsed() < MARKER_RETRY_WINDOW {
        loop {
            let remaining = MARKER_RETRY_WINDOW.saturating_sub(marker_source.elapsed());
            if remaining.is_zero() {
                break;
            }
            later_attempts += 1;
            let attempt_started = marker_source.elapsed();
            let attempt = marker_source.read(Duration::from_secs(30).min(remaining));
            let attempt_elapsed = marker_source.elapsed();
            match &attempt {
                Ok(reply) => {
                    let facts = replay_1135_inspect_reply(
                        reply,
                        &setup.baseline,
                        "later live marker probe",
                    );
                    let found = facts.found_marker;
                    last_later_generation = facts.generation;
                    later_observations.push(format!(
                        "later_probe={later_attempts} started_at={attempt_started:?} elapsed={attempt_elapsed:?} found_marker={found} same_project={} generation={:?} fields={}",
                        facts.same_project, facts.generation, facts.fields
                    ));
                    if found {
                        later_found = true;
                        break;
                    }
                }
                Err(error) => {
                    let error_line = format!(
                        "later_probe={later_attempts} started_at={attempt_started:?} elapsed={attempt_elapsed:?} error={error}"
                    );
                    raw_errors.push(error_line.clone());
                    later_observations.push(error_line);
                }
            }
            let left = MARKER_RETRY_WINDOW.saturating_sub(marker_source.elapsed());
            if left.is_zero() {
                break;
            }
            marker_source.sleep(Duration::from_millis(500).min(left));
        }
    }
    let marker_total_elapsed = marker_source.elapsed();
    let writes_after_all_probes = setup.client.periodic_write_count_since(change_mark);

    let snapshot_facts = replay_1135_snapshot_facts(
        pre_read_snapshot.as_ref(),
        expected_digest.as_deref(),
        poll_end_marker_bytes,
    );
    let snapshot_digest_matches = snapshot_digest == expected_digest;
    let all_entries = replay_1135_log_entries(&setup.client, change_mark);
    let warning_order = replay_1135_periodic_warnings(&all_entries);
    let all_events = replay_1135_periodic_events(&all_entries);
    let filtered_warnings = periodic_failure_lines(
        all_entries
            .iter()
            .map(|(_, line)| line.clone())
            .collect(),
    );
    let unexpected_warning = warning_order
        .iter()
        .find(|line| !is_by_design_refusal(line))
        .cloned();
    let generation_at_end = last_later_generation.or(first_generation);
    let writes_stable = writes_at_poll_end == snapshot_writes_before
        && snapshot_writes_before == snapshot_writes_after
        && snapshot_writes_after == writes_after_first_query
        && writes_after_first_query == writes_after_all_probes;
    let generation_comparable =
        generation_at_poll_end.is_some() && first_generation.is_some();
    let generation_stable =
        generation_at_poll_end == first_generation && first_generation == generation_at_end;
    let snapshot_same_as_first_read =
        writes_stable && generation_comparable && generation_stable;
    let snapshot_claim = if snapshot_same_as_first_read {
        "snapshot_sampled_before_first_read_same_writes_and_generation"
    } else {
        "snapshot_sample_not_claimed_same_as_first_read_writes_or_generation_changed_or_unknown"
    };

    let natural_evidence = format!(
        "poll_end change_to_poll_end={:?} poll_progress={} same_poll_error={:?} observed_marker={} poll_end_marker_bytes={} writes_at_poll_end={} generation_at_poll_end={:?} poll_timing={}; snapshot_sample_at poll_end+{snapshot_sample_poll_offset:?}..+{snapshot_sample_finished_poll_offset:?} before_first_query_at poll_end+{first_query_poll_offset:?}; snapshot_digest={snapshot_digest:?} expected_digest={expected_digest:?} snapshot_digest_matches={snapshot_digest_matches} snapshot_payload_present={snapshot_payload_present} snapshot_project_id={snapshot_project_id:?} snapshot_writes_before={snapshot_writes_before} snapshot_writes_after={snapshot_writes_after} writes_after_first_query={writes_after_first_query} writes_after_all_probes={writes_after_all_probes} generation_at_first_query={first_generation:?} generation_at_end={generation_at_end:?} writes_stable={writes_stable} generation_comparable={generation_comparable} generation_stable={generation_stable} snapshot_claim={snapshot_claim}; first_read_elapsed={first_read_elapsed:?} first_read_fields={first_read_fields:?} first_read_failure={first_read_failure:?}; later_attempts={later_attempts} later_found={later_found} marker_total_elapsed={marker_total_elapsed:?} later_observations={later_observations:?}; raw_errors={raw_errors:?}; snapshot={}; warning_order={warning_order:?} unexpected_warning={unexpected_warning:?} events={all_events:?}; timing={}",
        poll_ended_at.saturating_duration_since(change_at),
        poll.outcome.progress,
        poll.outcome.same_poll_error,
        poll_marker_observed,
        poll_end_marker_bytes,
        writes_at_poll_end,
        generation_at_poll_end,
        report.timing,
        snapshot_facts.summary,
        report.timing
    );
    eprintln!("replay1135 natural snapshot_parse: {}", snapshot_facts.summary);
    eprintln!(
        "replay1135 natural first_read fields={first_read_fields:?} error={:?} elapsed={first_read_elapsed:?}",
        first_read.as_ref().err()
    );
    eprintln!(
        "replay1135 natural later observations={later_observations:?} raw_errors={raw_errors:?} attempts={later_attempts} found={later_found} total_elapsed={marker_total_elapsed:?}"
    );
    eprintln!(
        "replay1135 natural ordered_warnings={warning_order:?} events={all_events:?}"
    );
    eprintln!("replay1135 natural evidence: {natural_evidence}");

    if let Err(message) = &report.verdict {
        panic!("replay1135 natural: poll verdict failed: {message}; evidence={natural_evidence}");
    }
    if let Some(failure) = &first_read_failure {
        panic!("replay1135 natural #1098: {failure}; evidence={natural_evidence}");
    }
    assert!(
        snapshot_digest_matches,
        "replay1135 natural: snapshot dismissal digest mismatch; snapshot_digest={snapshot_digest:?} expected_digest={expected_digest:?}; evidence={natural_evidence}"
    );
    assert!(
        snapshot_payload_present && snapshot_facts.payload_present,
        "replay1135 natural: persisted snapshot is missing the payload binding; evidence={natural_evidence}"
    );
    assert!(
        snapshot_facts.content_marker,
        "replay1135 natural: persisted snapshot content lacks marker bytes; evidence={natural_evidence}"
    );
    assert!(
        snapshot_facts.marker_symbol,
        "replay1135 natural: persisted snapshot has marker bytes but not a parsed marker symbol; evidence={natural_evidence}"
    );
    assert!(
        !poll.latencies.is_empty(),
        "replay1135 natural: no interactive read was issued during reconcile; evidence={natural_evidence}"
    );
    let max_latency = poll
        .latencies
        .iter()
        .copied()
        .max()
        .expect("replay1135 natural: non-empty latencies");
    assert!(
        max_latency <= READ_LATENCY_BOUND,
        "replay1135 natural: interactive read exceeded bound: max={max_latency:?} bound={READ_LATENCY_BOUND:?}; evidence={natural_evidence}"
    );
    assert!(
        unexpected_warning.is_none(),
        "replay1135 natural: unexpected periodic warning in exact order: {unexpected_warning:?}; evidence={natural_evidence}"
    );
    assert_eq!(
        warning_order, filtered_warnings,
        "replay1135 natural: warning order differs from raw live collector order; evidence={natural_evidence}"
    );
    setup.client.shutdown();
}

// ===== replay1135 v3 temporary overlay: unparsed persisted payload (strip before final suite) =====

#[cfg(debug_assertions)]
const REPLAY_1135_PARSE_EVENT: &str =
    "replay1135 parse budget forced to zero for changed payload";

#[cfg(debug_assertions)]
struct Replay1135FirstResponseFacts {
    summary: String,
    status_ok: bool,
    value_empty: bool,
    found_marker: bool,
    same_project: bool,
    generation: Option<u64>,
    index_files: Option<u64>,
    index_symbols: Option<u64>,
    unparsed_files: Option<u64>,
    withheld_files: Option<u64>,
    freshness_state: Option<String>,
}

#[cfg(debug_assertions)]
fn replay_1135_unparsed_response_facts(
    reply: &ScriptReply,
    baseline: &ProjectIdentity,
    label: &str,
) -> Replay1135FirstResponseFacts {
    let envelope = &reply.envelope;
    let status_ok = envelope["status"] == json!("ok");
    let value = envelope.get("value").cloned().unwrap_or(Value::Null);
    let value_empty = value.as_array().is_some_and(|rows| rows.is_empty());
    let found_marker = reply.text.contains(RECONCILE_MARKER);
    let identity = project_identity(envelope, label);
    let same_project = matches!(&identity, Ok(found) if found == baseline);
    let generation = replay_1135_project_generation(envelope);
    let project = replay_1135_project_evidence(envelope);
    let index_files = project.and_then(|project| project["index_files"].as_u64());
    let index_symbols = project.and_then(|project| project["index_symbols"].as_u64());
    let freshness_raw = project
        .map(|project| project["freshness"].to_string())
        .unwrap_or_else(|| "null".to_owned());
    let freshness_state = project
        .and_then(|project| project["freshness"]["state"].as_str())
        .map(str::to_owned);
    let freshness_reason = project
        .and_then(|project| project["freshness"]["reason"].as_str())
        .map(str::to_owned);
    let notice = envelope["notices"]
        .as_array()
        .and_then(|rows| rows.first());
    let unparsed_files = notice.and_then(|notice| notice["unparsed_files"].as_u64());
    let withheld_files = notice.and_then(|notice| notice["withheld_files"].as_u64());
    let omitted_rows = notice.and_then(|notice| notice["omitted_rows"].as_u64());
    let omitted_rows_inexact =
        notice.and_then(|notice| notice["omitted_rows_inexact"].as_bool());
    let notices = replay_1135_notice_fields(envelope);
    let project_fields = replay_1135_project_fields(envelope);
    let summary = format!(
        "status={} value={value} value_empty={value_empty} found_marker={found_marker} index_files={index_files:?} index_symbols={index_symbols:?} unparsed_files={unparsed_files:?} withheld_files={withheld_files:?} omitted_rows={omitted_rows:?} omitted_rows_inexact={omitted_rows_inexact:?} freshness_state={freshness_state:?} freshness_reason={freshness_reason:?} freshness_raw={freshness_raw} notices={notices} project_fields={project_fields} identity={identity:?} same_project={same_project} generation={generation:?} elapsed={:?}",
        envelope["status"], reply.elapsed
    );
    Replay1135FirstResponseFacts {
        summary,
        status_ok,
        value_empty,
        found_marker,
        same_project,
        generation,
        index_files,
        index_symbols,
        unparsed_files,
        withheld_files,
        freshness_state,
    }
}

#[cfg(debug_assertions)]
fn replay_1135_snapshot_parse_facts(
    snapshot: &symforge::live_index::persist::IndexSnapshot,
) -> String {
    let mut rows: Vec<String> = snapshot
        .files
        .iter()
        .map(|(path, file)| {
            let marker_bytes = file
                .content
                .windows(RECONCILE_MARKER.len())
                .any(|window| window == RECONCILE_MARKER.as_bytes());
            let marker_symbol = file
                .symbols
                .iter()
                .any(|symbol| symbol.name == RECONCILE_MARKER);
            format!(
                "{path}: language={:?} byte_len={} content_len={} content_hash={} symbols={} marker_bytes={} marker_symbol={} parse_status={:?} parse_diagnostic={:?}",
                file.language,
                file.byte_len,
                file.content.len(),
                file.content_hash,
                file.symbols.len(),
                marker_bytes,
                marker_symbol,
                file.parse_status,
                file.parse_diagnostic,
            )
        })
        .collect();
    rows.sort();
    rows.join(" | ")
}

#[cfg(debug_assertions)]
#[test]
fn replay_1135_unparsed_persisted_payload_vs_missing_write() {
    const MARKER_RETRY_WINDOW: Duration = Duration::from_secs(20);
    let _serial = serial_guard();
    let fixture = Fixture::new();
    let setup = replay_1135_setup(&fixture, "parse_zero_payload");
    assert!(
        setup.settled_line.contains(PERIODIC_WRITE_MARK),
        "replay1135 parse_zero: initial settlement was not a real periodic write: {}",
        setup.settled_line
    );
    assert!(
        fixture.snapshot_path().is_file(),
        "replay1135 parse_zero: initial settled snapshot file missing"
    );
    assert!(
        !snapshot_contains_marker(&fixture),
        "replay1135 parse_zero: initial snapshot already carries the marker"
    );
    let (change_mark, change_at, next_tick) = replay_1135_change_fixture(
        &setup.client,
        &fixture,
        setup.settled_at,
        setup.interval,
        Some(&setup.sentinel),
    );
    let sentinel_present = setup.sentinel.is_file();
    let poll = replay_1135_poll(
        &setup.client,
        &fixture,
        &setup.baseline,
        change_mark,
        next_tick,
    );
    let poll_ended_at = poll.ended_at;
    let writes_at_poll_end = setup.client.periodic_write_count_since(change_mark);
    let marker_at_poll_end = snapshot_contains_marker(&fixture);
    let generation_at_poll_end = replay_1135_generation_from_text(&poll.last_probe_text);

    let expected_digest = fixture
        .store_digest_after_change
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    let snapshot_sample_started = Instant::now();
    let snapshot_writes_before = setup.client.periodic_write_count_since(change_mark);
    let snapshot = symforge::live_index::persist::load_snapshot_for_root(&fixture.repo);
    let snapshot_sample_finished = Instant::now();
    let snapshot_writes_after = setup.client.periodic_write_count_since(change_mark);
    let snapshot_sample_poll_offset =
        snapshot_sample_started.saturating_duration_since(poll_ended_at);
    let snapshot_sample_finished_poll_offset =
        snapshot_sample_finished.saturating_duration_since(poll_ended_at);
    let disk_payload = std::fs::read(fixture.repo.join("src/payload.rs"))
        .map_err(|error| format!("reading changed payload from disk: {error}"));
    let disk_payload_len = disk_payload.as_ref().ok().map(|bytes| bytes.len());
    let disk_payload_hash = disk_payload
        .as_ref()
        .ok()
        .map(|bytes| symforge::hash::digest_hex(bytes.as_slice()));

    let query_started = Instant::now();
    let query_deadline = query_started + MARKER_RETRY_WINDOW;
    let mut marker_source = LiveMarkerSource {
        client: setup.client.as_ref(),
        started: query_started,
        deadline: query_deadline,
    };
    let remaining = MARKER_RETRY_WINDOW.saturating_sub(marker_source.elapsed());
    let first_read = if remaining.is_zero() {
        Err("marker window exhausted before the first live query".to_owned())
    } else {
        marker_source.read(READ_TIMEOUT.min(remaining))
    };
    let first_query_elapsed = marker_source.elapsed();
    let first_query_poll_offset = query_started.saturating_duration_since(poll_ended_at);
    let writes_after_first_query = setup.client.periodic_write_count_since(change_mark);
    let first_facts = first_read.as_ref().ok().map(|reply| {
        replay_1135_unparsed_response_facts(reply, &setup.baseline, "parse_zero first live query")
    });
    let first_read_failure = match &first_read {
        Err(error) => Some(format!("first live marker query error: {error}")),
        Ok(_) => match first_facts.as_ref() {
            None => Some("first live marker query produced no facts".to_owned()),
            Some(facts) => {
                if !facts.status_ok {
                    Some(format!(
                        "first live marker query status not ok: {}",
                        facts.summary
                    ))
                } else if !facts.same_project {
                    Some(format!(
                        "first live marker query project mismatch: {}",
                        facts.summary
                    ))
                } else if facts.generation.is_none() {
                    Some(format!(
                        "first live marker query missing project generation: {}",
                        facts.summary
                    ))
                } else {
                    None
                }
            }
        },
    };
    let first_response_summary = first_facts
        .as_ref()
        .map(|facts| facts.summary.clone())
        .unwrap_or_else(|| "missing".to_owned());
    let first_read_raw = match &first_read {
        Ok(reply) => format!("{:?}", reply.text),
        Err(_) => "none".to_owned(),
    };

    let report = replay_1135_finish(&setup.client, &setup, change_mark, change_at, &poll);
    let entries = replay_1135_log_entries(&setup.client, change_mark);
    let warning_order = replay_1135_periodic_warnings(&entries);
    let all_events = replay_1135_periodic_events(&entries);
    let filtered_warnings = periodic_failure_lines(
        entries
            .iter()
            .map(|(_, line)| line.clone())
            .collect(),
    );
    let unexpected_warning = warning_order
        .iter()
        .find(|line| !is_by_design_refusal(line))
        .cloned();
    let parse_event_indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, (_, line))| line.contains(REPLAY_1135_PARSE_EVENT))
        .map(|(index, _)| index)
        .collect();
    let write_indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, (_, line))| line.contains(PERIODIC_WRITE_MARK))
        .map(|(index, _)| index)
        .collect();
    let parse_event_count = parse_event_indices.len();
    let parse_before_write = parse_event_indices
        .iter()
        .any(|parse_index| write_indices.iter().any(|write_index| parse_index < write_index));

    let snapshot_file_facts = snapshot
        .as_ref()
        .map(replay_1135_snapshot_parse_facts)
        .unwrap_or_else(|| "snapshot=None".to_owned());
    let payload = snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.files.get("src/payload.rs"));
    let snapshot_digest = snapshot
        .as_ref()
        .map(|snapshot| snapshot.dismissal_store_digest.clone());
    let snapshot_digest_matches = expected_digest.as_deref().is_some_and(|expected| {
        snapshot_digest.as_deref() == Some(expected)
    });
    let snapshot_project_id = snapshot
        .as_ref()
        .map(|snapshot| snapshot.project_id.0.clone());
    let snapshot_project_matches =
        snapshot_project_id.as_deref() == Some(setup.baseline.project_id.as_str());
    let snapshot_file_count = snapshot
        .as_ref()
        .map(|snapshot| snapshot.files.len());
    let payload_present = payload.is_some();
    let payload_content_marker = payload.is_some_and(|payload| {
        payload
            .content
            .windows(RECONCILE_MARKER.len())
            .any(|window| window == RECONCILE_MARKER.as_bytes())
    });
    let payload_marker_symbol = payload.is_some_and(|payload| {
        payload
            .symbols
            .iter()
            .any(|symbol| symbol.name == RECONCILE_MARKER)
    });
    let payload_symbol_count = payload.map(|payload| payload.symbols.len());
    let payload_parse_error = payload.and_then(|payload| match &payload.parse_status {
        symforge::live_index::ParseStatus::Failed { error } => Some(error.clone()),
        _ => None,
    });
    let payload_parse_status = payload.map(|payload| format!("{:?}", payload.parse_status));
    let payload_parse_diagnostic =
        payload.map(|payload| format!("{:?}", payload.parse_diagnostic));
    let payload_digest = payload.map(|payload| payload.content_hash.clone());
    let payload_bytes_match_disk = match (payload, &disk_payload) {
        (Some(payload), Ok(disk)) => payload.content.as_slice() == disk.as_slice(),
        _ => false,
    };
    let payload_len_matches_disk = match (payload, &disk_payload) {
        (Some(payload), Ok(disk)) => {
            payload.byte_len == disk.len() as u64 && payload.content.len() == disk.len()
        }
        _ => false,
    };
    let payload_hash_matches_disk = match (payload, &disk_payload_hash) {
        (Some(payload), Some(hash)) => payload.content_hash == *hash,
        _ => false,
    };
    let other_files_all_parsed = snapshot.as_ref().is_some_and(|snapshot| {
        snapshot
            .files
            .iter()
            .filter(|(path, _)| path.as_str() != "src/payload.rs")
            .all(|(_, file)| {
                matches!(
                    &file.parse_status,
                    symforge::live_index::ParseStatus::Parsed
                )
            })
    });

    let first_generation = first_facts.as_ref().and_then(|facts| facts.generation);
    let writes_stable = writes_at_poll_end == snapshot_writes_before
        && snapshot_writes_before == snapshot_writes_after
        && snapshot_writes_after == writes_after_first_query;
    let generation_comparable = generation_at_poll_end.is_some() && first_generation.is_some();
    let generation_stable = generation_at_poll_end == first_generation;
    let snapshot_same_as_first_read =
        writes_stable && generation_comparable && generation_stable;
    let snapshot_claim = if snapshot_same_as_first_read {
        "snapshot_sampled_before_first_read_same_writes_and_generation"
    } else {
        "snapshot_sample_not_claimed_same_as_first_read_writes_or_generation_changed_or_unknown"
    };

    let evidence = format!(
        "poll_end change_to_poll_end={:?} poll_progress={} same_poll_error={:?} observed_write={} observed_marker={} poll_end_marker_bytes={marker_at_poll_end} writes_at_poll_end={writes_at_poll_end} generation_at_poll_end={generation_at_poll_end:?} poll_read_failures={:?} poll_timing={}; snapshot_sample_at poll_end+{snapshot_sample_poll_offset:?}..+{snapshot_sample_finished_poll_offset:?} writes_before_snapshot={snapshot_writes_before} writes_after_snapshot={snapshot_writes_after} first_query_at poll_end+{first_query_poll_offset:?} writes_after_first_query={writes_after_first_query} writes_stable={writes_stable} generation_comparable={generation_comparable} generation_stable={generation_stable} first_query_generation={first_generation:?} snapshot_claim={snapshot_claim}; sentinel_present={sentinel_present} expected_digest={expected_digest:?} snapshot_digest={snapshot_digest:?} snapshot_digest_matches={snapshot_digest_matches} snapshot_project_id={snapshot_project_id:?} snapshot_project_matches={snapshot_project_matches} snapshot_file_count={snapshot_file_count:?} snapshot_files=[{snapshot_file_facts}]; disk_payload_error={:?} disk_payload_len={disk_payload_len:?} disk_payload_hash={disk_payload_hash:?} payload_present={payload_present} payload_parse_status={payload_parse_status:?} payload_parse_error={payload_parse_error:?} payload_parse_diagnostic={payload_parse_diagnostic:?} payload_symbol_count={payload_symbol_count:?} payload_marker_symbol={payload_marker_symbol} payload_content_marker={payload_content_marker} payload_bytes_match_disk={payload_bytes_match_disk} payload_len_matches_disk={payload_len_matches_disk} payload_hash_matches_disk={payload_hash_matches_disk} payload_digest={payload_digest:?} other_files_all_parsed={other_files_all_parsed}; parse_event_count={parse_event_count} parse_event_indices={parse_event_indices:?} write_indices={write_indices:?} parse_before_write={parse_before_write}; first_query_elapsed={first_query_elapsed:?} first_read_failure={first_read_failure:?} first_response={first_response_summary} first_read_raw={first_read_raw}; warning_order={warning_order:?} filtered_warnings={filtered_warnings:?} unexpected_warning={unexpected_warning:?} events={all_events:?}; report_lines={:?}; timing={}",
        poll_ended_at.saturating_duration_since(change_at),
        poll.outcome.progress,
        poll.outcome.same_poll_error,
        poll.outcome.observed.write,
        poll.outcome.observed.marker,
        poll.read_failures,
        report.timing,
        disk_payload.as_ref().err(),
        &report.report_lines,
        report.timing
    );
    eprintln!(
        "replay1135 parse_zero poll_end change_to_poll_end={:?} progress={} same_poll_error={:?} writes_at_poll_end={writes_at_poll_end} marker_at_poll_end={marker_at_poll_end} generation_at_poll_end={generation_at_poll_end:?}",
        poll_ended_at.saturating_duration_since(change_at),
        poll.outcome.progress,
        poll.outcome.same_poll_error
    );
    for line in &report.report_lines {
        eprintln!("replay1135 parse_zero report: {line}");
    }
    eprintln!("replay1135 parse_zero timing: {}", report.timing);
    eprintln!("replay1135 parse_zero snapshot_files: {snapshot_file_facts}");
    eprintln!("replay1135 parse_zero first_response: {first_response_summary}");
    eprintln!("replay1135 parse_zero first_read_raw: {first_read_raw}");
    eprintln!(
        "replay1135 parse_zero ordered_warnings={warning_order:?} events={all_events:?}"
    );
    eprintln!("replay1135 parse_zero evidence: {evidence}");

    if let Err(message) = &report.verdict {
        panic!("replay1135 parse_zero: poll verdict failed: {message}; evidence={evidence}");
    }
    if let Some(failure) = &first_read_failure {
        panic!("replay1135 parse_zero: {failure}; evidence={evidence}");
    }
    let Some(snapshot) = snapshot.as_ref() else {
        panic!("replay1135 parse_zero: snapshot missing after a real reconciled write; evidence={evidence}");
    };
    assert!(
        snapshot_digest_matches,
        "replay1135 parse_zero: snapshot dismissal digest mismatch; expected_digest={expected_digest:?} snapshot_digest={snapshot_digest:?}; evidence={evidence}"
    );
    assert!(
        snapshot_project_matches,
        "replay1135 parse_zero: snapshot project id changed; snapshot_project_id={snapshot_project_id:?} baseline={:?}; evidence={evidence}",
        setup.baseline.project_id
    );
    assert!(
        payload_present && snapshot.files.contains_key("src/payload.rs"),
        "replay1135 parse_zero: persisted snapshot is missing src/payload.rs; files={:?}; evidence={evidence}",
        snapshot.files.keys().collect::<Vec<_>>()
    );
    assert!(
        disk_payload.is_ok(),
        "replay1135 parse_zero: changed payload on disk could not be read: {:?}; evidence={evidence}",
        disk_payload.as_ref().err()
    );
    assert!(
        payload_bytes_match_disk,
        "replay1135 parse_zero: saved payload bytes differ from disk; evidence={evidence}"
    );
    assert!(
        payload_len_matches_disk,
        "replay1135 parse_zero: saved payload byte_len/content length differs from disk; evidence={evidence}"
    );
    assert!(
        payload_hash_matches_disk,
        "replay1135 parse_zero: saved payload content_hash differs from disk digest; evidence={evidence}"
    );
    assert!(
        payload_content_marker,
        "replay1135 parse_zero: persisted payload content lacks the changed marker bytes; evidence={evidence}"
    );
    assert!(
        !payload_marker_symbol && payload_symbol_count == Some(0),
        "replay1135 parse_zero: cancelled payload must persist no marker symbol; marker_symbol={payload_marker_symbol} symbols={payload_symbol_count:?}; evidence={evidence}"
    );
    assert_eq!(
        payload_parse_error.as_deref(),
        Some("tree-sitter parse cancelled at the 0 ms deadline"),
        "replay1135 parse_zero: payload did not carry the real tree-sitter zero-budget cancellation; parse_status={payload_parse_status:?} parse_diagnostic={payload_parse_diagnostic:?}; evidence={evidence}"
    );
    assert!(
        other_files_all_parsed,
        "replay1135 parse_zero: an unaffected file did not parse normally; snapshot_files=[{snapshot_file_facts}]; evidence={evidence}"
    );
    assert!(
        snapshot_file_count == Some(3),
        "replay1135 parse_zero: expected three snapshot files including the unparsed payload; snapshot_file_count={snapshot_file_count:?} snapshot_files=[{snapshot_file_facts}]; evidence={evidence}"
    );
    assert!(
        payload_parse_diagnostic.as_deref() == Some("None"),
        "replay1135 parse_zero: cancellation should carry no fabricated syntax diagnostic; parse_diagnostic={payload_parse_diagnostic:?}; evidence={evidence}"
    );
    assert!(
        parse_event_count > 0,
        "replay1135 parse_zero: zero-budget override never fired in the child; events={all_events:?}; evidence={evidence}"
    );
    assert!(
        parse_before_write,
        "replay1135 parse_zero: zero-budget cancellation was not logged before the periodic write; parse_event_indices={parse_event_indices:?} write_indices={write_indices:?}; evidence={evidence}"
    );
    assert!(
        writes_at_poll_end > 0,
        "replay1135 parse_zero: no real post-change periodic write landed; evidence={evidence}"
    );
    assert!(
        marker_at_poll_end,
        "replay1135 parse_zero: no post-change marker bytes at poll end; evidence={evidence}"
    );
    let Some(facts) = first_facts.as_ref() else {
        panic!("replay1135 parse_zero: first live query produced no response facts; evidence={evidence}");
    };
    assert!(
        facts.status_ok,
        "replay1135 parse_zero: first live query status was not ok; first_response={first_response_summary}; evidence={evidence}"
    );
    assert!(
        facts.value_empty,
        "replay1135 parse_zero: first live query value was not the expected empty array; first_response={first_response_summary}; evidence={evidence}"
    );
    assert_eq!(
        facts.index_files,
        Some(3),
        "replay1135 parse_zero: first live query index_files mismatch; first_response={first_response_summary}; evidence={evidence}"
    );
    assert_eq!(
        facts.index_symbols,
        Some(1),
        "replay1135 parse_zero: first live query index_symbols mismatch; first_response={first_response_summary}; evidence={evidence}"
    );
    assert_eq!(
        facts.unparsed_files,
        Some(1),
        "replay1135 parse_zero: first live query must report one unparsed file; first_response={first_response_summary}; evidence={evidence}"
    );
    assert_eq!(
        facts.withheld_files,
        Some(0),
        "replay1135 parse_zero: first live query must report zero withheld files; first_response={first_response_summary}; evidence={evidence}"
    );
    assert_eq!(
        facts.freshness_state.as_deref(),
        Some("snapshot_only"),
        "replay1135 parse_zero: first live query freshness mismatch; first_response={first_response_summary}; evidence={evidence}"
    );
    assert!(
        facts.same_project,
        "replay1135 parse_zero: first live query project identity mismatch; first_response={first_response_summary}; evidence={evidence}"
    );
    assert!(
        !facts.found_marker,
        "replay1135 parse_zero: first live query unexpectedly found the cancelled marker symbol; first_response={first_response_summary}; evidence={evidence}"
    );
    assert!(
        unexpected_warning.is_none(),
        "replay1135 parse_zero: unexpected periodic warning in exact order: {unexpected_warning:?}; evidence={evidence}"
    );
    assert_eq!(
        warning_order, filtered_warnings,
        "replay1135 parse_zero: warning order differs from raw live collector order; evidence={evidence}"
    );
    setup.client.shutdown();
}

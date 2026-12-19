//! #1026: standalone Code Mode bounds the wait for an on-demand secondary
//! checkout open, reports truthful pending/canceled/failure/empty outcomes,
//! keeps HOME usable, refuses mutations while an open is pending, reuses the
//! single in-flight open on retry, and exits cleanly.
//!
//! The deterministic slow opener is `SYMFORGE_TEST_CHECKOUT_OPEN_DELAY_MS`
//! (debug builds only). Each scenario drives the real standalone MCP stdio
//! binary with a private `SYMFORGE_HOME` and disposable generated Git
//! repositories. The secondary fixture is deliberately large enough that the
//! unfixed baseline blocks its synchronous open past the short script budget
//! even though it ignores the test hook.

#![cfg(feature = "server")]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ExitStatus, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

const HOME_MARKER_FN: &str = "home_marker_1026";
const HOME_MARKER_VALUE: &str = "home_only_1026";
const HOME_MARKER_SOURCE: &str =
    "pub fn home_marker_1026() -> &'static str {\n    \"home_only_1026\"\n}";
const SECONDARY_NAME: &str = "secondary_checkout_1026";
const ANCHOR_FILE_TEXT: &str = "pub fn secondary_anchor_1026(value: u32) -> u32 {\n    value + 1026\n}\n\npub fn secondary_caller_1026() -> u32 {\n    secondary_anchor_1026(7) + 1\n}\n";
const EMPTY_SYMBOL: &str = "definitely_missing_symbol_1026";
const BULK_FILES: usize = 1200;
const BULK_FUNCTIONS_PER_FILE: usize = 40;
const TEST_DELAY_MS: u64 = 1200;
const SHUTDOWN_DELAY_MS: u64 = 5000;
const SHORT_TIMEOUT_MS: u64 = 100;
// 30 s is the contract maximum script feed budget; a successful retry joins
// the single in-flight checkout open and may need the full budget on a loaded
// CI worker (the 1200-file fixture is deliberately large in debug builds).
const LONG_TIMEOUT_MS: u64 = 30_000;
const LONG_CLIENT_WAIT: Duration = Duration::from_secs(45);
const PROMPT_BOUND: Duration = Duration::from_millis(800);
const SHUTDOWN_BOUND: Duration = Duration::from_secs(3);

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

fn init_git_commit(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "fixture@example.invalid"]);
    git(root, &["config", "user.name", "SymForge Fixture"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    git(root, &["config", "core.autocrlf", "false"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "fixture baseline"]);
}

fn write_file(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture directory");
    }
    std::fs::write(path, contents).expect("write fixture file");
}

fn normalized(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

struct Fixture {
    _base: TempDir,
    home: PathBuf,
    secondary: PathBuf,
    not_repo_file: PathBuf,
}

impl Fixture {
    fn reset_state(&self) {
        for root in [&self.home, &self.secondary] {
            let state = root.join(".symforge");
            if state.is_dir() {
                std::fs::remove_dir_all(&state).expect("remove fixture .symforge");
            } else if state.exists() {
                std::fs::remove_file(&state).expect("remove fixture .symforge file");
            }
        }
        write_file(
            self.not_repo_file.parent().expect("not_a_repo parent"),
            &self
                .not_repo_file
                .file_name()
                .expect("not_a_repo file name")
                .to_string_lossy(),
            "pub fn not_a_repo_1026() {}\n",
        );
    }

    fn anchor_path(&self) -> PathBuf {
        self.secondary.join("src/anchor.rs")
    }

    fn normalized_secondary(&self) -> String {
        normalized(&self.secondary)
    }

    fn home_snapshot(&self) -> PathBuf {
        self.home.join(".symforge/index.bin")
    }
}

fn shared_fixture() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let base = TempDir::new().expect("fixture base");
        let base_root = dunce::canonicalize(base.path()).expect("canonical fixture base");
        let home = base_root.join("home_repo");
        let secondary = base_root.join(SECONDARY_NAME);

        write_file(
            &home,
            "src/home_marker.rs",
            &format!("{HOME_MARKER_SOURCE}\n"),
        );
        write_file(&home, ".gitignore", "target/\n");
        init_git_commit(&home);

        write_file(&secondary, "src/anchor.rs", ANCHOR_FILE_TEXT);
        write_file(&secondary, ".gitignore", "target/\n");
        for index in 0..BULK_FILES {
            let mut text = String::new();
            for offset in 0..BULK_FUNCTIONS_PER_FILE {
                let number = index * BULK_FUNCTIONS_PER_FILE + offset;
                text.push_str(&format!(
                    "pub fn bulk_fn_{number:05}() -> u32 {{\n    {}\n}}\n\n",
                    number % 97
                ));
            }
            write_file(&secondary, &format!("src/bulk_{index:04}.rs"), &text);
        }
        init_git_commit(&secondary);

        let not_repo_root = base_root.join("not_a_repo");
        let not_repo_file = not_repo_root.join("src/sample.rs");
        write_file(
            &not_repo_root,
            "src/sample.rs",
            "pub fn not_a_repo_1026() {}\n",
        );

        Fixture {
            _base: base,
            home,
            secondary,
            not_repo_file,
        }
    })
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).expect("encode JSON string")
}

fn file_content_script(path: &Path) -> String {
    let path = json_string(&path.to_string_lossy());
    format!("result = file_content(path={path})\n{{\"result\": result}}")
}

fn get_symbol_script(path: &Path, name: &str) -> String {
    let path = json_string(&path.to_string_lossy());
    let name = json_string(name);
    format!("result = get_symbol(path={path}, name={name})\n{{\"result\": result}}")
}

fn home_script() -> String {
    get_symbol_script(Path::new("src/home_marker.rs"), HOME_MARKER_FN)
}

fn checkpoint_script() -> String {
    "checkpoint = checkpoint_now(verify_after_write=True)\n{\"checkpoint\": checkpoint}".to_owned()
}

fn mcp_result_text(result: &Value) -> Result<&str, String> {
    result["content"]
        .as_array()
        .and_then(|blocks| blocks.first())
        .and_then(|block| block["text"].as_str())
        .ok_or_else(|| format!("MCP tool result has no text content: {result}"))
}

fn parse_code_json(result: &Value) -> Result<Value, String> {
    let text = mcp_result_text(result)?;
    serde_json::from_str(text)
        .map_err(|error| format!("expected code_execute JSON envelope ({error}): {text}"))
}

fn read_snapshot(path: &Path) -> Option<Vec<u8>> {
    if path.exists() {
        Some(std::fs::read(path).expect("read HOME snapshot"))
    } else {
        None
    }
}

struct Standalone {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_rx: std::sync::mpsc::Receiver<String>,
    stdout_thread: Option<std::thread::JoinHandle<()>>,
    logs: Arc<Mutex<Vec<String>>>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
    next_id: u64,
    sent_at: HashMap<u64, Instant>,
    inbox: HashMap<u64, (Value, Instant)>,
    finished: bool,
    _control_home: TempDir,
}

impl Standalone {
    fn start(
        fx: &Fixture,
        output: &str,
        delay_ms: Option<u64>,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let control_home = TempDir::new().expect("private SYMFORGE_HOME");
        let mut command = symforge::process_util::hidden_command(env!("CARGO_BIN_EXE_symforge"));
        command
            .current_dir(&fx.home)
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .env("SYMFORGE_NO_DAEMON", "1")
            .env("SYMFORGE_DAEMON_AUTOSPAWN", "off")
            .env("SYMFORGE_RECONCILE_INTERVAL", "0")
            .env("SYMFORGE_CHECKPOINT_INTERVAL_SECS", "0")
            .env("SYMFORGE_HOME", control_home.path())
            .env("SYMFORGE_SURFACE", "code")
            .env("SYMFORGE_CODE_OUTPUT", output)
            .env("SYMFORGE_WORKSPACE_ROOT", &fx.home)
            .env_remove("SYMFORGE_TOOLS")
            .env_remove("SYMFORGE_TEST_CHECKOUT_OPEN_DELAY_MS");
        if let Some(ms) = delay_ms {
            command.env("SYMFORGE_TEST_CHECKOUT_OPEN_DELAY_MS", ms.to_string());
        }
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

        let (stdout_tx, stdout_rx) = channel::<String>();
        let stdout_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut bytes = Vec::new();
            loop {
                bytes.clear();
                match reader.read_until(b'\n', &mut bytes) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&bytes).trim_end().to_owned();
                        if stdout_tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let logs = Arc::new(Mutex::new(Vec::new()));
        let logs_reader = Arc::clone(&logs);
        let stderr_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut bytes = Vec::new();
            loop {
                bytes.clear();
                match reader.read_until(b'\n', &mut bytes) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&bytes).trim_end().to_owned();
                        logs_reader.lock().unwrap().push(line);
                    }
                    Err(_) => break,
                }
            }
        });

        let mut server = Self {
            child,
            stdin: Some(stdin),
            stdout_rx,
            stdout_thread: Some(stdout_thread),
            logs,
            stderr_thread: Some(stderr_thread),
            next_id: 1,
            sent_at: HashMap::new(),
            inbox: HashMap::new(),
            finished: false,
            _control_home: control_home,
        };
        server.handshake();
        server.wait_home_ready();
        server
    }

    fn write_message(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("child stdin still open");
        serde_json::to_writer(&mut *stdin, &message).expect("write JSON-RPC message");
        stdin.write_all(b"\n").expect("write newline");
        stdin.flush().expect("flush stdin");
    }

    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let now = Instant::now();
        self.sent_at.insert(id, now);
        self.write_message(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        id
    }

    fn send_tool(&mut self, name: &str, arguments: Value) -> u64 {
        self.send_request("tools/call", json!({"name": name, "arguments": arguments}))
    }

    fn send_script(&mut self, code: &str, timeout_ms: Option<u64>) -> u64 {
        let mut arguments = json!({"code": code});
        if let Some(ms) = timeout_ms {
            arguments["timeout_ms"] = json!(ms);
        }
        self.send_tool("code_execute", arguments)
    }

    fn send_cancelled(&mut self, request_id: u64, reason: &str) {
        self.write_message(json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": request_id, "reason": reason},
        }));
    }

    fn sent_at(&self, id: u64) -> Instant {
        *self
            .sent_at
            .get(&id)
            .unwrap_or_else(|| panic!("missing send timestamp for request {id}"))
    }

    fn wait_for_id(&mut self, id: u64, timeout: Duration) -> Result<(Value, Instant), String> {
        if let Some((message, at)) = self.inbox.remove(&id) {
            return Ok((message, at));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "timed out waiting for response id {id}; stderr tail:\n{}",
                    self.log_tail(40)
                ));
            }
            let line = match self.stdout_rx.recv_timeout(remaining) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "stdout closed while waiting for response id {id}; stderr tail:\n{}",
                        self.log_tail(40)
                    ));
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let message: Value = serde_json::from_str(line.trim())
                .map_err(|error| format!("invalid JSON-RPC line {line:?}: {error}"))?;
            if let Some(response_id) = message.get("id").and_then(Value::as_u64) {
                let now = Instant::now();
                if response_id == id {
                    return Ok((message, now));
                }
                self.inbox.insert(response_id, (message, now));
            }
        }
    }

    fn tool_reply_from_id(
        &mut self,
        id: u64,
        timeout: Duration,
    ) -> Result<(Value, Instant), String> {
        let (message, at) = self.wait_for_id(id, timeout)?;
        if let Some(error) = message.get("error") {
            return Err(format!("JSON-RPC error for request {id}: {error}"));
        }
        let tool = message
            .get("result")
            .cloned()
            .ok_or_else(|| format!("response {id} has no tool result: {message}"))?;
        Ok((tool, at))
    }

    fn request_expect(&mut self, method: &str, params: Value, label: &str) -> Value {
        let id = self.send_request(method, params);
        match self.wait_for_id(id, Duration::from_secs(30)) {
            Ok((message, _)) => message,
            Err(error) => panic!("{label} failed: {error}"),
        }
    }

    fn handshake(&mut self) {
        let response = self.request_expect(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "codemode-checkout-open-wait", "version": "0.1.0"},
            }),
            "initialize",
        );
        assert!(
            response.get("error").is_none(),
            "initialize failed: {response}"
        );
        self.write_message(json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {},
        }));
    }

    fn wait_home_ready(&mut self) {
        let code = home_script();
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let id = self.send_script(&code, None);
            let result = match self.tool_reply_from_id(id, Duration::from_secs(30)) {
                Ok((tool, _)) => tool,
                Err(error) => panic!("HOME readiness request failed: {error}"),
            };
            if result["isError"] != json!(true)
                && let Ok(text) = mcp_result_text(&result)
                && text.contains(HOME_MARKER_VALUE)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "HOME index never became ready; last reply: {result}; stderr tail:\n{}",
                self.log_tail(30)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn script_json_from_id(&mut self, id: u64, timeout: Duration) -> Result<JsonReply, String> {
        let sent = self.sent_at(id);
        let (tool, at) = self.tool_reply_from_id(id, timeout)?;
        let envelope = parse_code_json(&tool)?;
        Ok(JsonReply {
            tool,
            envelope,
            elapsed: at.saturating_duration_since(sent),
        })
    }

    fn script_json(
        &mut self,
        code: &str,
        timeout_ms: Option<u64>,
        wait: Duration,
    ) -> Result<JsonReply, String> {
        let id = self.send_script(code, timeout_ms);
        self.script_json_from_id(id, wait)
    }

    fn script_lean_from_id(&mut self, id: u64, timeout: Duration) -> Result<LeanReply, String> {
        let sent = self.sent_at(id);
        let (tool, at) = self.tool_reply_from_id(id, timeout)?;
        let text = mcp_result_text(&tool)?.to_owned();
        Ok(LeanReply {
            tool,
            text,
            elapsed: at.saturating_duration_since(sent),
        })
    }

    fn script_lean(
        &mut self,
        code: &str,
        timeout_ms: Option<u64>,
        wait: Duration,
    ) -> Result<LeanReply, String> {
        let id = self.send_script(code, timeout_ms);
        self.script_lean_from_id(id, wait)
    }

    fn log_tail(&self, count: usize) -> String {
        let logs = self.logs.lock().unwrap();
        let start = logs.len().saturating_sub(count);
        logs[start..].join("\n")
    }

    fn log_mark(&self) -> usize {
        self.logs.lock().unwrap().len()
    }

    fn settle_logs(&self) {
        let mut last = usize::MAX;
        let mut stable = 0;
        for _ in 0..80 {
            let count = self.logs.lock().unwrap().len();
            if count == last {
                stable += 1;
                if stable >= 3 {
                    return;
                }
            } else {
                last = count;
                stable = 0;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    fn lines_since(&self, mark: usize) -> Vec<String> {
        let logs = self.logs.lock().unwrap();
        logs.iter().skip(mark).cloned().collect()
    }

    fn secondary_loads_since(&self, mark: usize) -> usize {
        self.lines_since(mark)
            .iter()
            .filter(|line| {
                line.contains("LiveIndex::load starting at") && line.contains(SECONDARY_NAME)
            })
            .count()
    }

    fn secondary_logs_since(&self, mark: usize) -> String {
        self.lines_since(mark)
            .into_iter()
            .filter(|line| {
                line.contains(SECONDARY_NAME)
                    || line.contains("checkout open")
                    || line.contains("LiveIndex::load starting at")
                    || line.contains("warm restore")
            })
            .take(30)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn wait_for_log_since(
        &self,
        mark: usize,
        needle: &str,
        timeout: Duration,
    ) -> Result<(String, Duration), String> {
        let started = Instant::now();
        loop {
            {
                let logs = self.logs.lock().unwrap();
                if let Some(line) = logs.iter().skip(mark).find(|line| line.contains(needle)) {
                    return Ok((line.clone(), started.elapsed()));
                }
            }
            if started.elapsed() >= timeout {
                return Err(format!(
                    "timed out after {timeout:?} waiting for stderr log containing {needle:?}; logs:\n{}",
                    self.secondary_logs_since(mark)
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn inbox_has(&self, id: u64) -> bool {
        self.inbox.contains_key(&id)
    }

    fn shutdown(mut self) -> ExitStatus {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            match self.child.try_wait().expect("poll child") {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    panic!(
                        "standalone server did not exit after stdin EOF; stderr tail:\n{}",
                        self.log_tail(30)
                    );
                }
                None => std::thread::sleep(Duration::from_millis(25)),
            }
        };
        self.finished = true;
        if let Some(thread) = self.stdout_thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.stderr_thread.take() {
            let _ = thread.join();
        }
        status
    }
}

impl Drop for Standalone {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct JsonReply {
    tool: Value,
    envelope: Value,
    elapsed: Duration,
}

struct LeanReply {
    tool: Value,
    text: String,
    elapsed: Duration,
}

#[derive(Clone, Debug)]
struct PendingIdentity {
    project_id: String,
    project_name: String,
    canonical_root: String,
}

fn is_project_id(id: &str) -> bool {
    id.strip_prefix("project-v1-")
        .is_some_and(|rest| rest.len() == 64 && rest.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn receipt_project<'a>(envelope: &'a Value, label: &str) -> Result<&'a Value, String> {
    let receipts = envelope["receipts"]
        .as_array()
        .ok_or_else(|| format!("{label}: envelope has no receipts array: {envelope}"))?;
    let mut found = None;
    for receipt in receipts {
        if receipt["source"] == json!("project")
            && let Some(project) = receipt.get("project")
            && project.is_object()
        {
            found = Some(project);
        }
    }
    found.ok_or_else(|| format!("{label}: no project receipt in {envelope}"))
}

fn notes_joined(envelope: &Value) -> String {
    envelope["notes"]
        .as_array()
        .map(|notes| {
            notes
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn check_pending_identity(
    project: &Value,
    fx: &Fixture,
    label: &str,
) -> Result<PendingIdentity, String> {
    let project_id = project["project_id"]
        .as_str()
        .ok_or_else(|| format!("{label}: pending receipt missing project_id: {project}"))?
        .to_owned();
    if !is_project_id(&project_id) {
        return Err(format!("{label}: invalid pending project_id {project_id}"));
    }
    let project_name = project["project_name"]
        .as_str()
        .ok_or_else(|| format!("{label}: pending receipt missing project_name: {project}"))?
        .to_owned();
    if project_name != SECONDARY_NAME {
        return Err(format!(
            "{label}: pending receipt project_name {project_name:?} != {SECONDARY_NAME:?}"
        ));
    }
    let canonical_root = project["canonical_root"]
        .as_str()
        .ok_or_else(|| format!("{label}: pending receipt missing canonical_root: {project}"))?
        .to_owned();
    if canonical_root != fx.normalized_secondary() {
        return Err(format!(
            "{label}: pending receipt root {canonical_root:?} != expected {:?}",
            fx.normalized_secondary()
        ));
    }
    if project["index_state"] != json!("Loading") || project["trust"] != json!("Loading") {
        return Err(format!(
            "{label}: pending receipt must report Loading state/trust: {project}"
        ));
    }
    if project["load_source"] != json!("pending") {
        return Err(format!(
            "{label}: pending receipt load_source must be pending: {project}"
        ));
    }
    if project["generation"] != json!(0)
        || project["index_files"] != json!(0)
        || project["index_symbols"] != json!(0)
    {
        return Err(format!(
            "{label}: pending receipt must not claim indexed generations/files/symbols: {project}"
        ));
    }
    let freshness = &project["freshness"];
    if freshness["state"] != json!("unconfirmed") || freshness["scope"] != json!("publication") {
        return Err(format!(
            "{label}: pending receipt freshness must be unconfirmed/publication: {project}"
        ));
    }
    let reason = freshness["reason"].as_str().unwrap_or_default();
    let name_marker = format!("project_name={SECONDARY_NAME}");
    let id_marker = format!("project_id={project_id}");
    for marker in [
        "checkout_open_pending",
        name_marker.as_str(),
        id_marker.as_str(),
        "opening_continues=true",
        "retry_joins_existing=true",
    ] {
        if !reason.contains(marker) {
            return Err(format!(
                "{label}: pending freshness.reason missing {marker:?}: {freshness}"
            ));
        }
    }
    Ok(PendingIdentity {
        project_id,
        project_name,
        canonical_root,
    })
}

fn check_pending_message(
    message: &str,
    project_id: &str,
    fx: &Fixture,
    label: &str,
) -> Result<(), String> {
    for marker in [
        SECONDARY_NAME.to_owned(),
        project_id.to_owned(),
        fx.normalized_secondary(),
        "Opening continues in the background".to_owned(),
        "retry the same read to join the existing in-flight open without starting a duplicate load"
            .to_owned(),
        "Mutations are refused until the open finishes".to_owned(),
    ] {
        if !message.contains(&marker) {
            return Err(format!(
                "{label}: pending message missing {marker:?}: {message:?}"
            ));
        }
    }
    Ok(())
}

fn assert_pending_json(
    reply: &JsonReply,
    fx: &Fixture,
    label: &str,
) -> Result<PendingIdentity, String> {
    if reply.tool["isError"] != json!(true) {
        return Err(format!(
            "{label}: pending code_execute must be isError=true, got {}",
            reply.tool
        ));
    }
    let envelope = &reply.envelope;
    if envelope["status"] != json!("error") {
        return Err(format!(
            "{label}: pending envelope status must be error: {envelope}"
        ));
    }
    let result = &envelope["value"]["result"];
    if result["error"] != json!("checkout_open_pending") {
        return Err(format!(
            "{label}: script result error kind must be checkout_open_pending: {envelope}"
        ));
    }
    let message = result["message"]
        .as_str()
        .ok_or_else(|| format!("{label}: pending result has no message: {envelope}"))?;
    let project = receipt_project(envelope, label)?;
    let identity = check_pending_identity(project, fx, label)?;
    check_pending_message(message, &identity.project_id, fx, label)?;
    let notes = notes_joined(envelope);
    if !notes.contains("checkout_open_pending") || !notes.contains(SECONDARY_NAME) {
        return Err(format!(
            "{label}: pending notes missing kind/project: {envelope}"
        ));
    }
    Ok(identity)
}

fn assert_pending_lean(
    reply: &LeanReply,
    fx: &Fixture,
    label: &str,
) -> Result<PendingIdentity, String> {
    if reply.tool["isError"] != json!(true) {
        return Err(format!(
            "{label}: lean pending code_execute must be isError=true, got {}",
            reply.tool
        ));
    }
    let text = &reply.text;
    for marker in [
        "checkout_open_pending",
        SECONDARY_NAME,
        &fx.normalized_secondary(),
        "Opening continues in the background",
        "retry the same read to join the existing in-flight open without starting a duplicate load",
        "Mutations are refused until the open finishes",
        "opening_continues=true",
        "retry_joins_existing=true",
    ] {
        if !text.contains(marker) {
            return Err(format!(
                "{label}: lean pending text missing {marker:?}: {text}"
            ));
        }
    }
    if text.contains("pub fn secondary_anchor_1026") {
        return Err(format!(
            "{label}: lean pending response leaked source bytes: {text}"
        ));
    }
    let project_id_marker = "project_id=";
    let project_id = text
        .find(project_id_marker)
        .and_then(|start| {
            text[start + project_id_marker.len()..]
                .split_whitespace()
                .next()
        })
        .ok_or_else(|| format!("{label}: lean pending text missing project_id=...: {text}"))?
        .to_owned();
    if !is_project_id(&project_id) {
        return Err(format!(
            "{label}: lean pending project_id invalid: {project_id:?}"
        ));
    }
    let root_marker = "canonical_root=";
    if let Some(start) = text.find(root_marker) {
        let rest = &text[start + root_marker.len()..];
        if !rest.contains(SECONDARY_NAME) {
            return Err(format!(
                "{label}: lean pending receipt missing root: {text}"
            ));
        }
    }
    Ok(PendingIdentity {
        project_id,
        project_name: SECONDARY_NAME.to_owned(),
        canonical_root: fx.normalized_secondary(),
    })
}

fn assert_retry_json(
    reply: &JsonReply,
    fx: &Fixture,
    label: &str,
) -> Result<PendingIdentity, String> {
    if reply.tool["isError"] == json!(true) {
        return Err(format!(
            "{label}: retry code_execute must not be isError=true: {}",
            reply.tool
        ));
    }
    let envelope = &reply.envelope;
    if envelope["status"] != json!("ok") {
        return Err(format!(
            "{label}: retry envelope status must be ok: {envelope}"
        ));
    }
    let result = &envelope["value"]["result"];
    let content = result["content"]
        .as_str()
        .ok_or_else(|| format!("{label}: retry missing file_content.content: {envelope}"))?;
    let disk = std::fs::read_to_string(fx.anchor_path()).expect("read anchor file from disk");
    if content.trim_end() != disk.trim_end() {
        return Err(format!(
            "{label}: retry content does not match disk; got {content:?}, disk {disk:?}"
        ));
    }
    if result["path"] != json!("src/anchor.rs") {
        return Err(format!("{label}: retry path mismatch: {result}"));
    }
    let project = receipt_project(envelope, label)?;
    let identity = check_ready_identity(project, fx, label)?;
    if envelope["notes"].as_array().is_some_and(|notes| {
        notes.iter().any(|note| {
            note.as_str()
                .is_some_and(|text| text.contains("checkout_open_pending"))
        })
    }) {
        return Err(format!(
            "{label}: successful retry still carries pending note: {envelope}"
        ));
    }
    Ok(identity)
}

fn assert_retry_lean(reply: &LeanReply, fx: &Fixture, label: &str) -> Result<(), String> {
    if reply.tool["isError"] == json!(true) {
        return Err(format!(
            "{label}: lean retry must not be isError=true: {}",
            reply.tool
        ));
    }
    let text = &reply.text;
    let normalized_root = fx.normalized_secondary();
    for marker in [
        "secondary_anchor_1026",
        "secondary_caller_1026",
        "src/anchor.rs",
        SECONDARY_NAME,
        normalized_root.as_str(),
        "Source receipts",
    ] {
        if !text.contains(marker) {
            return Err(format!(
                "{label}: lean retry text missing {marker:?}: {text}"
            ));
        }
    }
    if text.contains("checkout_open_pending") {
        return Err(format!(
            "{label}: lean retry text still mentions checkout_open_pending: {text}"
        ));
    }
    Ok(())
}

fn check_ready_identity(
    project: &Value,
    fx: &Fixture,
    label: &str,
) -> Result<PendingIdentity, String> {
    let project_id = project["project_id"]
        .as_str()
        .ok_or_else(|| format!("{label}: ready receipt missing project_id: {project}"))?
        .to_owned();
    if !is_project_id(&project_id) {
        return Err(format!("{label}: invalid ready project_id {project_id}"));
    }
    let project_name = project["project_name"]
        .as_str()
        .ok_or_else(|| format!("{label}: ready receipt missing project_name: {project}"))?
        .to_owned();
    if project_name != SECONDARY_NAME {
        return Err(format!(
            "{label}: ready project_name {project_name:?} != {SECONDARY_NAME:?}"
        ));
    }
    let canonical_root = project["canonical_root"]
        .as_str()
        .ok_or_else(|| format!("{label}: ready receipt missing canonical_root: {project}"))?
        .to_owned();
    if canonical_root != fx.normalized_secondary() {
        return Err(format!(
            "{label}: ready root {canonical_root:?} != expected {:?}",
            fx.normalized_secondary()
        ));
    }
    if project["index_state"] != json!("Ready") || project["trust"] != json!("Ready") {
        return Err(format!(
            "{label}: ready receipt must report Ready state/trust: {project}"
        ));
    }
    if project["load_source"] != json!("fresh_load") {
        return Err(format!(
            "{label}: expected fresh_load receipt, got {project}"
        ));
    }
    if project["index_files"].as_u64().unwrap_or(0) <= BULK_FILES as u64 {
        return Err(format!(
            "{label}: ready receipt did not report a full indexed checkout: {project}"
        ));
    }
    let freshness_state = project["freshness"]["state"].as_str();
    if !matches!(freshness_state, Some("current" | "snapshot_only")) {
        return Err(format!(
            "{label}: ready receipt freshness should be current or snapshot_only: {project}"
        ));
    }
    Ok(PendingIdentity {
        project_id,
        project_name,
        canonical_root,
    })
}

fn assert_home_json(reply: &JsonReply, label: &str) -> Result<(), String> {
    if reply.tool["isError"] == json!(true) || reply.envelope["status"] != json!("ok") {
        return Err(format!("{label}: HOME script failed: {}", reply.tool));
    }
    let rows = reply.envelope["value"]["result"]
        .as_array()
        .ok_or_else(|| format!("{label}: HOME result is not rows: {}", reply.envelope))?;
    let source = rows
        .first()
        .and_then(|row| row["source"].as_str())
        .unwrap_or_default();
    if source != HOME_MARKER_SOURCE {
        return Err(format!(
            "{label}: HOME source mismatch, got {source:?} in {}",
            reply.envelope
        ));
    }
    Ok(())
}

fn assert_home_lean(reply: &LeanReply, label: &str) -> Result<(), String> {
    if reply.tool["isError"] == json!(true)
        || !reply.text.contains("home_marker_1026")
        || !reply.text.contains(HOME_MARKER_VALUE)
    {
        return Err(format!("{label}: lean HOME read failed: {}", reply.text));
    }
    Ok(())
}

fn assert_mutation_refused_json(reply: &JsonReply, label: &str) -> Result<(), String> {
    if reply.tool["isError"] != json!(true) {
        return Err(format!(
            "{label}: mutation while open pending must be isError=true: {}",
            reply.tool
        ));
    }
    let envelope = &reply.envelope;
    if envelope["status"] != json!("error") {
        return Err(format!(
            "{label}: mutation refusal status must be error: {envelope}"
        ));
    }
    let checkpoint = &envelope["value"]["checkpoint"];
    if checkpoint["error"] != json!("checkout_open_pending") {
        return Err(format!(
            "{label}: mutation refusal kind must be checkout_open_pending: {envelope}"
        ));
    }
    let notes = notes_joined(envelope);
    if !notes.contains("checkout_open_pending") || !notes.contains("mutations are refused") {
        return Err(format!(
            "{label}: mutation refusal notes missing pending/refusal text: {envelope}"
        ));
    }
    Ok(())
}

fn assert_mutation_success_json(reply: &JsonReply, label: &str) -> Result<(), String> {
    if reply.tool["isError"] == json!(true) {
        return Err(format!(
            "{label}: checkpoint_now after open complete must succeed: {}",
            reply.tool
        ));
    }
    if reply.envelope["status"] != json!("ok") {
        return Err(format!(
            "{label}: checkpoint_now envelope not ok: {}",
            reply.envelope
        ));
    }
    let checkpoint = &reply.envelope["value"]["checkpoint"];
    if checkpoint.is_null() || checkpoint["error"] == json!("checkout_open_pending") {
        return Err(format!(
            "{label}: checkpoint_now returned error/empty result: {}",
            reply.envelope
        ));
    }
    Ok(())
}

fn assert_failure_json(reply: &JsonReply, label: &str) -> Result<(), String> {
    if reply.tool["isError"] != json!(true) {
        return Err(format!(
            "{label}: non-Git read must be isError=true: {}",
            reply.tool
        ));
    }
    let envelope = &reply.envelope;
    if envelope["status"] != json!("error") {
        return Err(format!("{label}: failure status must be error: {envelope}"));
    }
    let result = &envelope["value"]["result"];
    if result["error"] != json!("project_routing") {
        return Err(format!(
            "{label}: non-Git failure must be project_routing, not pending/empty: {envelope}"
        ));
    }
    let message = result["message"].as_str().unwrap_or_default();
    if !message.contains("ordinary Git checkout") {
        return Err(format!(
            "{label}: failure message must explain non-Git path: {message:?}"
        ));
    }
    let notes = notes_joined(envelope);
    if !notes.contains("project_routing") || notes.contains("checkout_open_pending") {
        return Err(format!("{label}: failure notes wrong: {envelope}"));
    }
    if envelope["receipts"].as_array().is_some_and(|receipts| {
        receipts
            .iter()
            .any(|receipt| receipt["project"]["project_name"] == json!(SECONDARY_NAME))
    }) {
        return Err(format!(
            "{label}: non-Git failure must not bind secondary project: {envelope}"
        ));
    }
    Ok(())
}

fn assert_failure_lean(reply: &LeanReply, label: &str) -> Result<(), String> {
    if reply.tool["isError"] != json!(true) {
        return Err(format!(
            "{label}: lean non-Git read must be isError=true: {}",
            reply.tool
        ));
    }
    for marker in ["project_routing", "ordinary Git checkout"] {
        if !reply.text.contains(marker) {
            return Err(format!(
                "{label}: lean failure missing {marker:?}: {}",
                reply.text
            ));
        }
    }
    if reply.text.contains("checkout_open_pending") {
        return Err(format!(
            "{label}: lean failure mislabeled as pending: {}",
            reply.text
        ));
    }
    Ok(())
}

fn assert_empty_json(reply: &JsonReply, fx: &Fixture, label: &str) -> Result<(), String> {
    if reply.tool["isError"] == json!(true) {
        return Err(format!(
            "{label}: genuine empty answer must not be isError=true: {}",
            reply.tool
        ));
    }
    let envelope = &reply.envelope;
    if envelope["status"] != json!("ok") {
        return Err(format!(
            "{label}: empty answer status must be ok: {envelope}"
        ));
    }
    let rows = envelope["value"]["result"]
        .as_array()
        .ok_or_else(|| format!("{label}: expected get_symbol rows: {envelope}"))?;
    let first = rows
        .first()
        .ok_or_else(|| format!("{label}: expected one not_found row: {envelope}"))?;
    if first["refusal"] != json!("not_found")
        || first["name"] != json!(EMPTY_SYMBOL)
        || !first["source"].is_null()
    {
        return Err(format!(
            "{label}: expected not_found row with no source: {first}"
        ));
    }
    let project = receipt_project(envelope, label)?;
    let identity = check_ready_identity(project, fx, label)?;
    if !is_project_id(&identity.project_id) {
        return Err(format!(
            "{label}: empty receipt has invalid project identity"
        ));
    }
    if notes_joined(envelope).contains("checkout_open_pending") {
        return Err(format!(
            "{label}: empty answer mislabeled pending: {envelope}"
        ));
    }
    Ok(())
}

fn assert_empty_lean(reply: &LeanReply, fx: &Fixture, label: &str) -> Result<(), String> {
    if reply.tool["isError"] == json!(true) {
        return Err(format!(
            "{label}: lean empty answer must not be isError=true: {}",
            reply.tool
        ));
    }
    let normalized_root = fx.normalized_secondary();
    for marker in [
        "not_found",
        EMPTY_SYMBOL,
        "Source receipts",
        SECONDARY_NAME,
        normalized_root.as_str(),
    ] {
        if !reply.text.contains(marker) {
            return Err(format!(
                "{label}: lean empty answer missing {marker:?}: {}",
                reply.text
            ));
        }
    }
    if reply.text.contains("checkout_open_pending") {
        return Err(format!(
            "{label}: lean empty answer mislabeled pending: {}",
            reply.text
        ));
    }
    Ok(())
}

#[test]
fn pending_short_budget_wait_is_prompt_and_truthful_in_json_and_lean() {
    let _serial = serial_guard();
    let fx = shared_fixture();
    let mut failures = Vec::new();
    for mode in ["json", "lean"] {
        fx.reset_state();
        let mut server = Standalone::start(fx, mode, Some(TEST_DELAY_MS), &[]);
        let mark = server.log_mark();
        let code = file_content_script(&fx.anchor_path());
        let mut pending_identity: Option<PendingIdentity> = None;

        if mode == "json" {
            let pending_id = server.send_script(&code, Some(SHORT_TIMEOUT_MS));
            let home_id = server.send_script(&home_script(), None);
            let status_id = server.send_tool("status", json!({}));
            let status_sent = server.sent_at(status_id);
            let pending = server.script_json_from_id(pending_id, Duration::from_secs(15));
            let home = server.script_json_from_id(home_id, Duration::from_secs(15));
            let status = server.tool_reply_from_id(status_id, Duration::from_secs(15));

            match pending {
                Ok(reply) => {
                    if reply.elapsed > PROMPT_BOUND {
                        failures.push(format!(
                            "json pending returned after {:?} (bound {PROMPT_BOUND:?})",
                            reply.elapsed
                        ));
                    }
                    match assert_pending_json(&reply, fx, "json pending") {
                        Ok(identity) => pending_identity = Some(identity),
                        Err(error) => failures.push(error),
                    }
                }
                Err(error) => failures.push(format!("json pending request failed: {error}")),
            }
            match home {
                Ok(reply) => {
                    if reply.elapsed > PROMPT_BOUND {
                        failures.push(format!(
                            "json HOME while pending took {:?} (bound {PROMPT_BOUND:?})",
                            reply.elapsed
                        ));
                    }
                    if let Err(error) = assert_home_json(&reply, "json HOME while pending") {
                        failures.push(error);
                    }
                }
                Err(error) => failures.push(format!("json HOME request failed: {error}")),
            }
            match status {
                Ok((tool, at)) => {
                    let elapsed = at.saturating_duration_since(status_sent);
                    if elapsed > PROMPT_BOUND {
                        failures.push(format!(
                            "status while pending took {:?} (bound {PROMPT_BOUND:?})",
                            elapsed
                        ));
                    }
                    if tool["isError"] == json!(true) {
                        failures.push(format!("status returned isError=true: {tool}"));
                    } else {
                        let text = mcp_result_text(&tool).unwrap_or_default();
                        if !text.contains("home_repo") && !text.contains("home_marker_1026") {
                            failures.push(format!("status did not identify HOME: {text}"));
                        }
                        if !text.contains("Ready") && !text.contains("index_ready") {
                            failures.push(format!("status did not report HOME ready: {text}"));
                        }
                    }
                }
                Err(error) => failures.push(format!("status request failed: {error}")),
            }
        } else {
            let pending_id = server.send_script(&code, Some(SHORT_TIMEOUT_MS));
            let home_id = server.send_script(&home_script(), None);
            let pending = server.script_lean_from_id(pending_id, Duration::from_secs(15));
            let home = server.script_lean_from_id(home_id, Duration::from_secs(15));
            match pending {
                Ok(reply) => {
                    if reply.elapsed > PROMPT_BOUND {
                        failures.push(format!(
                            "lean pending returned after {:?} (bound {PROMPT_BOUND:?})",
                            reply.elapsed
                        ));
                    }
                    match assert_pending_lean(&reply, fx, "lean pending") {
                        Ok(identity) => pending_identity = Some(identity),
                        Err(error) => failures.push(error),
                    }
                }
                Err(error) => failures.push(format!("lean pending request failed: {error}")),
            }
            match home {
                Ok(reply) => {
                    if reply.elapsed > PROMPT_BOUND {
                        failures.push(format!(
                            "lean HOME while pending took {:?} (bound {PROMPT_BOUND:?})",
                            reply.elapsed
                        ));
                    }
                    if let Err(error) = assert_home_lean(&reply, "lean HOME while pending") {
                        failures.push(error);
                    }
                }
                Err(error) => failures.push(format!("lean HOME request failed: {error}")),
            }
        }

        if mode == "json" {
            match server.script_json(&code, Some(LONG_TIMEOUT_MS), LONG_CLIENT_WAIT) {
                Ok(reply) => match assert_retry_json(&reply, fx, "json retry") {
                    Ok(identity) => {
                        if let Some(pending) = &pending_identity
                            && (identity.project_id != pending.project_id
                                || identity.project_name != pending.project_name
                                || identity.canonical_root != pending.canonical_root)
                        {
                            failures.push(format!(
                                "json retry identity {identity:?} differs from pending {pending:?}"
                            ));
                        }
                    }
                    Err(error) => failures.push(error),
                },
                Err(error) => failures.push(format!("json retry failed: {error}")),
            }
        } else {
            match server.script_lean(&code, Some(LONG_TIMEOUT_MS), LONG_CLIENT_WAIT) {
                Ok(reply) => {
                    if let Err(error) = assert_retry_lean(&reply, fx, "lean retry") {
                        failures.push(error);
                    }
                }
                Err(error) => failures.push(format!("lean retry failed: {error}")),
            }
        }

        server.settle_logs();
        let loads = server.secondary_loads_since(mark);
        if loads != 1 {
            failures.push(format!(
                "{mode}: pending+retry must cause exactly one secondary load, got {loads}; logs:\n{}",
                server.secondary_logs_since(mark)
            ));
        }
        let status = server.shutdown();
        if !status.success() {
            failures.push(format!("{mode}: server did not exit cleanly: {status}"));
        }
    }
    assert!(
        failures.is_empty(),
        "#1026 pending wait failures:\n{}",
        failures.join("\n---\n")
    );
}

#[test]
fn concurrent_waiters_share_one_pending_open_and_retries_join_same_flight() {
    let _serial = serial_guard();
    let fx = shared_fixture();
    fx.reset_state();
    let mut server = Standalone::start(fx, "json", Some(TEST_DELAY_MS), &[]);
    let mark = server.log_mark();
    let code = file_content_script(&fx.anchor_path());
    let mut failures = Vec::new();
    let mut pending_identities = Vec::new();

    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(server.send_script(&code, Some(120)));
    }
    for (index, id) in ids.into_iter().enumerate() {
        match server.script_json_from_id(id, Duration::from_secs(15)) {
            Ok(reply) => {
                if reply.elapsed > PROMPT_BOUND {
                    failures.push(format!(
                        "concurrent waiter {index} returned after {:?} (bound {PROMPT_BOUND:?})",
                        reply.elapsed
                    ));
                }
                match assert_pending_json(&reply, fx, &format!("concurrent waiter {index}")) {
                    Ok(identity) => pending_identities.push(identity),
                    Err(error) => failures.push(error),
                }
            }
            Err(error) => failures.push(format!("concurrent waiter {index} failed: {error}")),
        }
    }
    let reference = pending_identities.first().cloned();
    if let Some(reference) = &reference {
        for (index, identity) in pending_identities.iter().enumerate().skip(1) {
            if identity.project_id != reference.project_id
                || identity.canonical_root != reference.canonical_root
            {
                failures.push(format!(
                    "concurrent waiter {index} reported a different project: {identity:?} vs {reference:?}"
                ));
            }
        }
    }

    let retry_a = server.send_script(&code, Some(LONG_TIMEOUT_MS));
    let retry_b = server.send_script(&code, Some(LONG_TIMEOUT_MS));
    for (label, id) in [("retry a", retry_a), ("retry b", retry_b)] {
        match server.script_json_from_id(id, LONG_CLIENT_WAIT) {
            Ok(reply) => match assert_retry_json(&reply, fx, label) {
                Ok(identity) => {
                    if let Some(reference) = &reference
                        && identity.project_id != reference.project_id
                    {
                        failures.push(format!(
                            "{label}: project {} differs from pending {}",
                            identity.project_id, reference.project_id
                        ));
                    }
                }
                Err(error) => failures.push(error),
            },
            Err(error) => failures.push(format!("{label} failed: {error}")),
        }
    }

    server.settle_logs();
    let loads = server.secondary_loads_since(mark);
    if loads != 1 {
        failures.push(format!(
            "4 concurrent waiters + 2 retries must cause exactly one secondary load, got {loads}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }
    let status = server.shutdown();
    if !status.success() {
        failures.push(format!("server did not exit cleanly: {status}"));
    }
    assert!(
        failures.is_empty(),
        "#1026 concurrent waiter failures:\n{}",
        failures.join("\n---\n")
    );
}

#[test]
fn cancellation_wakes_wait_promptly_and_background_open_is_reused() {
    let _serial = serial_guard();
    let fx = shared_fixture();
    fx.reset_state();
    let mut server = Standalone::start(
        fx,
        "json",
        Some(TEST_DELAY_MS),
        &[(
            "SYMFORGE_TOOLS",
            "code_execute,get_symbol,get_file_content,checkpoint_now",
        )],
    );
    let mark = server.log_mark();
    let code = file_content_script(&fx.anchor_path());
    let snapshot = fx.home_snapshot();
    let snapshot_before = read_snapshot(&snapshot);
    let mut failures = Vec::new();

    let pending_id = server.send_script(&code, Some(LONG_TIMEOUT_MS));
    match server.wait_for_log_since(mark, "SYMFORGE_TEST_CHECKOUT_OPEN_DELAY_MS", PROMPT_BOUND) {
        Ok(_) => {}
        Err(error) => failures.push(format!(
            "cancellation precondition: slow-opener hook did not start: {error}"
        )),
    }
    server.send_cancelled(
        pending_id,
        "test cancellation while checkout open is pending",
    );
    let cancel_sent = Instant::now();
    match server.wait_for_log_since(mark, "checkout open wait cancelled", PROMPT_BOUND) {
        Ok((line, _)) => {
            let elapsed = cancel_sent.elapsed();
            if elapsed > PROMPT_BOUND {
                failures.push(format!(
                    "cancellation wake logged after {:?} (bound {PROMPT_BOUND:?})",
                    elapsed
                ));
            }
            if !line.contains("returning cancelled disposition while opening continues") {
                failures.push(format!(
                    "cancellation log did not state opening continues: {line}"
                ));
            }
        }
        Err(error) => failures.push(format!(
            "cancellation did not wake the wait promptly: {error}"
        )),
    }

    match server.script_json(&home_script(), None, Duration::from_secs(15)) {
        Ok(reply) => {
            if reply.elapsed > PROMPT_BOUND {
                failures.push(format!(
                    "HOME after cancellation took {:?} (bound {PROMPT_BOUND:?})",
                    reply.elapsed
                ));
            }
            if let Err(error) = assert_home_json(&reply, "HOME after cancellation") {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("HOME after cancellation failed: {error}")),
    }

    match server.script_json(&checkpoint_script(), Some(1000), Duration::from_secs(15)) {
        Ok(reply) => {
            if reply.elapsed > PROMPT_BOUND {
                failures.push(format!(
                    "mutation refusal after cancellation took {:?} (bound {PROMPT_BOUND:?})",
                    reply.elapsed
                ));
            }
            if let Err(error) = assert_mutation_refused_json(&reply, "mutation after cancellation")
            {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("mutation refusal request failed: {error}")),
    }
    if read_snapshot(&snapshot) != snapshot_before {
        failures.push(
            "cancellation test: mutation wrote HOME snapshot while open was pending".to_owned(),
        );
    }

    match server.script_json(&code, Some(LONG_TIMEOUT_MS), LONG_CLIENT_WAIT) {
        Ok(reply) => {
            if let Err(error) = assert_retry_json(&reply, fx, "retry after cancellation") {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("retry after cancellation failed: {error}")),
    }

    server.settle_logs();
    let loads = server.secondary_loads_since(mark);
    if loads != 1 {
        failures.push(format!(
            "cancel + retry must reuse one background secondary load, got {loads}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }
    let cancelled_reply_visible = server.inbox_has(pending_id);
    let status = server.shutdown();
    if !status.success() {
        failures.push(format!("server did not exit cleanly: {status}"));
    }
    assert!(
        failures.is_empty(),
        "#1026 cancellation failures (raw client saw canceled-id reply: {cancelled_reply_visible}):\n{}",
        failures.join("\n---\n")
    );
}

#[test]
fn pending_open_refuses_mutations_and_does_not_write_duplicate_state() {
    let _serial = serial_guard();
    let fx = shared_fixture();
    fx.reset_state();
    let mut server = Standalone::start(
        fx,
        "json",
        Some(TEST_DELAY_MS),
        &[(
            "SYMFORGE_TOOLS",
            "code_execute,get_symbol,get_file_content,checkpoint_now",
        )],
    );
    let mark = server.log_mark();
    let code = file_content_script(&fx.anchor_path());
    let snapshot = fx.home_snapshot();
    let snapshot_before = read_snapshot(&snapshot);
    let mut failures = Vec::new();

    match server.script_json(&code, Some(SHORT_TIMEOUT_MS), Duration::from_secs(15)) {
        Ok(reply) => {
            if reply.elapsed > PROMPT_BOUND {
                failures.push(format!(
                    "mutation test pending returned after {:?} (bound {PROMPT_BOUND:?})",
                    reply.elapsed
                ));
            }
            if let Err(error) = assert_pending_json(&reply, fx, "mutation test pending") {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("mutation test pending failed: {error}")),
    }
    if read_snapshot(&snapshot) != snapshot_before {
        failures.push("pending read wrote HOME snapshot before any mutation".to_owned());
    }

    for attempt in 0..2 {
        match server.script_json(&checkpoint_script(), Some(1000), Duration::from_secs(15)) {
            Ok(reply) => {
                if reply.elapsed > PROMPT_BOUND {
                    failures.push(format!(
                        "pending mutation attempt {attempt} returned after {:?} (bound {PROMPT_BOUND:?})",
                        reply.elapsed
                    ));
                }
                if let Err(error) = assert_mutation_refused_json(
                    &reply,
                    &format!("pending mutation attempt {attempt}"),
                ) {
                    failures.push(error);
                }
            }
            Err(error) => failures.push(format!(
                "pending mutation attempt {attempt} failed: {error}"
            )),
        }
        if read_snapshot(&snapshot) != snapshot_before {
            failures.push(format!(
                "pending mutation attempt {attempt} wrote HOME snapshot while open was pending"
            ));
        }
    }

    match server.script_json(&code, Some(LONG_TIMEOUT_MS), LONG_CLIENT_WAIT) {
        Ok(reply) => {
            if let Err(error) = assert_retry_json(&reply, fx, "mutation test retry") {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("mutation test retry failed: {error}")),
    }
    if read_snapshot(&snapshot) != snapshot_before {
        failures.push("read retry wrote HOME snapshot".to_owned());
    }
    server.settle_logs();
    let loads = server.secondary_loads_since(mark);
    if loads != 1 {
        failures.push(format!(
            "pending mutation test must reuse one secondary load, got {loads}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }

    match server.script_json(
        &checkpoint_script(),
        Some(LONG_TIMEOUT_MS),
        LONG_CLIENT_WAIT,
    ) {
        Ok(reply) => {
            if let Err(error) =
                assert_mutation_success_json(&reply, "checkpoint after open complete")
            {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("checkpoint after open complete failed: {error}")),
    }
    match read_snapshot(&snapshot) {
        Some(bytes) if !bytes.is_empty() => {}
        Some(_) => {
            failures.push("checkpoint after open complete wrote an empty snapshot".to_owned())
        }
        None => {
            failures.push("checkpoint after open complete did not write HOME snapshot".to_owned())
        }
    }
    if let Ok(entries) = std::fs::read_dir(fx.home.join(".symforge")) {
        let mut bin_files = 0usize;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".bin") {
                bin_files += 1;
            }
            if name.contains(".tmp") {
                failures.push(format!(
                    "leftover temporary state file after checkpoint: {name}"
                ));
            }
        }
        if bin_files > 1 {
            failures.push(format!(
                "duplicate snapshot files after checkpoint: {bin_files}"
            ));
        }
    }

    let status = server.shutdown();
    if !status.success() {
        failures.push(format!("server did not exit cleanly: {status}"));
    }
    assert!(
        failures.is_empty(),
        "#1026 mutation refusal failures:\n{}",
        failures.join("\n---\n")
    );
}

#[test]
fn failure_and_empty_answers_stay_distinct_from_pending_in_lean_and_json() {
    let _serial = serial_guard();
    let fx = shared_fixture();
    let mut failures = Vec::new();
    for mode in ["json", "lean"] {
        fx.reset_state();
        let mut server = Standalone::start(fx, mode, Some(0), &[]);
        let failure_code = file_content_script(&fx.not_repo_file);
        let empty_code = get_symbol_script(&fx.anchor_path(), EMPTY_SYMBOL);

        if mode == "json" {
            match server.script_json(
                &failure_code,
                Some(SHORT_TIMEOUT_MS),
                Duration::from_secs(15),
            ) {
                Ok(reply) => {
                    if reply.elapsed > PROMPT_BOUND {
                        failures.push(format!(
                            "json non-Git failure returned after {:?}",
                            reply.elapsed
                        ));
                    }
                    if let Err(error) = assert_failure_json(&reply, "json non-Git failure") {
                        failures.push(error);
                    }
                }
                Err(error) => {
                    failures.push(format!("json non-Git failure request failed: {error}"))
                }
            }
            match server.script_json(&empty_code, Some(LONG_TIMEOUT_MS), LONG_CLIENT_WAIT) {
                Ok(reply) => {
                    if let Err(error) = assert_empty_json(&reply, fx, "json empty") {
                        failures.push(error);
                    }
                }
                Err(error) => failures.push(format!("json empty request failed: {error}")),
            }
            match server.script_json(&home_script(), None, Duration::from_secs(15)) {
                Ok(reply) => {
                    if let Err(error) = assert_home_json(&reply, "json HOME after failure/empty") {
                        failures.push(error);
                    }
                }
                Err(error) => {
                    failures.push(format!("json HOME after failure/empty failed: {error}"))
                }
            }
        } else {
            match server.script_lean(
                &failure_code,
                Some(SHORT_TIMEOUT_MS),
                Duration::from_secs(15),
            ) {
                Ok(reply) => {
                    if reply.elapsed > PROMPT_BOUND {
                        failures.push(format!(
                            "lean non-Git failure returned after {:?}",
                            reply.elapsed
                        ));
                    }
                    if let Err(error) = assert_failure_lean(&reply, "lean non-Git failure") {
                        failures.push(error);
                    }
                }
                Err(error) => {
                    failures.push(format!("lean non-Git failure request failed: {error}"))
                }
            }
            match server.script_lean(&empty_code, Some(LONG_TIMEOUT_MS), LONG_CLIENT_WAIT) {
                Ok(reply) => {
                    if let Err(error) = assert_empty_lean(&reply, fx, "lean empty") {
                        failures.push(error);
                    }
                }
                Err(error) => failures.push(format!("lean empty request failed: {error}")),
            }
            match server.script_lean(&home_script(), None, Duration::from_secs(15)) {
                Ok(reply) => {
                    if let Err(error) = assert_home_lean(&reply, "lean HOME after failure/empty") {
                        failures.push(error);
                    }
                }
                Err(error) => {
                    failures.push(format!("lean HOME after failure/empty failed: {error}"))
                }
            }
        }

        let status = server.shutdown();
        if !status.success() {
            failures.push(format!("{mode}: server did not exit cleanly: {status}"));
        }
    }
    assert!(
        failures.is_empty(),
        "#1026 failure/empty distinction failures:\n{}",
        failures.join("\n---\n")
    );
}

#[test]
fn shutdown_while_open_is_pending_exits_cleanly() {
    let _serial = serial_guard();
    let fx = shared_fixture();
    fx.reset_state();
    let mut server = Standalone::start(fx, "json", Some(SHUTDOWN_DELAY_MS), &[]);
    let code = file_content_script(&fx.anchor_path());
    let mut failures = Vec::new();

    match server.script_json(&code, Some(SHORT_TIMEOUT_MS), Duration::from_secs(15)) {
        Ok(reply) => {
            if reply.elapsed > PROMPT_BOUND {
                failures.push(format!(
                    "shutdown test pending returned after {:?} (bound {PROMPT_BOUND:?})",
                    reply.elapsed
                ));
            }
            if let Err(error) = assert_pending_json(&reply, fx, "shutdown test pending") {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("shutdown test pending failed: {error}")),
    }
    let shutdown_started = Instant::now();
    let status = server.shutdown();
    let shutdown_elapsed = shutdown_started.elapsed();
    if !status.success() {
        failures.push(format!(
            "server did not exit cleanly while open pending: {status}"
        ));
    }
    if shutdown_elapsed > SHUTDOWN_BOUND {
        failures.push(format!(
            "shutdown while {SHUTDOWN_DELAY_MS}ms open pending took {shutdown_elapsed:?} (bound {SHUTDOWN_BOUND:?})"
        ));
    }
    assert!(
        failures.is_empty(),
        "#1026 shutdown failures:\n{}",
        failures.join("\n---\n")
    );
}

//! #1025 / #1029: standalone Code Mode must reuse an opened secondary checkout
//! across independent `code_execute` scripts and coalesce simultaneous first
//! readers onto one open/restore.
//!
//! Every scenario drives the real standalone MCP stdio binary with
//! `SYMFORGE_NO_DAEMON=1`, `SYMFORGE_SURFACE=code`, `SYMFORGE_CODE_OUTPUT=json`
//! and a disposable private `SYMFORGE_HOME`. The open/restore counter is read
//! from the process's existing INFO tracing on stderr:
//! - fresh open: `LiveIndex::load starting at` naming the secondary checkout;
//! - snapshot restore: `warm restore: file map rebuilt`.
//!
//! Fixtures are small generated Git repositories; no shared state or live
//! daemon is touched.

#![cfg(feature = "server")]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Arc, Barrier, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use symforge::codemode::CodeReadOp;
use symforge::codemode::backend::{
    CodeReadBackend, LocalCodeBackend, SharedCheckoutCache, arm_hold_next_checkout_scan_for_test,
    panic_next_checkout_flight_leader_for_test,
};
use symforge::domain::{RootResolution, StatePlacement};
use symforge::live_index::{LiveIndex, SharedIndex, persist};
use tempfile::TempDir;

const HOME_MARKER_FN: &str = "home_marker_1025";
const HOME_MARKER_SOURCE: &str =
    "pub fn home_marker_1025() -> &'static str {\n    \"home_only_1025\"\n}";
const SECONDARY_ANCHOR_FN: &str = "secondary_anchor_1025";
const SECONDARY_ANCHOR_SOURCE: &str =
    "pub fn secondary_anchor_1025(value: u32) -> u32 {\n    value + 1025\n}";
const SECONDARY_CALLER_TEXT: &str = "    secondary_anchor_1025(7) + 1";
const SECONDARY_NAME: &str = "secondary_checkout_1025";
const LATE_ADDED_FN: &str = "late_added_after_scan_1025";
const LATE_ADDED_REL: &str = "src/late_added_after_scan_1025.rs";
const LATE_ADDED_SOURCE: &str = "pub fn late_added_after_scan_1025() -> u32 {\n    2025\n}";
const BULK_FILES: usize = 240;
const BULK_FUNCTIONS_PER_FILE: usize = 20;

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

fn state_placement(root: &Path) -> StatePlacement {
    let binding = match symforge::discovery::resolve_root_candidate(
        root,
        symforge::domain::RootCandidateSource::LaunchCwd,
        symforge::domain::RootRequestMode::Automatic,
    ) {
        RootResolution::Bound(binding) => binding,
        other => panic!("fixture root {} should bind: {other:?}", root.display()),
    };
    symforge::discovery::resolve_state_placement(&binding)
}

struct Fixture {
    _base: TempDir,
    home: PathBuf,
    secondary: PathBuf,
}

impl Fixture {
    fn new() -> Self {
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

        write_file(
            &secondary,
            "src/anchor.rs",
            "pub fn secondary_anchor_1025(value: u32) -> u32 {\n    value + 1025\n}\n\npub fn secondary_caller_1025() -> u32 {\n    secondary_anchor_1025(7) + 1\n}\n",
        );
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
            write_file(&secondary, &format!("src/bulk_{index:03}.rs"), &text);
        }
        init_git_commit(&secondary);

        Self {
            _base: base,
            home,
            secondary,
        }
    }

    fn clean_secondary_state(&self) {
        let state = self.secondary.join(".symforge");
        if state.exists() {
            std::fs::remove_dir_all(&state).expect("remove secondary .symforge");
        }
    }

    fn create_verified_snapshot(&self) -> Vec<u8> {
        self.clean_secondary_state();
        let placement = state_placement(&self.secondary);
        let index = LiveIndex::load(&self.secondary).expect("load secondary for snapshot");
        persist::checkpoint_shared_index(&index, &self.secondary, &placement)
            .expect("checkpoint secondary snapshot");
        drop(index);
        let snapshot = self.secondary.join(".symforge/index.bin");
        let bytes = std::fs::read(&snapshot).expect("read created snapshot");
        assert!(!bytes.is_empty(), "snapshot must not be empty");
        bytes
    }

    fn snapshot_bytes(&self) -> Vec<u8> {
        std::fs::read(self.secondary.join(".symforge/index.bin")).expect("read snapshot")
    }

    fn secondary_rel(&self, relative: &str) -> PathBuf {
        self.secondary.join(relative)
    }
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).expect("encode JSON string")
}

fn json_path(path: &Path) -> String {
    json_string(&path.to_string_lossy())
}

fn symbol_script_at(path: &Path, name: &str) -> String {
    let path = json_path(path);
    let name = json_string(name);
    format!("result = get_symbol(path={path}, name={name})\n{{\"result\": result}}")
}

fn anchor_script(fx: &Fixture) -> String {
    symbol_script_at(&fx.secondary_rel("src/anchor.rs"), SECONDARY_ANCHOR_FN)
}

fn reference_script(fx: &Fixture) -> String {
    let path = json_path(&fx.secondary_rel("src/anchor.rs"));
    let name = json_string(SECONDARY_ANCHOR_FN);
    format!("result = find_references(name={name}, path={path})\n{{\"result\": result}}")
}

fn four_read_script(fx: &Fixture) -> String {
    let path = json_path(&fx.secondary_rel("src/anchor.rs"));
    let name = json_string(SECONDARY_ANCHOR_FN);
    let read = format!("get_symbol(path={path}, name={name})[0][\"source\"]");
    format!("s0 = {read}\ns1 = {read}\ns2 = {read}\ns3 = {read}\n{{\"sources\": [s0, s1, s2, s3]}}")
}

fn home_script() -> String {
    let path = json_string("src/home_marker.rs");
    let name = json_string(HOME_MARKER_FN);
    format!("result = get_symbol(path={path}, name={name})\n{{\"result\": result}}")
}

fn set_future_mtime(path: &Path) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap_or_else(|error| panic!("open {} for mtime bump: {error}", path.display()));
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(2))
        .expect("set future mtime");
}

/// Overwrite a file in place with exact same byte length and restored mtime.
/// Used to prove cached-checkout revalidation does not rely on size/mtime alone.
fn rewrite_same_size_same_mtime(path: &Path, new_contents: &str) -> Result<(), String> {
    let before = std::fs::metadata(path)
        .map_err(|error| format!("metadata before same-size edit {}: {error}", path.display()))?;
    let original_mtime = before
        .modified()
        .map_err(|error| format!("mtime before same-size edit {}: {error}", path.display()))?;
    let original_len = before.len();
    if new_contents.len() as u64 != original_len {
        return Err(format!(
            "same-size edit precondition failed for {}: old={} new={}",
            path.display(),
            original_len,
            new_contents.len()
        ));
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|error| format!("open {} for same-size edit: {error}", path.display()))?;
    file.write_all(new_contents.as_bytes())
        .map_err(|error| format!("write {} for same-size edit: {error}", path.display()))?;
    file.flush()
        .map_err(|error| format!("flush {} for same-size edit: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("sync {} for same-size edit: {error}", path.display()))?;
    file.set_modified(original_mtime)
        .map_err(|error| format!("restore mtime on {}: {error}", path.display()))?;
    drop(file);

    let after = std::fs::metadata(path)
        .map_err(|error| format!("metadata after same-size edit {}: {error}", path.display()))?;
    let after_mtime = after
        .modified()
        .map_err(|error| format!("mtime after same-size edit {}: {error}", path.display()))?;
    if after.len() != original_len {
        return Err(format!(
            "same-size edit changed length on {}: {} -> {}",
            path.display(),
            original_len,
            after.len()
        ));
    }
    if after_mtime != original_mtime {
        return Err(format!(
            "same-size edit failed to restore exact mtime on {}: {original_mtime:?} -> {after_mtime:?}",
            path.display()
        ));
    }
    let disk = std::fs::read(path)
        .map_err(|error| format!("read back same-size edit {}: {error}", path.display()))?;
    if disk != new_contents.as_bytes() {
        return Err(format!(
            "same-size edit did not land the requested bytes on disk at {}",
            path.display()
        ));
    }
    Ok(())
}

fn symbol_result(envelope: &Value) -> Result<Option<String>, String> {
    if envelope["status"] != json!("ok") {
        return Err(format!("envelope not ok: {envelope}"));
    }
    let result = &envelope["value"]["result"];
    if let Some(rows) = result.as_array() {
        return Ok(rows
            .first()
            .and_then(|row| row["source"].as_str())
            .map(str::to_owned));
    }
    if let Some(kind) = result["error"].as_str() {
        return Err(format!(
            "{kind}: {}",
            result["message"].as_str().unwrap_or_default()
        ));
    }
    Err(format!("unexpected get_symbol result: {result}"))
}

fn mcp_result_text(result: &Value) -> &str {
    result["content"]
        .as_array()
        .and_then(|blocks| blocks.first())
        .and_then(|block| block["text"].as_str())
        .unwrap_or_else(|| panic!("MCP tool result has no text content: {result}"))
}

fn parse_code_json(result: &Value) -> Value {
    let text = mcp_result_text(result);
    serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("expected code_execute JSON envelope ({error}): {text}"))
}

struct Standalone {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_rx: std::sync::mpsc::Receiver<String>,
    stdout_thread: Option<std::thread::JoinHandle<()>>,
    logs: Arc<Mutex<Vec<String>>>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
    next_id: u64,
    finished: bool,
    _control_home: TempDir,
}

impl Standalone {
    fn start(fx: &Fixture) -> Self {
        Self::start_with_env(fx, &[])
    }

    fn start_with_env(fx: &Fixture, extra_env: &[(&str, &str)]) -> Self {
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
            .env("SYMFORGE_CODE_OUTPUT", "json")
            .env("SYMFORGE_WORKSPACE_ROOT", &fx.home);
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

        let (stdout_tx, stdout_rx) = std::sync::mpsc::channel::<String>();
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
        self.write_message(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        id
    }

    fn send_script(&mut self, code: &str) -> u64 {
        self.send_request(
            "tools/call",
            json!({"name": "code_execute", "arguments": {"code": code}}),
        )
    }

    fn recv_next(&mut self) -> (u64, Value, Instant) {
        loop {
            let line = self
                .stdout_rx
                .recv_timeout(Duration::from_secs(60))
                .unwrap_or_else(|error| {
                    panic!(
                        "timed out waiting for MCP response ({error}); stderr tail:\n{}",
                        self.log_tail(30)
                    )
                });
            if line.trim().is_empty() {
                continue;
            }
            let message: Value = serde_json::from_str(line.trim())
                .unwrap_or_else(|error| panic!("invalid JSON-RPC line {line:?}: {error}"));
            if let Some(id) = message.get("id").and_then(Value::as_u64) {
                return (id, message, Instant::now());
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params);
        loop {
            let (response_id, message, _) = self.recv_next();
            if response_id == id {
                return message;
            }
        }
    }

    fn handshake(&mut self) {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "codemode-checkout-reuse", "version": "0.1.0"},
            }),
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

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        assert!(
            response.get("error").is_none(),
            "MCP tool {name} returned JSON-RPC error: {}",
            response["error"]
        );
        response.get("result").expect("tool result").clone()
    }

    fn call_script(&mut self, code: &str) -> Value {
        let result = self.call_tool("code_execute", json!({"code": code}));
        assert_ne!(
            result["isError"],
            json!(true),
            "code_execute failed: {}",
            mcp_result_text(&result)
        );
        parse_code_json(&result)
    }

    fn call_script_any(&mut self, code: &str) -> Value {
        let result = self.call_tool("code_execute", json!({"code": code}));
        parse_code_json(&result)
    }

    fn call_tool_within(
        &mut self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.send_request("tools/call", json!({"name": name, "arguments": arguments}));
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "timed out after {timeout:?} waiting for {name} response id {id}; stderr tail:\n{}",
                    self.log_tail(20)
                ));
            }
            let line = match self.stdout_rx.recv_timeout(remaining) {
                Ok(line) => line,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "timed out after {timeout:?} waiting for {name} response id {id}; stderr tail:\n{}",
                        self.log_tail(20)
                    ));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "server closed stdout before {name} response id {id}; stderr tail:\n{}",
                        self.log_tail(20)
                    ));
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let message: Value = serde_json::from_str(line.trim())
                .unwrap_or_else(|error| panic!("invalid JSON-RPC line {line:?}: {error}"));
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = message.get("error") {
                    return Err(format!("MCP tool {name} returned JSON-RPC error: {error}"));
                }
                return Ok(message.get("result").expect("tool result").clone());
            }
        }
    }

    fn call_script_within(&mut self, code: &str, timeout: Duration) -> Result<Value, String> {
        let result = self.call_tool_within("code_execute", json!({"code": code}), timeout)?;
        Ok(parse_code_json(&result))
    }

    fn wait_home_ready(&mut self) {
        let script = home_script();
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let result = self.call_tool("code_execute", json!({"code": script}));
            if result["isError"] != json!(true)
                && let Ok(envelope) = serde_json::from_str::<Value>(mcp_result_text(&result))
            {
                let value = &envelope["value"]["result"];
                if value.as_array().is_some_and(|rows| {
                    rows.first()
                        .and_then(|row| row["source"].as_str())
                        .is_some_and(|source| source == HOME_MARKER_SOURCE)
                }) {
                    return;
                }
            }
            assert!(
                Instant::now() < deadline,
                "HOME index never became ready; last reply: {result}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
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
        for _ in 0..60 {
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

    fn warm_restores_since(&self, mark: usize) -> usize {
        self.lines_since(mark)
            .iter()
            .filter(|line| line.contains("warm restore: file map rebuilt"))
            .count()
    }

    fn secondary_logs_since(&self, mark: usize) -> String {
        self.lines_since(mark)
            .into_iter()
            .filter(|line| {
                line.contains(SECONDARY_NAME)
                    || line.contains("warm restore: file map rebuilt")
                    || line.contains("LiveIndex::load starting at")
            })
            .take(20)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn shutdown(mut self) -> std::process::ExitStatus {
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

fn assert_anchor_source(envelope: &Value, label: &str) -> Result<(), String> {
    if envelope["status"] != json!("ok") {
        return Err(format!("{label}: script envelope not ok: {envelope}"));
    }
    let result = &envelope["value"]["result"];
    let rows = result
        .as_array()
        .ok_or_else(|| format!("{label}: expected get_symbol rows, got {result} in {envelope}"))?;
    if rows.len() != 1 {
        return Err(format!(
            "{label}: expected one get_symbol row, got {envelope}"
        ));
    }
    let source = rows[0]["source"]
        .as_str()
        .ok_or_else(|| format!("{label}: get_symbol row has no source: {envelope}"))?;
    if source != SECONDARY_ANCHOR_SOURCE {
        return Err(format!(
            "{label}: expected exact anchor source {SECONDARY_ANCHOR_SOURCE:?}, got {source:?}"
        ));
    }
    Ok(())
}

fn assert_home_source(envelope: &Value, label: &str) -> Result<(), String> {
    if envelope["status"] != json!("ok") {
        return Err(format!("{label}: HOME script envelope not ok: {envelope}"));
    }
    let result = &envelope["value"]["result"];
    let rows = result.as_array().ok_or_else(|| {
        format!("{label}: expected HOME get_symbol rows, got {result} in {envelope}")
    })?;
    let source = rows
        .first()
        .and_then(|row| row["source"].as_str())
        .ok_or_else(|| format!("{label}: HOME get_symbol row has no source: {envelope}"))?;
    if source != HOME_MARKER_SOURCE {
        return Err(format!(
            "{label}: expected exact HOME source {HOME_MARKER_SOURCE:?}, got {source:?}"
        ));
    }
    Ok(())
}

fn assert_reference_hit(envelope: &Value, label: &str) -> Result<(), String> {
    if envelope["status"] != json!("ok") {
        return Err(format!("{label}: script envelope not ok: {envelope}"));
    }
    let result = &envelope["value"]["result"];
    let rows = result.as_array().ok_or_else(|| {
        format!("{label}: expected find_references rows, got {result} in {envelope}")
    })?;
    if rows.len() != 1 {
        return Err(format!(
            "{label}: expected exactly one reference hit, got {rows:?} in {envelope}"
        ));
    }
    let row = &rows[0];
    if row["path"] != json!("src/anchor.rs")
        || row["line"] != json!(6)
        || row["text"] != json!(SECONDARY_CALLER_TEXT)
        || row["enclosing_symbol"] != json!("secondary_caller_1025")
    {
        return Err(format!(
            "{label}: reference hit did not match disk row at src/anchor.rs:6: {row}"
        ));
    }
    Ok(())
}

fn script_envelope_from_result(result: &Value, label: &str) -> Result<Value, String> {
    if result.get("error").is_some() {
        return Err(format!("{label}: JSON-RPC error: {}", result["error"]));
    }
    let tool_result = result
        .get("result")
        .ok_or_else(|| format!("{label}: response has no result: {result}"))?;
    if tool_result["isError"] == json!(true) {
        return Err(format!(
            "{label}: code_execute isError=true: {}",
            mcp_result_text(tool_result)
        ));
    }
    serde_json::from_str::<Value>(mcp_result_text(tool_result)).map_err(|error| {
        format!(
            "{label}: invalid code JSON ({error}): {}",
            mcp_result_text(tool_result)
        )
    })
}

fn wait_for_edit_source(
    server: &mut Standalone,
    script: &str,
    old_source: &str,
    updated_marker: &str,
    label: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last: String;
    loop {
        let envelope = server.call_script_any(script);
        match symbol_result(&envelope) {
            Ok(Some(source)) => {
                if source == old_source {
                    return Err(format!("{label}: served stale old source after edit"));
                }
                if source.contains(updated_marker) {
                    return Ok(());
                }
                last = format!("unexpected source: {source:?}");
            }
            Ok(None) => last = "empty result".to_owned(),
            Err(error) => last = error,
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "{label}: edit not reflected within 10s; last={last}"
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_symbol_absent(
    server: &mut Standalone,
    path: &Path,
    name: &str,
    forbidden_source: &str,
    label: &str,
) -> Result<(), String> {
    let envelope = server.call_script_any(&symbol_script_at(path, name));
    match symbol_result(&envelope) {
        Ok(Some(source)) if source == forbidden_source => {
            Err(format!("{label}: stale old source still served"))
        }
        Ok(Some(source)) => Err(format!(
            "{label}: deleted/ignored file still yielded source: {source:?}"
        )),
        Ok(None) | Err(_) => Ok(()),
    }
}

fn assert_fresh_process_status(status: std::process::ExitStatus, label: &str) {
    assert!(
        status.success(),
        "{label}: standalone server did not exit cleanly: {status}"
    );
}

#[test]
fn sequential_scripts_and_four_read_script_share_one_fresh_checkout_open() {
    let _serial = serial_guard();
    let fx = Fixture::new();
    fx.clean_secondary_state();
    let mut server = Standalone::start(&fx);
    let mark = server.log_mark();
    let mut failures = Vec::new();

    // One-script four-read control on a fresh process: must be exactly one open.
    let four = server.call_script(&four_read_script(&fx));
    if four["status"] != json!("ok") {
        failures.push(format!("four-read script envelope not ok: {four}"));
    } else if let Some(sources) = four["value"]["sources"].as_array() {
        if sources.len() != 4
            || sources
                .iter()
                .any(|source| source.as_str() != Some(SECONDARY_ANCHOR_SOURCE))
        {
            failures.push(format!("four-read script returned wrong sources: {four}"));
        }
    } else {
        failures.push(format!("four-read script missing sources: {four}"));
    }
    server.settle_logs();
    let after_control = server.secondary_loads_since(mark);
    if after_control != 1 {
        failures.push(format!(
            "four identical reads in one fresh script must cause exactly one fresh secondary open, got {after_control}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }

    for index in 0..3 {
        let label = format!("sequential script {index}");
        let envelope = server.call_script(&anchor_script(&fx));
        if let Err(error) = assert_anchor_source(&envelope, &label) {
            failures.push(error);
        }
    }
    server.settle_logs();
    let after_three = server.secondary_loads_since(mark);
    if after_three != 1 {
        failures.push(format!(
            "three independent sequential scripts after the control must reuse the one fresh secondary open, got {after_three}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }

    let envelope = server.call_script(&reference_script(&fx));
    if let Err(error) = assert_reference_hit(&envelope, "references script") {
        failures.push(error);
    }
    server.settle_logs();
    let after_references = server.secondary_loads_since(mark);
    if after_references != 1 {
        failures.push(format!(
            "references script on an already-opened checkout must reuse the one fresh open, got {after_references}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }

    let envelope = server.call_script(&home_script());
    if let Err(error) = assert_home_source(&envelope, "HOME read after secondary") {
        failures.push(error);
    }
    server.settle_logs();
    let after_home = server.secondary_loads_since(mark);
    if after_home != 1 {
        failures.push(format!(
            "HOME read must not cause another secondary open, got {after_home}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }

    let status = server.shutdown();
    assert_fresh_process_status(status, "sequential");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn run_concurrent_case(
    fx: &Fixture,
    count: usize,
    failures: &mut Vec<String>,
) -> Result<(), String> {
    fx.clean_secondary_state();
    let mut server = Standalone::start(fx);
    let mark = server.log_mark();
    let mut expected_refs = Vec::with_capacity(count);
    let mut ids = Vec::with_capacity(count);
    for index in 0..count {
        let is_reference = index % 2 == 1;
        expected_refs.push(is_reference);
        let script = if is_reference {
            reference_script(fx)
        } else {
            anchor_script(fx)
        };
        ids.push(server.send_script(&script));
    }
    let mut responses = Vec::with_capacity(count);
    for _ in 0..count {
        let (id, message, _) = server.recv_next();
        let position = ids
            .iter()
            .position(|expected| *expected == id)
            .ok_or_else(|| format!("{count} concurrent: unexpected response id {id}"))?;
        responses.push((position, message));
    }
    for (position, message) in responses {
        let label = format!("{count} concurrent reader {position}");
        match script_envelope_from_result(&message, &label) {
            Ok(envelope) => {
                let result = if expected_refs[position] {
                    assert_reference_hit(&envelope, &label)
                } else {
                    assert_anchor_source(&envelope, &label)
                };
                if let Err(error) = result {
                    failures.push(error);
                }
            }
            Err(error) => failures.push(error),
        }
    }
    server.settle_logs();
    let loads = server.secondary_loads_since(mark);
    if loads != 1 {
        failures.push(format!(
            "{count} concurrent first readers on a fresh process must coalesce to exactly one fresh secondary open, got {loads}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }

    let follow_up = server.call_script(&anchor_script(fx));
    if let Err(error) = assert_anchor_source(&follow_up, &format!("{count} concurrent follow-up")) {
        failures.push(error);
    }
    server.settle_logs();
    let loads_after_follow_up = server.secondary_loads_since(mark);
    if loads_after_follow_up != 1 {
        failures.push(format!(
            "{count} concurrent first readers plus a subsequent script must stay at one fresh open, got {loads_after_follow_up}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }
    let status = server.shutdown();
    assert_fresh_process_status(status, &format!("{count} concurrent"));
    Ok(())
}

#[test]
fn concurrent_first_readers_coalesce_two_and_four_fresh_opens() {
    let _serial = serial_guard();
    let fx = Fixture::new();
    let mut failures = Vec::new();
    for count in [2usize, 4] {
        let _ = run_concurrent_case(&fx, count, &mut failures);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn run_snapshot_sequential_case(fx: &Fixture, failures: &mut Vec<String>) {
    let mut server = Standalone::start(fx);
    let mark = server.log_mark();
    for index in 0..2 {
        let label = format!("snapshot sequential script {index}");
        let envelope = server.call_script(&anchor_script(fx));
        if let Err(error) = assert_anchor_source(&envelope, &label) {
            failures.push(error);
        }
    }
    let envelope = server.call_script(&reference_script(fx));
    if let Err(error) = assert_reference_hit(&envelope, "snapshot references script") {
        failures.push(error);
    }
    let four = server.call_script(&four_read_script(fx));
    if four["status"] != json!("ok")
        || four["value"]["sources"].as_array().is_none_or(|sources| {
            sources.len() != 4
                || sources
                    .iter()
                    .any(|source| source.as_str() != Some(SECONDARY_ANCHOR_SOURCE))
        })
    {
        failures.push(format!("snapshot four-read script wrong: {four}"));
    }
    server.settle_logs();
    let restores = server.warm_restores_since(mark);
    let loads = server.secondary_loads_since(mark);
    if restores != 1 || loads != 0 {
        failures.push(format!(
            "snapshot sequential scripts should cause exactly one warm restore and zero fresh loads, got restores={restores} loads={loads}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }
    let status = server.shutdown();
    assert_fresh_process_status(status, "snapshot sequential");
}

fn run_snapshot_concurrent_case(fx: &Fixture, count: usize, failures: &mut Vec<String>) {
    let mut server = Standalone::start(fx);
    let mark = server.log_mark();
    let mut expected_refs = Vec::with_capacity(count);
    let mut ids = Vec::with_capacity(count);
    for index in 0..count {
        let is_reference = index % 2 == 1;
        expected_refs.push(is_reference);
        let script = if is_reference {
            reference_script(fx)
        } else {
            anchor_script(fx)
        };
        ids.push(server.send_script(&script));
    }
    let mut responses = Vec::with_capacity(count);
    for _ in 0..count {
        let (id, message, _) = server.recv_next();
        let position = ids.iter().position(|expected| *expected == id);
        responses.push((position, id, message));
    }
    for (position, id, message) in responses {
        let label = format!("snapshot {count} concurrent id {id}");
        let Some(position) = position else {
            failures.push(format!("{label}: unexpected id"));
            continue;
        };
        match script_envelope_from_result(&message, &label) {
            Ok(envelope) => {
                let result = if expected_refs[position] {
                    assert_reference_hit(&envelope, &label)
                } else {
                    assert_anchor_source(&envelope, &label)
                };
                if let Err(error) = result {
                    failures.push(error);
                }
            }
            Err(error) => failures.push(error),
        }
    }
    server.settle_logs();
    let restores = server.warm_restores_since(mark);
    let loads = server.secondary_loads_since(mark);
    if restores != 1 || loads != 0 {
        failures.push(format!(
            "snapshot {count} concurrent first readers must cause exactly one warm restore and zero fresh loads, got restores={restores} loads={loads}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }
    let status = server.shutdown();
    assert_fresh_process_status(status, &format!("snapshot {count} concurrent"));
}

#[test]
fn snapshot_restore_is_reused_for_sequential_and_concurrent_readers() {
    let _serial = serial_guard();
    let fx = Fixture::new();
    let snapshot = fx.create_verified_snapshot();
    let mut failures = Vec::new();
    run_snapshot_sequential_case(&fx, &mut failures);
    if fx.snapshot_bytes() != snapshot {
        failures.push("sequential snapshot readers modified the on-disk snapshot".to_owned());
    }
    for count in [2usize, 4] {
        run_snapshot_concurrent_case(&fx, count, &mut failures);
        if fx.snapshot_bytes() != snapshot {
            failures.push(format!(
                "snapshot {count} concurrent readers modified the on-disk snapshot"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn run_interleaved_case(fx: &Fixture, label: &str, snapshot: bool, failures: &mut Vec<String>) {
    let mut server = Standalone::start(fx);
    let mark = server.log_mark();
    let started = Instant::now();
    let secondary_id = server.send_script(&anchor_script(fx));
    let home_id = server.send_script(&home_script());
    let (first_id, first_message, first_at) = server.recv_next();
    let (second_id, second_message, second_at) = server.recv_next();
    let mut home_result = None;
    let mut secondary_result = None;
    for (id, message, at) in [
        (first_id, first_message, first_at),
        (second_id, second_message, second_at),
    ] {
        if id == home_id {
            let envelope = script_envelope_from_result(&message, &format!("{label} HOME"));
            match envelope {
                Ok(envelope) => {
                    if let Err(error) = assert_home_source(&envelope, &format!("{label} HOME")) {
                        failures.push(error);
                    }
                    home_result = Some(at.duration_since(started));
                }
                Err(error) => failures.push(error),
            }
        } else if id == secondary_id {
            let envelope = script_envelope_from_result(&message, &format!("{label} secondary"));
            match envelope {
                Ok(envelope) => {
                    if let Err(error) =
                        assert_anchor_source(&envelope, &format!("{label} secondary"))
                    {
                        failures.push(error);
                    }
                    secondary_result = Some(at.duration_since(started));
                }
                Err(error) => failures.push(error),
            }
        } else {
            failures.push(format!("{label}: unexpected response id {id}"));
        }
    }
    if first_id != home_id {
        failures.push(format!(
            "{label}: HOME read must reply while the secondary checkout opens; first reply id={first_id}, home_id={home_id}, secondary_id={secondary_id}"
        ));
    }
    match (home_result, secondary_result) {
        (Some(home), Some(secondary)) => {
            if home >= secondary {
                failures.push(format!(
                    "{label}: HOME read took {home:?}, not faster than secondary open {secondary:?}"
                ));
            }
            if home > Duration::from_secs(5) {
                failures.push(format!(
                    "{label}: HOME read took {home:?}, expected it to reply quickly"
                ));
            }
        }
        (home, secondary) => failures.push(format!(
            "{label}: missing timed result home={home:?} secondary={secondary:?}"
        )),
    }
    server.settle_logs();
    let loads = server.secondary_loads_since(mark);
    let restores = server.warm_restores_since(mark);
    if snapshot {
        if restores != 1 || loads != 0 {
            failures.push(format!(
                "{label}: expected one warm restore and zero fresh loads, got restores={restores} loads={loads}; logs:\n{}",
                server.secondary_logs_since(mark)
            ));
        }
    } else if loads != 1 {
        failures.push(format!(
            "{label}: expected one fresh open, got {loads}; logs:\n{}",
            server.secondary_logs_since(mark)
        ));
    }
    let status = server.shutdown();
    assert_fresh_process_status(status, label);
}

#[test]
fn interleaved_home_read_stays_responsive_while_secondary_opens() {
    let _serial = serial_guard();
    let mut failures = Vec::new();
    let fresh = Fixture::new();
    fresh.clean_secondary_state();
    run_interleaved_case(&fresh, "fresh interleaved HOME", false, &mut failures);

    let snapshot = Fixture::new();
    let snapshot_bytes = snapshot.create_verified_snapshot();
    run_interleaved_case(&snapshot, "snapshot interleaved HOME", true, &mut failures);
    if snapshot.snapshot_bytes() != snapshot_bytes {
        failures.push("interleaved snapshot read modified the on-disk snapshot".to_owned());
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn cached_checkout_never_serves_stale_results_for_edit_delete_or_ignore_change() {
    let _serial = serial_guard();
    let fx = Fixture::new();
    fx.clean_secondary_state();
    // An untracked, non-ignored file is indexed initially; ignoring it later
    // must be reflected even while the checkout backend may be cached.
    let ignored_source = "pub fn ignored_later_1025() -> u32 {\n    1025\n}";
    write_file(
        &fx.secondary,
        "src/ignored_later.rs",
        "pub fn ignored_later_1025() -> u32 {\n    1025\n}\n",
    );
    let mut server = Standalone::start(&fx);
    let mut failures = Vec::new();

    let initial = server.call_script(&anchor_script(&fx));
    if let Err(error) = assert_anchor_source(&initial, "initial anchor read") {
        failures.push(error);
    }
    let initial_ignored = server.call_script(&symbol_script_at(
        &fx.secondary_rel("src/ignored_later.rs"),
        "ignored_later_1025",
    ));
    match symbol_result(&initial_ignored) {
        Ok(Some(source)) if source == ignored_source => {}
        other => failures.push(format!(
            "initial read should see untracked non-ignored src/ignored_later.rs, got {other:?}"
        )),
    }
    let initial_bulk_script =
        symbol_script_at(&fx.secondary_rel("src/bulk_000.rs"), "bulk_fn_00000");
    let initial_bulk = server.call_script(&initial_bulk_script);
    let bulk_source = match symbol_result(&initial_bulk) {
        Ok(Some(source)) if source.contains("pub fn bulk_fn_00000()") => source,
        other => {
            failures.push(format!(
                "initial read should see src/bulk_000.rs symbol, got {other:?}"
            ));
            String::new()
        }
    };

    // Edit: the unchanged secondary file is rewritten; a cached checkout must
    // not keep serving the old symbol bytes.
    std::thread::sleep(Duration::from_millis(1100));
    let anchor_path = fx.secondary_rel("src/anchor.rs");
    let anchor_text = std::fs::read_to_string(&anchor_path).expect("read anchor before edit");
    let edited = anchor_text.replace("value + 1025", "value + 2025");
    assert_ne!(edited, anchor_text, "edit must change anchor source");
    std::fs::write(&anchor_path, edited).expect("write edited anchor");
    set_future_mtime(&anchor_path);
    if let Err(error) = wait_for_edit_source(
        &mut server,
        &anchor_script(&fx),
        SECONDARY_ANCHOR_SOURCE,
        "2025",
        "anchor edit",
    ) {
        failures.push(error);
    }

    // Deletion: a deleted source file must never remain in search results.
    std::thread::sleep(Duration::from_millis(1100));
    let bulk_path = fx.secondary_rel("src/bulk_000.rs");
    std::fs::remove_file(&bulk_path).expect("delete bulk_000.rs");
    if let Err(error) = wait_for_symbol_absent(
        &mut server,
        &bulk_path,
        "bulk_fn_00000",
        &bulk_source,
        "deleted file read",
    ) {
        failures.push(error);
    }

    // Ignore change: adding the file to .gitignore must exclude it from a new
    // script's read, not serve the old indexed bytes.
    std::thread::sleep(Duration::from_millis(1100));
    let gitignore = fx.secondary_rel(".gitignore");
    let mut ignore_text = std::fs::read_to_string(&gitignore).expect("read .gitignore");
    ignore_text.push_str("src/ignored_later.rs\n");
    std::fs::write(&gitignore, ignore_text).expect("write .gitignore");
    set_future_mtime(&gitignore);
    let ignored_path = fx.secondary_rel("src/ignored_later.rs");
    if let Err(error) = wait_for_symbol_absent(
        &mut server,
        &ignored_path,
        "ignored_later_1025",
        ignored_source,
        "newly ignored file read",
    ) {
        failures.push(error);
    }

    let home = server.call_script(&home_script());
    if let Err(error) = assert_home_source(&home, "HOME read after secondary mutations") {
        failures.push(error);
    }
    let status = server.shutdown();
    assert_fresh_process_status(status, "mutation safety");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn cached_checkout_revalidates_same_size_same_mtime_edit_on_next_script() {
    let _serial = serial_guard();
    let mut failures = Vec::new();

    for snapshot in [false, true] {
        let label = if snapshot {
            "snapshot-restored"
        } else {
            "fresh"
        };
        let fx = Fixture::new();
        let ignored_relative = "src/ignored_later.rs";
        let ignored_path = fx.secondary_rel(ignored_relative);
        let ignored_source = "pub fn ignored_later_1025() -> u32 {\n    1025\n}";
        write_file(
            &fx.secondary,
            ignored_relative,
            "pub fn ignored_later_1025() -> u32 {\n    1025\n}\n",
        );
        if snapshot {
            let _ = fx.create_verified_snapshot();
        } else {
            fx.clean_secondary_state();
        }

        let mut server = Standalone::start(&fx);
        let mark = server.log_mark();

        // Prime the shared cached checkout from the chosen path: fresh load or
        // verified snapshot restore.
        let initial_anchor = server.call_script(&anchor_script(&fx));
        if let Err(error) =
            assert_anchor_source(&initial_anchor, &format!("{label} initial anchor"))
        {
            failures.push(error);
        }
        server.settle_logs();
        if snapshot {
            let restores = server.warm_restores_since(mark);
            let loads = server.secondary_loads_since(mark);
            if restores != 1 || loads != 0 {
                failures.push(format!(
                    "{label}: precondition expected one warm restore and zero fresh loads, got restores={restores} loads={loads}; logs:\n{}",
                    server.secondary_logs_since(mark)
                ));
            }
        } else {
            let loads = server.secondary_loads_since(mark);
            if loads != 1 {
                failures.push(format!(
                    "{label}: precondition expected one fresh secondary load, got {loads}; logs:\n{}",
                    server.secondary_logs_since(mark)
                ));
            }
        }

        let initial_ignored =
            server.call_script(&symbol_script_at(&ignored_path, "ignored_later_1025"));
        match symbol_result(&initial_ignored) {
            Ok(Some(source)) if source == ignored_source => {}
            other => failures.push(format!(
                "{label}: initial read should see untracked non-ignored ignored_later file, got {other:?}"
            )),
        }
        let bulk_path = fx.secondary_rel("src/bulk_000.rs");
        let initial_bulk = server.call_script(&symbol_script_at(&bulk_path, "bulk_fn_00000"));
        match symbol_result(&initial_bulk) {
            Ok(Some(source)) if source.contains("pub fn bulk_fn_00000()") => {}
            other => failures.push(format!(
                "{label}: initial read should see bulk_000.rs symbol, got {other:?}"
            )),
        }

        // Core regression: in-place edit with identical byte size and exact
        // original mtime. The very next script must answer from disk, not the
        // cached checkout. This is the same check regardless of whether the
        // implementation guards via ctime, content hash, or another identity.
        let anchor_path = fx.secondary_rel("src/anchor.rs");
        let anchor_text = std::fs::read_to_string(&anchor_path)
            .unwrap_or_else(|error| panic!("{label}: read anchor before edit: {error}"));
        let edited_anchor_text = anchor_text.replace("value + 1025", "value + 2025");
        let expected_anchor_source =
            SECONDARY_ANCHOR_SOURCE.replace("value + 1025", "value + 2025");
        if edited_anchor_text == anchor_text {
            failures.push(format!("{label}: anchor edit did not change text"));
        } else if let Err(error) = rewrite_same_size_same_mtime(&anchor_path, &edited_anchor_text) {
            failures.push(format!("{label}: {error}"));
        } else {
            let disk_anchor = std::fs::read_to_string(&anchor_path)
                .unwrap_or_else(|error| panic!("{label}: read anchor after edit: {error}"));
            if !disk_anchor.contains(&expected_anchor_source) {
                failures.push(format!(
                    "{label}: disk anchor does not contain expected new source after edit: {disk_anchor:?}"
                ));
            }
            let next_script = server.call_script(&anchor_script(&fx));
            match symbol_result(&next_script) {
                Ok(Some(source)) if source == expected_anchor_source => {}
                Ok(Some(source)) => failures.push(format!(
                    "{label}: next script after same-size/same-mtime edit served stale source {source:?}; disk has {expected_anchor_source:?}"
                )),
                other => failures.push(format!(
                    "{label}: next script after same-size/same-mtime edit failed: {other:?}; disk has {expected_anchor_source:?}"
                )),
            }
        }

        // New file still appears on the next script.
        let new_relative = "src/new_after_edit_1025.rs";
        let new_path = fx.secondary_rel(new_relative);
        let new_source = "pub fn new_after_edit_1025() -> u32 {\n    1025\n}";
        write_file(
            &fx.secondary,
            new_relative,
            "pub fn new_after_edit_1025() -> u32 {\n    1025\n}\n",
        );
        let new_read = server.call_script(&symbol_script_at(&new_path, "new_after_edit_1025"));
        match symbol_result(&new_read) {
            Ok(Some(source)) if source == new_source => {}
            other => failures.push(format!(
                "{label}: newly added file read after cached reuse returned {other:?}, expected {new_source:?}"
            )),
        }

        // Deleted file still disappears on the next script.
        std::fs::remove_file(&bulk_path)
            .unwrap_or_else(|error| panic!("{label}: delete bulk_000.rs: {error}"));
        let deleted_read = server.call_script(&symbol_script_at(&bulk_path, "bulk_fn_00000"));
        if let Ok(Some(source)) = symbol_result(&deleted_read) {
            failures.push(format!(
                "{label}: deleted file still served cached source: {source:?}"
            ));
        }

        // Newly ignored file still disappears on the next script.
        let gitignore = fx.secondary_rel(".gitignore");
        let mut ignore_text = std::fs::read_to_string(&gitignore)
            .unwrap_or_else(|error| panic!("{label}: read .gitignore: {error}"));
        ignore_text.push_str("src/ignored_later.rs\n");
        std::fs::write(&gitignore, ignore_text)
            .unwrap_or_else(|error| panic!("{label}: write .gitignore: {error}"));
        let ignored_read =
            server.call_script(&symbol_script_at(&ignored_path, "ignored_later_1025"));
        if let Ok(Some(source)) = symbol_result(&ignored_read) {
            failures.push(format!(
                "{label}: newly ignored file still served cached source: {source:?}"
            ));
        }

        let home = server.call_script(&home_script());
        if let Err(error) =
            assert_home_source(&home, &format!("{label} HOME after stale-edit checks"))
        {
            failures.push(error);
        }
        let status = server.shutdown();
        if !status.success() {
            failures.push(format!(
                "{label}: standalone server did not exit cleanly: {status}"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "#1042 same-size/same-mtime cached-checkout failures:\n{}",
        failures.join("\n---\n")
    );
}

#[test]
fn failed_open_does_not_poison_retry_or_override_project_isolation() {
    let _serial = serial_guard();
    let fx = Fixture::new();
    fx.clean_secondary_state();
    let scratch = TempDir::new().expect("not-yet-repo fixture");
    let scratch_root = dunce::canonicalize(scratch.path()).expect("canonical scratch root");
    write_file(
        &scratch_root,
        "src/retry.rs",
        "pub fn retry_marker_1025() -> u32 {\n    1025\n}\n",
    );
    let retry_script = symbol_script_at(&scratch_root.join("src/retry.rs"), "retry_marker_1025");
    let mut server = Standalone::start(&fx);

    let failed = server.call_script_any(&retry_script);
    assert_eq!(
        failed["status"],
        json!("error"),
        "an absolute path outside any Git checkout must be refused: {failed}"
    );
    assert!(
        failed["value"]["result"]
            .as_array()
            .is_none_or(|rows| rows.is_empty()),
        "failed open must not return a source row: {failed}"
    );
    let notes = failed["notes"]
        .as_array()
        .map(|notes| {
            notes
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    assert!(
        notes.contains("project_routing") && notes.contains("ordinary Git checkout"),
        "non-Git absolute path refusal should explain the checkout requirement: {failed}"
    );

    // The same root becomes a real Git checkout; retry must succeed instead of
    // being poisoned by the earlier failed open.
    init_git_commit(&scratch_root);
    let recovered = server.call_script(&retry_script);
    let source = symbol_result(&recovered)
        .unwrap_or_else(|error| panic!("retry after failed open: {error}"))
        .expect("retry after failed open should return a symbol");
    assert_eq!(
        source, "pub fn retry_marker_1025() -> u32 {\n    1025\n}",
        "retry after failed open must return exact symbol bytes"
    );

    // A foreign project selector must not silently serve HOME or the secondary
    // checkout, and must not break subsequent valid HOME and secondary reads.
    let foreign = server.call_tool(
        "code_execute",
        json!({"project": "foreign_project_1025", "code": home_script()}),
    );
    let foreign_text = mcp_result_text(&foreign);
    assert!(
        foreign["isError"] == json!(true) || !foreign_text.contains(HOME_MARKER_SOURCE),
        "foreign project selector must be refused instead of serving HOME: {foreign}"
    );
    let home = server.call_script(&home_script());
    assert_home_source(&home, "HOME after foreign project selector")
        .unwrap_or_else(|error| panic!("{error}"));
    let anchor = server.call_script(&anchor_script(&fx));
    assert_anchor_source(&anchor, "secondary after failed open and foreign selector")
        .unwrap_or_else(|error| panic!("{error}"));
    let status = server.shutdown();
    assert_fresh_process_status(status, "failed open and isolation");
}

fn fixture_with_secondary_source_files(secondary_source_files: usize) -> Fixture {
    assert!(
        secondary_source_files >= 1,
        "secondary fixture needs at least the anchor file"
    );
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

    write_file(
        &secondary,
        "src/anchor.rs",
        "pub fn secondary_anchor_1025(value: u32) -> u32 {\n    value + 1025\n}\n\npub fn secondary_caller_1025() -> u32 {\n    secondary_anchor_1025(7) + 1\n}\n",
    );
    for index in 0..secondary_source_files.saturating_sub(1) {
        write_file(
            &secondary,
            &format!("src/bulk_{index:03}.rs"),
            &format!(
                "pub fn bulk_fn_{index:05}() -> u32 {{\n    {}\n}}\n",
                index % 97
            ),
        );
    }
    init_git_commit(&secondary);

    Fixture {
        _base: base,
        home,
        secondary,
    }
}

fn script_is_refusal(envelope: &Value) -> bool {
    envelope["status"] != json!("ok")
        || envelope["value"].get("error").is_some()
        || envelope["value"]["result"].get("error").is_some()
}

#[test]
fn failed_checkout_revalidation_releases_flight_for_later_readers() {
    let _serial = serial_guard();
    let fx = fixture_with_secondary_source_files(62);
    fx.clean_secondary_state();
    let mut failures = Vec::new();
    let mut server = Standalone::start_with_env(&fx, &[("SYMFORGE_MAX_INDEX_FILES", "80")]);

    // 1. 62 files fit under the 80-file cap: the initial read succeeds and
    // populates the shared cached checkout.
    match server.call_script_within(&anchor_script(&fx), Duration::from_secs(20)) {
        Ok(envelope) => {
            if let Err(error) = assert_anchor_source(&envelope, "initial 62-file read") {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("initial 62-file read failed: {error}")),
    }

    // 2. Add 40 files, pushing discovery to 102 > 80: the next read must be
    // refused as an error (the cached checkout is no longer valid).
    for index in 0..40 {
        write_file(
            &fx.secondary,
            &format!("src/added_limit_{index:02}.rs"),
            &format!("pub fn added_limit_{index:02}() -> u32 {{\n    {index}\n}}\n"),
        );
    }
    let mut leader_poisoned = false;
    match server.call_script_within(&anchor_script(&fx), Duration::from_secs(10)) {
        Ok(envelope) => {
            if !script_is_refusal(&envelope) {
                failures.push(format!(
                    "over-cap read must be refused as an error, got {envelope}"
                ));
            }
        }
        Err(error) => {
            failures.push(format!("over-cap read did not return a refusal: {error}"));
            leader_poisoned = true;
        }
    }

    // 3. The very next read must answer promptly, not wait forever on a flight
    // whose leader returned early. The tree is still over cap, so it is refused
    // again, promptly.
    if !leader_poisoned {
        match server.call_script_within(&anchor_script(&fx), Duration::from_secs(5)) {
            Ok(envelope) => {
                if !script_is_refusal(&envelope) {
                    failures.push(format!(
                        "second over-cap read must answer with a refusal, got {envelope}"
                    ));
                }
            }
            Err(error) => {
                failures.push(format!(
                    "read after failed leader hung instead of answering promptly: {error}"
                ));
                leader_poisoned = true;
            }
        }
    }

    // 4. Remove the 40 added files: the tree fits again and a later read must
    // succeed from the same server session.
    for index in 0..40 {
        std::fs::remove_file(fx.secondary_rel(&format!("src/added_limit_{index:02}.rs")))
            .unwrap_or_else(|error| panic!("remove added file {index}: {error}"));
    }
    match server.call_script_within(&anchor_script(&fx), Duration::from_secs(10)) {
        Ok(envelope) => {
            if let Err(error) = assert_anchor_source(&envelope, "read after removing excess files")
            {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!(
            "read after removing excess files did not succeed: {error}"
        )),
    }

    if leader_poisoned {
        drop(server);
    } else {
        let status = server.shutdown();
        if !status.success() {
            failures.push(format!(
                "standalone server did not exit cleanly after revalidation failure: {status}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "#1042 failed checkout revalidation failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

// ---------------------------------------------------------------------------
// #1042 round-2 deterministic in-process seam coverage.
// Each reader gets its own LocalCodeBackend wrapper sharing one cache.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct InfoCapture(Arc<Mutex<Vec<u8>>>);

impl Write for InfoCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("info capture lock")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn with_info_capture<T>(buffer: &Arc<Mutex<Vec<u8>>>, work: impl FnOnce() -> T) -> T {
    let writer = InfoCapture(Arc::clone(buffer));
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("symforge=info"))
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, work)
}

fn test_reader_backend(
    home_index: &SharedIndex,
    home: &Path,
    cache: Arc<SharedCheckoutCache>,
) -> LocalCodeBackend {
    LocalCodeBackend::new(
        Arc::clone(home_index),
        Some(home.to_path_buf()),
        "home_repo",
        None,
    )
    .with_shared_checkout_cache(cache)
    .with_read_admission(false)
}

fn read_secondary_symbol(
    backend: &LocalCodeBackend,
    path: &Path,
    name: &str,
) -> Result<Value, String> {
    let kwargs = json!({
        "path": path.to_string_lossy(),
        "name": name,
    })
    .as_object()
    .cloned()
    .expect("get_symbol kwargs object");
    backend
        .execute_op_with_completeness(CodeReadOp::GetSymbol, kwargs, &BTreeSet::new())
        .map(|result| result.value)
        .map_err(|error| format!("{}: {}", error.kind, error.message))
}

fn assert_symbol_source(value: &Value, expected: &str, label: &str) -> Result<(), String> {
    let rows = value
        .as_array()
        .ok_or_else(|| format!("{label}: expected get_symbol row array, got {value}"))?;
    let row = rows
        .first()
        .ok_or_else(|| format!("{label}: get_symbol returned no rows (stale ok-empty): {value}"))?;
    if !row["refusal"].is_null() {
        return Err(format!(
            "{label}: get_symbol refused instead of returning a source: {row}"
        ));
    }
    match row["source"].as_str() {
        Some(source) if source == expected => Ok(()),
        Some(source) => Err(format!(
            "{label}: wrong source {source:?}, expected {expected:?}"
        )),
        None => Err(format!("{label}: get_symbol row has no source: {row}")),
    }
}

type CollectedReaderResults = Result<Vec<(usize, Result<Value, String>)>, String>;

fn collect_reader_results(
    rx: &mpsc::Receiver<(usize, Result<Value, String>)>,
    count: usize,
    timeout: Duration,
) -> CollectedReaderResults {
    let deadline = Instant::now() + timeout;
    let mut results = Vec::with_capacity(count);
    while results.len() < count {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "timed out after {timeout:?} collecting reader results; got {} of {count}",
                results.len()
            ));
        }
        match rx.recv_timeout(remaining) {
            Ok(item) => results.push(item),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "timed out after {timeout:?} collecting reader results; got {} of {count}",
                    results.len()
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(format!(
                    "reader result channel closed after {} of {count} results",
                    results.len()
                ));
            }
        }
    }
    results.sort_by_key(|(index, _)| *index);
    Ok(results)
}

fn run_reader_bounded(
    home_index: SharedIndex,
    home: PathBuf,
    cache: Arc<SharedCheckoutCache>,
    path: PathBuf,
    name: &'static str,
    timeout: Duration,
) -> Result<Result<Value, String>, String> {
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let backend = test_reader_backend(&home_index, &home, cache);
        let _ = tx.send(read_secondary_symbol(&backend, &path, name));
    });
    match rx.recv_timeout(timeout) {
        Ok(result) => {
            let _ = handle.join();
            Ok(result)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
            "reader did not answer within {timeout:?}; it hung on the checkout flight"
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            Err("reader result channel closed without an answer".to_string())
        }
    }
}

fn log_tail(text: &str) -> String {
    text.lines()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn panic_in_checkout_flight_leader_releases_later_readers() {
    let _serial = serial_guard();
    let fx = fixture_with_secondary_source_files(4);
    fx.clean_secondary_state();
    let home_index = LiveIndex::load(&fx.home).expect("load home index");
    let cache = Arc::new(SharedCheckoutCache::new());
    let canonical_secondary =
        dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
    let mut failures = Vec::new();

    // Arm the one-shot panic on the first flight leader for this root.
    panic_next_checkout_flight_leader_for_test(&canonical_secondary);
    let leader_home = fx.home.clone();
    let leader_secondary = fx.secondary.clone();
    let leader_index = Arc::clone(&home_index);
    let leader_cache = Arc::clone(&cache);
    let leader = std::thread::spawn(move || {
        let backend = test_reader_backend(&leader_index, &leader_home, leader_cache);
        read_secondary_symbol(
            &backend,
            &leader_secondary.join("src/anchor.rs"),
            SECONDARY_ANCHOR_FN,
        )
    });
    match leader.join() {
        Err(_panic) => {}
        Ok(Ok(value)) => failures.push(format!(
            "armed checkout flight leader did not panic; returned {value}"
        )),
        Ok(Err(error)) => failures.push(format!(
            "armed checkout flight leader returned an ordinary error without panicking: {error}"
        )),
    }

    // A later reader on a fresh wrapper sharing the same cache must not hang on
    // a flight left behind by the panicked leader; it should recover and read.
    match run_reader_bounded(
        Arc::clone(&home_index),
        fx.home.clone(),
        Arc::clone(&cache),
        fx.secondary.join("src/anchor.rs"),
        SECONDARY_ANCHOR_FN,
        Duration::from_secs(10),
    ) {
        Ok(Ok(value)) => {
            if let Err(error) =
                assert_symbol_source(&value, SECONDARY_ANCHOR_SOURCE, "read after leader panic")
            {
                failures.push(error);
            }
        }
        Ok(Err(error)) => failures.push(format!(
            "later reader returned an error after leader panic: {error}"
        )),
        Err(error) => failures.push(format!("later reader hung after leader panic: {error}")),
    }

    assert!(
        failures.is_empty(),
        "#1042 panic-leader flight cleanup failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn late_edit_after_leader_scan_is_seen_and_concurrent_readers_bound_scans() {
    let _serial = serial_guard();
    let fx = fixture_with_secondary_source_files(4);
    fx.clean_secondary_state();
    let home_index = LiveIndex::load(&fx.home).expect("load home index");
    let cache = Arc::new(SharedCheckoutCache::new());
    let canonical_secondary =
        dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
    let mut failures = Vec::new();

    // Prime the shared cache with one cached secondary checkout.
    let prime_backend = test_reader_backend(&home_index, &fx.home, Arc::clone(&cache));
    match read_secondary_symbol(
        &prime_backend,
        &fx.secondary.join("src/anchor.rs"),
        SECONDARY_ANCHOR_FN,
    ) {
        Ok(value) => {
            if let Err(error) =
                assert_symbol_source(&value, SECONDARY_ANCHOR_SOURCE, "prime cached checkout")
            {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("prime cached checkout failed: {error}")),
    }

    // Hold the next scan on the cached checkout after its fingerprint scan has
    // finished but before it can publish/compare the result.
    let hold = arm_hold_next_checkout_scan_for_test(&canonical_secondary);
    let (leader_tx, leader_rx) = mpsc::channel();
    let leader_home = fx.home.clone();
    let leader_index = Arc::clone(&home_index);
    let leader_cache = Arc::clone(&cache);
    let leader_anchor = fx.secondary.join("src/anchor.rs");
    let leader_handle = std::thread::spawn(move || {
        let backend = test_reader_backend(&leader_index, &leader_home, leader_cache);
        let _ = leader_tx.send(read_secondary_symbol(
            &backend,
            &leader_anchor,
            SECONDARY_ANCHOR_FN,
        ));
    });

    let scan_finished = hold.wait_until_scan_finished(Duration::from_secs(10));
    if !scan_finished {
        failures.push("leader scan did not reach the test hold within 10s".to_string());
    }

    // Add the new file/function after the leader's scan captured its fingerprint.
    write_file(
        &fx.secondary,
        LATE_ADDED_REL,
        &format!("{LATE_ADDED_SOURCE}\n"),
    );

    // Start the second reader while the leader is still held. Its request
    // sequence is newer than the leader's scan, so it must not consume the
    // stale cached result.
    let (second_tx, second_rx) = mpsc::channel();
    let (second_started_tx, second_started_rx) = mpsc::channel();
    let second_home = fx.home.clone();
    let second_index = Arc::clone(&home_index);
    let second_cache = Arc::clone(&cache);
    let second_late_path = fx.secondary.join(LATE_ADDED_REL);
    let second_handle = std::thread::spawn(move || {
        let backend = test_reader_backend(&second_index, &second_home, second_cache);
        let _ = second_started_tx.send(());
        let _ = second_tx.send(read_secondary_symbol(
            &backend,
            &second_late_path,
            LATE_ADDED_FN,
        ));
    });
    if second_started_rx
        .recv_timeout(Duration::from_secs(5))
        .is_err()
    {
        failures.push("second reader thread did not start while leader was held".to_string());
    }
    // Give the second reader time to join the held leader's flight before release.
    std::thread::sleep(Duration::from_millis(150));
    hold.release();

    match leader_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(value)) => {
            if let Err(error) =
                assert_symbol_source(&value, SECONDARY_ANCHOR_SOURCE, "held leader read")
            {
                failures.push(error);
            }
            let _ = leader_handle.join();
        }
        Ok(Err(error)) => {
            failures.push(format!("held leader read failed after release: {error}"));
            let _ = leader_handle.join();
        }
        Err(error) => failures.push(format!(
            "held leader read did not answer within 10s after release: {error}"
        )),
    }

    match second_rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Ok(value)) => {
            if let Err(error) =
                assert_symbol_source(&value, LATE_ADDED_SOURCE, "second reader after late edit")
            {
                failures.push(error);
            }
            let _ = second_handle.join();
        }
        Ok(Err(error)) => {
            failures.push(format!(
                "second reader after late edit failed instead of seeing the new symbol: {error}"
            ));
            let _ = second_handle.join();
        }
        Err(error) => failures.push(format!(
            "second reader after late edit did not answer within 15s: {error}"
        )),
    }

    // Four concurrent readers on a warm cached checkout must need at most two
    // scans (first scan plus one shared validation scan), not one per reader.
    let fx_scan = fixture_with_secondary_source_files(4);
    fx_scan.clean_secondary_state();
    let scan_home_index = LiveIndex::load(&fx_scan.home).expect("load scan home index");
    let scan_cache = Arc::new(SharedCheckoutCache::new());
    let canonical_scan = dunce::canonicalize(&fx_scan.secondary).expect("canonical scan secondary");
    let scan_prime = test_reader_backend(&scan_home_index, &fx_scan.home, Arc::clone(&scan_cache));
    match read_secondary_symbol(
        &scan_prime,
        &fx_scan.secondary.join("src/anchor.rs"),
        SECONDARY_ANCHOR_FN,
    ) {
        Ok(value) => {
            if let Err(error) =
                assert_symbol_source(&value, SECONDARY_ANCHOR_SOURCE, "scan prime read")
            {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("scan prime read failed: {error}")),
    }

    let holds: Vec<_> = (0..3)
        .map(|_| arm_hold_next_checkout_scan_for_test(&canonical_scan))
        .collect();
    let (scan_tx, scan_rx) = mpsc::channel();
    let barrier = Arc::new(Barrier::new(4));
    let mut scan_handles = Vec::new();
    for index in 0..4usize {
        let tx = scan_tx.clone();
        let barrier = Arc::clone(&barrier);
        let home_index = Arc::clone(&scan_home_index);
        let home = fx_scan.home.clone();
        let secondary = fx_scan.secondary.clone();
        let cache = Arc::clone(&scan_cache);
        scan_handles.push(std::thread::spawn(move || {
            let backend = test_reader_backend(&home_index, &home, cache);
            barrier.wait();
            let result = read_secondary_symbol(
                &backend,
                &secondary.join("src/anchor.rs"),
                SECONDARY_ANCHOR_FN,
            );
            let _ = tx.send((index, result));
        }));
    }
    drop(scan_tx);

    let mut reached = [false; 3];
    reached[0] = holds[0].wait_until_scan_finished(Duration::from_secs(10));
    if !reached[0] {
        failures
            .push("four concurrent cached readers did not reach the first scan hold".to_string());
    }
    // Ensure the other three readers reach the held flight before it finishes.
    std::thread::sleep(Duration::from_millis(200));
    if reached[0] {
        holds[0].release();
    }
    let scan_deadline = Instant::now() + Duration::from_secs(15);
    let mut scan_results = Vec::new();
    while scan_results.len() < 4 && Instant::now() < scan_deadline {
        for (index, hold) in holds.iter().enumerate().skip(1) {
            if !reached[index] && hold.wait_until_scan_finished(Duration::from_millis(1)) {
                reached[index] = true;
                hold.release();
            }
        }
        match scan_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(item) => scan_results.push(item),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    for hold in &holds {
        hold.release();
    }
    if scan_results.len() == 4 {
        for handle in scan_handles {
            let _ = handle.join();
        }
    } else {
        failures.push(format!(
            "four concurrent cached readers returned only {} of 4 results within 15s",
            scan_results.len()
        ));
    }
    for (index, result) in scan_results {
        match result {
            Ok(value) => {
                if let Err(error) = assert_symbol_source(
                    &value,
                    SECONDARY_ANCHOR_SOURCE,
                    &format!("concurrent cached reader {index}"),
                ) {
                    failures.push(error);
                }
            }
            Err(error) => {
                failures.push(format!("concurrent cached reader {index} failed: {error}"))
            }
        }
    }
    let scans = reached.iter().filter(|reached| **reached).count();
    if scans > 2 {
        failures.push(format!(
            "four concurrent cached readers used {scans} scans, expected at most 2"
        ));
    }

    // Concurrent first opens must keep one fresh load (or one snapshot restore).
    for snapshot in [false, true] {
        let fx_open = fixture_with_secondary_source_files(4);
        if snapshot {
            let bytes = fx_open.create_verified_snapshot();
            if bytes.is_empty() {
                failures.push("snapshot fixture was empty".to_string());
            }
        } else {
            fx_open.clean_secondary_state();
        }
        let open_home = LiveIndex::load(&fx_open.home).expect("load open home index");
        let open_cache = Arc::new(SharedCheckoutCache::new());
        let logs = Arc::new(Mutex::new(Vec::new()));
        let (open_tx, open_rx) = mpsc::channel();
        let open_barrier = Arc::new(Barrier::new(4));
        let mut open_handles = Vec::new();
        for index in 0..4usize {
            let tx = open_tx.clone();
            let barrier = Arc::clone(&open_barrier);
            let home_index = Arc::clone(&open_home);
            let home = fx_open.home.clone();
            let secondary = fx_open.secondary.clone();
            let cache = Arc::clone(&open_cache);
            let logs = Arc::clone(&logs);
            open_handles.push(std::thread::spawn(move || {
                let backend = test_reader_backend(&home_index, &home, cache);
                barrier.wait();
                let result = with_info_capture(&logs, || {
                    read_secondary_symbol(
                        &backend,
                        &secondary.join("src/anchor.rs"),
                        SECONDARY_ANCHOR_FN,
                    )
                });
                let _ = tx.send((index, result));
            }));
        }
        drop(open_tx);
        let label = if snapshot {
            "concurrent snapshot restore"
        } else {
            "concurrent fresh open"
        };
        match collect_reader_results(&open_rx, 4, Duration::from_secs(20)) {
            Ok(results) => {
                for handle in open_handles {
                    let _ = handle.join();
                }
                for (index, result) in results {
                    match result {
                        Ok(value) => {
                            if let Err(error) = assert_symbol_source(
                                &value,
                                SECONDARY_ANCHOR_SOURCE,
                                &format!("{label} reader {index}"),
                            ) {
                                failures.push(error);
                            }
                        }
                        Err(error) => {
                            failures.push(format!("{label} reader {index} failed: {error}"))
                        }
                    }
                }
            }
            Err(error) => failures.push(format!("{label}: {error}")),
        }
        let captured = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
        let loads = captured
            .lines()
            .filter(|line| {
                line.contains("LiveIndex::load starting at") && line.contains(SECONDARY_NAME)
            })
            .count();
        let restores = captured
            .lines()
            .filter(|line| line.contains("warm restore: file map rebuilt"))
            .count();
        let expected = if snapshot {
            restores == 1 && loads == 0
        } else {
            loads == 1 && restores == 0
        };
        if !expected {
            failures.push(format!(
                "{label}: expected {} but saw loads={loads} restores={restores}; logs:\n{}",
                if snapshot {
                    "1 snapshot restore and 0 fresh loads"
                } else {
                    "1 fresh load and 0 snapshot restores"
                },
                log_tail(&captured)
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "#1042 late-edit/window failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

// ---------------------------------------------------------------------------
// #1042 round-3: a source file saved during both load tries must still get an
// answer (the load started after the request), but that state must not be
// kept as checked: the next read looks again and sees the last edit.
// ---------------------------------------------------------------------------

fn anchor_version_source(addend: &str) -> String {
    format!("pub fn secondary_anchor_1025(value: u32) -> u32 {{\n    value + {addend}\n}}")
}

fn write_anchor_version(fx: &Fixture, addend: &str) {
    write_file(
        &fx.secondary,
        "src/anchor.rs",
        &format!(
            "{}\n\npub fn secondary_caller_1025() -> u32 {{\n    secondary_anchor_1025(7) + 1\n}}\n",
            anchor_version_source(addend)
        ),
    );
}

type ReadWhileSavingEveryScanResult = (
    Option<Result<Value, String>>,
    Option<Result<Value, String>>,
    String,
);

/// Run one read while every one of its three scans is held; at each hold the
/// anchor file is saved again (`edits[i]` at hold `i`). Returns the held read
/// result, the result of the next, unheld read, and the last save written.
fn read_while_saving_during_every_scan(
    fx: &Fixture,
    home_index: &SharedIndex,
    cache: &Arc<SharedCheckoutCache>,
    edits: [&str; 3],
    label: &str,
    failures: &mut Vec<String>,
) -> ReadWhileSavingEveryScanResult {
    let canonical_secondary =
        dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
    let holds: Vec<_> = (0..3)
        .map(|_| arm_hold_next_checkout_scan_for_test(&canonical_secondary))
        .collect();
    let (tx, rx) = mpsc::channel();
    let reader_home = fx.home.clone();
    let reader_index = Arc::clone(home_index);
    let reader_cache = Arc::clone(cache);
    let reader_anchor = fx.secondary.join("src/anchor.rs");
    let handle = std::thread::spawn(move || {
        let backend = test_reader_backend(&reader_index, &reader_home, reader_cache);
        let _ = tx.send(read_secondary_symbol(
            &backend,
            &reader_anchor,
            SECONDARY_ANCHOR_FN,
        ));
    });

    // Deterministic: each save happens while scan `i` is paused. A fixed
    // reader may answer before reaching a later scan; stop then instead of
    // waiting for a scan that never comes.
    let mut held = None;
    let mut last_edit = None;
    'holds: for (index, (hold, addend)) in holds.iter().zip(edits).enumerate() {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if hold.wait_until_scan_finished(Duration::from_millis(50)) {
                break;
            }
            match rx.try_recv() {
                Ok(result) => {
                    held = Some(result);
                    break 'holds;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    failures.push(format!("{label}: reader thread ended without an answer"));
                    break 'holds;
                }
            }
            if Instant::now() >= deadline {
                failures.push(format!(
                    "{label}: scan {index} did not reach the test hold within 20s"
                ));
                break 'holds;
            }
        }
        write_anchor_version(fx, addend);
        last_edit = Some(addend.to_string());
        hold.release();
    }
    for hold in &holds {
        hold.release();
    }

    if held.is_none() {
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(result) => held = Some(result),
            Err(error) => failures.push(format!(
                "{label}: read during saves did not answer within 30s: {error}"
            )),
        }
    }
    if held.is_some() {
        let _ = handle.join();
    }
    drop(holds);

    let next = run_reader_bounded(
        Arc::clone(home_index),
        fx.home.clone(),
        Arc::clone(cache),
        fx.secondary.join("src/anchor.rs"),
        SECONDARY_ANCHOR_FN,
        Duration::from_secs(30),
    );
    let next = match next {
        Ok(result) => Some(result),
        Err(error) => {
            failures.push(format!("{label}: next read hung: {error}"));
            None
        }
    };
    (
        held,
        next,
        last_edit.unwrap_or_else(|| edits[2].to_string()),
    )
}

fn check_answer_then_last_edit(
    label: &str,
    held: Option<Result<Value, String>>,
    next: Option<Result<Value, String>>,
    acceptable: &[String],
    last_edit: &str,
    failures: &mut Vec<String>,
) {
    match held {
        Some(Ok(value)) => {
            let source = value
                .as_array()
                .and_then(|rows| rows.first())
                .filter(|row| row["refusal"].is_null())
                .and_then(|row| row["source"].as_str());
            match source {
                Some(source) if acceptable.iter().any(|candidate| candidate == source) => {}
                _ => failures.push(format!(
                    "{label}: read during saves did not answer with a current anchor source \
                     (acceptable: {acceptable:?}): {value}"
                )),
            }
        }
        Some(Err(error)) => failures.push(format!(
            "{label}: read during saves was refused instead of answered: {error}"
        )),
        None => {}
    }
    match next {
        Some(Ok(value)) => {
            if let Err(error) = assert_symbol_source(
                &value,
                &anchor_version_source(last_edit),
                &format!("{label}: next read after saves"),
            ) {
                failures.push(error);
            }
        }
        Some(Err(error)) => failures.push(format!(
            "{label}: next read after saves failed instead of showing the last edit: {error}"
        )),
        None => {}
    }
}

#[test]
fn read_answers_while_file_saved_during_both_load_tries_and_next_read_sees_last_edit() {
    let _serial = serial_guard();
    let mut failures = Vec::new();

    // Case A: first open of the checkout (`open_checkout_state`). Scans are:
    // before, after try 1, after try 2. A save lands after each one, so the
    // project changes during both tries.
    {
        let fx = fixture_with_secondary_source_files(4);
        fx.clean_secondary_state();
        let home_index = LiveIndex::load(&fx.home).expect("load home index");
        let cache = Arc::new(SharedCheckoutCache::new());
        let (held, next, last) = read_while_saving_during_every_scan(
            &fx,
            &home_index,
            &cache,
            ["11", "222", "3333"],
            "first open",
            &mut failures,
        );
        let acceptable: Vec<String> = ["1025", "11", "222", "3333"]
            .iter()
            .map(|addend| anchor_version_source(addend))
            .collect();
        check_answer_then_last_edit("first open", held, next, &acceptable, &last, &mut failures);
    }

    // Case B: cached checkout refresh (`refresh_checkout_state`), the reviewer's
    // "file saved every few seconds" shape. Prime the cache, save once so the
    // next read must refresh, then save again after the observed scan and
    // after each of the two reload scans.
    {
        let fx = fixture_with_secondary_source_files(4);
        fx.clean_secondary_state();
        let home_index = LiveIndex::load(&fx.home).expect("load home index");
        let cache = Arc::new(SharedCheckoutCache::new());
        let prime = test_reader_backend(&home_index, &fx.home, Arc::clone(&cache));
        match read_secondary_symbol(
            &prime,
            &fx.secondary.join("src/anchor.rs"),
            SECONDARY_ANCHOR_FN,
        ) {
            Ok(value) => {
                if let Err(error) =
                    assert_symbol_source(&value, SECONDARY_ANCHOR_SOURCE, "refresh prime read")
                {
                    failures.push(error);
                }
            }
            Err(error) => failures.push(format!("refresh prime read failed: {error}")),
        }
        drop(prime);
        write_anchor_version(&fx, "1");
        let (held, next, last) = read_while_saving_during_every_scan(
            &fx,
            &home_index,
            &cache,
            ["22", "333", "4444"],
            "cached refresh",
            &mut failures,
        );
        // The load started after the request, so the answer is at least the
        // pre-request save ("1"); the original primed source would be stale.
        let acceptable: Vec<String> = ["1", "22", "333", "4444"]
            .iter()
            .map(|addend| anchor_version_source(addend))
            .collect();
        check_answer_then_last_edit(
            "cached refresh",
            held,
            next,
            &acceptable,
            &last,
            &mut failures,
        );
    }

    // Case C: a temporary file appears in the flight before the load and is
    // removed before the next read. The flight must not publish a verified
    // slot that keeps the loaded index listing the vanished temp file.
    {
        let fx = fixture_with_secondary_source_files(4);
        fx.clean_secondary_state();
        let home_index = LiveIndex::load(&fx.home).expect("load home index");
        let cache = Arc::new(SharedCheckoutCache::new());
        let canonical_secondary =
            dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
        let holds: Vec<_> = (0..3)
            .map(|_| arm_hold_next_checkout_scan_for_test(&canonical_secondary))
            .collect();
        let (tx, rx) = mpsc::channel();
        let reader_home = fx.home.clone();
        let reader_index = Arc::clone(&home_index);
        let reader_cache = Arc::clone(&cache);
        let reader_anchor = fx.secondary.join("src/anchor.rs");
        let handle = std::thread::spawn(move || {
            let backend = test_reader_backend(&reader_index, &reader_home, reader_cache);
            let _ = tx.send(read_secondary_symbol(
                &backend,
                &reader_anchor,
                SECONDARY_ANCHOR_FN,
            ));
        });

        if holds[0].wait_until_scan_finished(Duration::from_secs(20)) {
            write_file(
                &fx.secondary,
                TEMP_GHOST_REL,
                &format!("{TEMP_GHOST_SOURCE}\n"),
            );
            holds[0].release();
        } else {
            failures.push("temp-ghost flight did not reach its pre-load scan hold".to_string());
            holds[0].release();
        }

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut reader_result = None;
        let mut next_hold = 1usize;
        while reader_result.is_none() && Instant::now() < deadline {
            let mut released_any = false;
            while next_hold < holds.len()
                && holds[next_hold].wait_until_scan_finished(Duration::from_millis(20))
            {
                holds[next_hold].release();
                next_hold += 1;
                released_any = true;
            }
            match rx.try_recv() {
                Ok(result) => {
                    reader_result = Some(result);
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    failures.push("temp-ghost reader thread ended without an answer".to_string());
                    break;
                }
            }
            if !released_any {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        for hold in &holds {
            hold.release();
        }
        if reader_result.is_none() {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(result) => reader_result = Some(result),
                Err(_) => failures.push(
                    "temp-ghost reader did not answer after its scans were released".to_string(),
                ),
            }
        }
        let _ = handle.join();
        match reader_result {
            Some(Ok(value)) => {
                if let Err(error) = assert_symbol_source(
                    &value,
                    SECONDARY_ANCHOR_SOURCE,
                    "reader while temp ghost file appeared during the load",
                ) {
                    failures.push(error);
                }
            }
            Some(Err(error)) => failures.push(format!(
                "reader while temp ghost file appeared during the load failed: {error}"
            )),
            None => {}
        }

        std::fs::remove_file(fx.secondary.join(TEMP_GHOST_REL))
            .expect("remove temp ghost file before next read");
        let next_backend = test_reader_backend(&home_index, &fx.home, Arc::clone(&cache));
        match read_secondary_search_symbols(
            &next_backend,
            &fx.secondary.join("src"),
            TEMP_GHOST_FN,
        ) {
            Ok(Value::Array(rows)) => {
                let listed = rows.iter().any(|row| {
                    row["name"] == json!(TEMP_GHOST_FN)
                        || row["path"] == json!(TEMP_GHOST_REL)
                });
                if listed {
                    failures.push(format!(
                        "next read after the temp ghost file vanished still listed it: {rows:?}"
                    ));
                }
            }
            Ok(other) => failures.push(format!(
                "next search_symbols after the temp ghost file vanished returned unexpected value: {other}"
            )),
            Err(error) => failures.push(format!(
                "next search_symbols after the temp ghost file vanished failed: {error}"
            )),
        }
    }

    assert!(
        failures.is_empty(),
        "#1042 round-3 read-during-saves failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

// ---------------------------------------------------------------------------
// #1042 round-3 design rules T1, T3-T8.
// ---------------------------------------------------------------------------

const TEMP_GHOST_FN: &str = "temp_ghost_1025";
const TEMP_GHOST_REL: &str = "src/temp_ghost_1025.rs";
const TEMP_GHOST_SOURCE: &str = "pub fn temp_ghost_1025() -> u32 {\n    1025\n}";

fn checkout_load_log_count(logs: &Arc<Mutex<Vec<u8>>>) -> usize {
    let guard = logs.lock().expect("checkout load log lock");
    let text = String::from_utf8_lossy(&guard);
    text.lines()
        .filter(|line| {
            line.contains(SECONDARY_NAME)
                && (line.contains("LiveIndex::load starting at")
                    || line.contains("LiveIndex::build_reload_data starting at"))
        })
        .count()
}

fn recv_bounded_result<T>(
    rx: &mpsc::Receiver<T>,
    timeout: Duration,
    label: &str,
) -> Result<T, String> {
    match rx.recv_timeout(timeout) {
        Ok(value) => Ok(value),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err(format!("{label}: no result within {timeout:?}"))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(format!("{label}: result channel closed without a result"))
        }
    }
}

fn assert_symbol_source_in(
    value: &Value,
    acceptable: &[String],
    label: &str,
) -> Result<(), String> {
    let rows = value
        .as_array()
        .ok_or_else(|| format!("{label}: expected get_symbol row array, got {value}"))?;
    let row = rows
        .first()
        .ok_or_else(|| format!("{label}: get_symbol returned no rows: {value}"))?;
    if !row["refusal"].is_null() {
        return Err(format!("{label}: get_symbol refused: {row}"));
    }
    match row["source"].as_str() {
        Some(source) if acceptable.iter().any(|candidate| candidate == source) => Ok(()),
        Some(source) => Err(format!(
            "{label}: wrong source {source:?}, acceptable {acceptable:?}"
        )),
        None => Err(format!("{label}: get_symbol row has no source: {row}")),
    }
}

fn read_secondary_search_symbols(
    backend: &LocalCodeBackend,
    secondary_src: &Path,
    query: &str,
) -> Result<Value, String> {
    let kwargs = json!({
        "query": query,
        "path_prefix": secondary_src.to_string_lossy(),
    })
    .as_object()
    .cloned()
    .expect("search_symbols kwargs object");
    backend
        .execute_op_with_completeness(CodeReadOp::SearchSymbols, kwargs, &BTreeSet::new())
        .map(|result| result.value)
        .map_err(|error| format!("{}: {}", error.kind, error.message))
}

fn spawn_captured_symbol_reader(
    home_index: SharedIndex,
    home: PathBuf,
    cache: Arc<SharedCheckoutCache>,
    path: PathBuf,
    name: &'static str,
    logs: Arc<Mutex<Vec<u8>>>,
) -> (
    std::thread::JoinHandle<()>,
    mpsc::Receiver<Result<Value, String>>,
) {
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let backend = test_reader_backend(&home_index, &home, cache);
        let result = with_info_capture(&logs, || read_secondary_symbol(&backend, &path, name));
        let _ = tx.send(result);
    });
    (handle, rx)
}

#[test]
fn reader_arriving_while_older_scan_is_held_never_uses_that_flight_result() {
    let _serial = serial_guard();
    let fx = fixture_with_secondary_source_files(4);
    fx.clean_secondary_state();
    let home_index = LiveIndex::load(&fx.home).expect("load home index");
    let cache = Arc::new(SharedCheckoutCache::new());
    let canonical_secondary =
        dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
    let mut failures = Vec::new();

    // Holds 0 and 1 pause the older flight's two scans. Hold 2 pauses the
    // newer flight's first scan, so its in-place reload of the shared index
    // cannot start until the older leader's read has returned (#1107).
    let holds: Vec<_> = (0..3)
        .map(|_| arm_hold_next_checkout_scan_for_test(&canonical_secondary))
        .collect();
    let leader_home = fx.home.clone();
    let leader_index = Arc::clone(&home_index);
    let leader_cache = Arc::clone(&cache);
    let leader_anchor = fx.secondary.join("src/anchor.rs");
    let (leader_tx, leader_rx) = mpsc::channel();
    let leader_handle = std::thread::spawn(move || {
        let backend = test_reader_backend(&leader_index, &leader_home, leader_cache);
        let _ = leader_tx.send(read_secondary_symbol(
            &backend,
            &leader_anchor,
            SECONDARY_ANCHOR_FN,
        ));
    });

    if holds[0].wait_until_scan_finished(Duration::from_secs(20)) {
        holds[0].release();
    } else {
        failures.push("older flight did not reach its pre-load scan hold".to_string());
        holds[0].release();
    }

    let (second_tx, second_rx) = mpsc::channel();
    let (second_started_tx, second_started_rx) = mpsc::channel();
    let mut second_handle = None;
    if holds[1].wait_until_scan_finished(Duration::from_secs(20)) {
        write_anchor_version(&fx, "2025");
        let second_home = fx.home.clone();
        let second_index = Arc::clone(&home_index);
        let second_cache = Arc::clone(&cache);
        let second_anchor = fx.secondary.join("src/anchor.rs");
        let handle = std::thread::spawn(move || {
            let backend = test_reader_backend(&second_index, &second_home, second_cache);
            let _ = second_started_tx.send(());
            let _ = second_tx.send(read_secondary_symbol(
                &backend,
                &second_anchor,
                SECONDARY_ANCHOR_FN,
            ));
        });
        second_handle = Some(handle);
        if second_started_rx
            .recv_timeout(Duration::from_secs(5))
            .is_err()
        {
            failures.push("newer reader did not start while older scan was held".to_string());
        }
        std::thread::sleep(Duration::from_millis(150));
        holds[1].release();
    } else {
        failures.push("older flight did not reach its post-load scan hold".to_string());
        holds[1].release();
    }
    for hold in &holds[..2] {
        hold.release();
    }

    match recv_bounded_result(
        &leader_rx,
        Duration::from_secs(30),
        "older held flight leader",
    ) {
        Ok(Ok(value)) => {
            if let Err(error) =
                assert_symbol_source(&value, SECONDARY_ANCHOR_SOURCE, "older held leader read")
            {
                failures.push(error);
            }
        }
        Ok(Err(error)) => failures.push(format!("older held leader failed: {error}")),
        Err(error) => failures.push(error),
    }
    let _ = leader_handle.join();
    holds[2].release();

    if let Some(handle) = second_handle {
        match recv_bounded_result(
            &second_rx,
            Duration::from_secs(30),
            "reader arriving while older scan held",
        ) {
            Ok(Ok(value)) => {
                if let Err(error) = assert_symbol_source(
                    &value,
                    &anchor_version_source("2025"),
                    "newer reader after held older scan",
                ) {
                    failures.push(error);
                }
            }
            Ok(Err(error)) => failures.push(format!("newer reader failed: {error}")),
            Err(error) => failures.push(error),
        }
        let _ = handle.join();
    }

    assert!(
        failures.is_empty(),
        "#1042 T1 older-flight result isolation failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn injected_panic_and_load_error_release_all_waiters_bounded() {
    let _serial = serial_guard();
    let mut failures = Vec::new();

    // Part 1: an injected panic in the leader. Every concurrent reader must
    // finish within a bound (no hang), and a later read must recover.
    {
        let fx = fixture_with_secondary_source_files(4);
        fx.clean_secondary_state();
        let home_index = LiveIndex::load(&fx.home).expect("load home index");
        let cache = Arc::new(SharedCheckoutCache::new());
        let canonical_secondary =
            dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
        panic_next_checkout_flight_leader_for_test(&canonical_secondary);
        let barrier = Arc::new(Barrier::new(3));
        let (tx, rx) = mpsc::channel();
        let mut handles = Vec::new();
        for index in 0..3usize {
            let tx = tx.clone();
            let barrier = Arc::clone(&barrier);
            let reader_index = Arc::clone(&home_index);
            let reader_home = fx.home.clone();
            let reader_cache = Arc::clone(&cache);
            let reader_anchor = fx.secondary.join("src/anchor.rs");
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let backend = test_reader_backend(&reader_index, &reader_home, reader_cache);
                    read_secondary_symbol(&backend, &reader_anchor, SECONDARY_ANCHOR_FN)
                }))
                .unwrap_or_else(|_| Err("injected checkout flight leader panic".to_owned()));
                let _ = tx.send((index, result));
            }));
        }
        drop(tx);
        match collect_reader_results(&rx, 3, Duration::from_secs(30)) {
            Ok(results) => {
                for handle in handles {
                    let _ = handle.join();
                }
                for (index, result) in results {
                    match result {
                        Ok(value) => {
                            if let Err(error) = assert_symbol_source(
                                &value,
                                SECONDARY_ANCHOR_SOURCE,
                                &format!("panic-flight reader {index}"),
                            ) {
                                failures.push(error);
                            }
                        }
                        Err(_refusal_or_panic) => {}
                    }
                }
            }
            Err(error) => failures.push(format!(
                "concurrent readers after injected leader panic did not all finish bounded: {error}"
            )),
        }
        match run_reader_bounded(
            Arc::clone(&home_index),
            fx.home.clone(),
            Arc::clone(&cache),
            fx.secondary.join("src/anchor.rs"),
            SECONDARY_ANCHOR_FN,
            Duration::from_secs(20),
        ) {
            Ok(Ok(value)) => {
                if let Err(error) = assert_symbol_source(
                    &value,
                    SECONDARY_ANCHOR_SOURCE,
                    "read after injected leader panic",
                ) {
                    failures.push(error);
                }
            }
            Ok(Err(error)) => failures.push(format!(
                "read after injected leader panic failed instead of recovering: {error}"
            )),
            Err(error) => failures.push(format!(
                "read after injected leader panic hung instead of recovering: {error}"
            )),
        }
    }

    // Part 2: an injected load error while the leader is held and waiters have
    // joined its flight. Moving the root away makes LocalCodeBackend::open fail
    // deterministically; every waiter must be released with a refusal.
    {
        let fx = fixture_with_secondary_source_files(4);
        fx.clean_secondary_state();
        let home_index = LiveIndex::load(&fx.home).expect("load home index");
        let cache = Arc::new(SharedCheckoutCache::new());
        let canonical_secondary =
            dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
        let hold = arm_hold_next_checkout_scan_for_test(&canonical_secondary);
        let (tx, rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let mut handles = Vec::new();

        {
            let tx = tx.clone();
            let reader_index = Arc::clone(&home_index);
            let reader_home = fx.home.clone();
            let reader_cache = Arc::clone(&cache);
            let reader_anchor = fx.secondary.join("src/anchor.rs");
            handles.push(std::thread::spawn(move || {
                let backend = test_reader_backend(&reader_index, &reader_home, reader_cache);
                let result = read_secondary_symbol(&backend, &reader_anchor, SECONDARY_ANCHOR_FN);
                let _ = tx.send((0usize, result));
            }));
        }

        if !hold.wait_until_scan_finished(Duration::from_secs(20)) {
            failures.push("load-error leader did not reach its scan hold".to_string());
            hold.release();
            drop(tx);
            let _ = rx.recv_timeout(Duration::from_secs(10));
            for handle in handles {
                let _ = handle.join();
            }
        } else {
            for index in 1..3usize {
                let tx = tx.clone();
                let started_tx = started_tx.clone();
                let reader_index = Arc::clone(&home_index);
                let reader_home = fx.home.clone();
                let reader_cache = Arc::clone(&cache);
                let reader_anchor = fx.secondary.join("src/anchor.rs");
                handles.push(std::thread::spawn(move || {
                    let _ = started_tx.send(index);
                    let backend = test_reader_backend(&reader_index, &reader_home, reader_cache);
                    let result =
                        read_secondary_symbol(&backend, &reader_anchor, SECONDARY_ANCHOR_FN);
                    let _ = tx.send((index, result));
                }));
            }
            for _ in 0..2 {
                if started_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                    failures.push("load-error waiter did not start".to_string());
                }
            }
            std::thread::sleep(Duration::from_millis(250));
            let moved = fx
                .secondary
                .with_file_name("secondary_moved_for_load_error_1025");
            let renamed = match std::fs::rename(&fx.secondary, &moved) {
                Ok(()) => true,
                Err(error) => {
                    failures.push(format!(
                        "could not move secondary root to inject load failure: {error}"
                    ));
                    false
                }
            };
            hold.release();
            drop(tx);
            match collect_reader_results(&rx, 3, Duration::from_secs(30)) {
                Ok(results) => {
                    for handle in handles {
                        let _ = handle.join();
                    }
                    for (index, result) in results {
                        if let Ok(value) = result {
                            failures.push(format!(
                                "load-error reader {index} answered instead of refusing: {value}"
                            ));
                        }
                    }
                }
                Err(error) => failures.push(format!(
                    "readers after injected load error did not all finish bounded: {error}"
                )),
            }
            if renamed {
                match std::fs::rename(&moved, &fx.secondary) {
                    Ok(()) => {
                        match run_reader_bounded(
                            Arc::clone(&home_index),
                            fx.home.clone(),
                            Arc::clone(&cache),
                            fx.secondary.join("src/anchor.rs"),
                            SECONDARY_ANCHOR_FN,
                            Duration::from_secs(20),
                        ) {
                            Ok(Ok(value)) => {
                                if let Err(error) = assert_symbol_source(
                                    &value,
                                    SECONDARY_ANCHOR_SOURCE,
                                    "read after injected load error",
                                ) {
                                    failures.push(error);
                                }
                            }
                            Ok(Err(error)) => failures.push(format!(
                                "read after injected load error failed instead of recovering: {error}"
                            )),
                            Err(error) => failures.push(format!(
                                "read after injected load error hung instead of recovering: {error}"
                            )),
                        }
                    }
                    Err(error) => failures.push(format!(
                        "could not restore secondary root after load-error injection: {error}"
                    )),
                }
            }
        }
    }

    assert!(
        failures.is_empty(),
        "#1042 T3 leader failure waiter-release failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn edits_during_every_scan_answer_with_at_most_one_own_load_per_reader() {
    let _serial = serial_guard();
    let fx = fixture_with_secondary_source_files(4);
    fx.clean_secondary_state();
    let home_index = LiveIndex::load(&fx.home).expect("load home index");
    let cache = Arc::new(SharedCheckoutCache::new());
    let canonical_secondary =
        dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
    let mut failures = Vec::new();
    let holds: Vec<_> = (0..3)
        .map(|_| arm_hold_next_checkout_scan_for_test(&canonical_secondary))
        .collect();

    let leader_logs = Arc::new(Mutex::new(Vec::new()));
    let (leader_tx, leader_rx) = mpsc::channel();
    let leader_home = fx.home.clone();
    let leader_index = Arc::clone(&home_index);
    let leader_cache = Arc::clone(&cache);
    let leader_anchor = fx.secondary.join("src/anchor.rs");
    let leader_logs_thread = Arc::clone(&leader_logs);
    let leader_handle = std::thread::spawn(move || {
        let backend = test_reader_backend(&leader_index, &leader_home, leader_cache);
        let result = with_info_capture(&leader_logs_thread, || {
            read_secondary_symbol(&backend, &leader_anchor, SECONDARY_ANCHOR_FN)
        });
        let _ = leader_tx.send(result);
    });

    let reader2_logs = Arc::new(Mutex::new(Vec::new()));
    let (reader2_tx, reader2_rx) = mpsc::channel();
    let (reader2_started_tx, reader2_started_rx) = mpsc::channel();
    let mut reader2_handle = None;
    if holds[0].wait_until_scan_finished(Duration::from_secs(20)) {
        let reader2_home = fx.home.clone();
        let reader2_index = Arc::clone(&home_index);
        let reader2_cache = Arc::clone(&cache);
        let reader2_anchor = fx.secondary.join("src/anchor.rs");
        let reader2_logs_thread = Arc::clone(&reader2_logs);
        let handle = std::thread::spawn(move || {
            let backend = test_reader_backend(&reader2_index, &reader2_home, reader2_cache);
            let _ = reader2_started_tx.send(());
            let result = with_info_capture(&reader2_logs_thread, || {
                read_secondary_symbol(&backend, &reader2_anchor, SECONDARY_ANCHOR_FN)
            });
            let _ = reader2_tx.send(result);
        });
        reader2_handle = Some(handle);
        if reader2_started_rx
            .recv_timeout(Duration::from_secs(5))
            .is_err()
        {
            failures.push("second reader did not start while leader was held".to_string());
        }
        std::thread::sleep(Duration::from_millis(150));
        write_anchor_version(&fx, "11");
        holds[0].release();
    } else {
        failures.push("leader did not reach its first scan hold".to_string());
        holds[0].release();
    }

    if holds[1].wait_until_scan_finished(Duration::from_secs(20)) {
        write_anchor_version(&fx, "222");
        holds[1].release();
    } else {
        failures.push("leader or second reader did not reach scan hold 2".to_string());
        holds[1].release();
    }
    if holds[2].wait_until_scan_finished(Duration::from_secs(20)) {
        write_anchor_version(&fx, "3333");
        holds[2].release();
    } else {
        failures.push("reader did not reach scan hold 3".to_string());
        holds[2].release();
    }
    for hold in &holds {
        hold.release();
    }

    let acceptable_leader: Vec<String> = ["1025", "11", "222", "3333"]
        .iter()
        .map(|addend| anchor_version_source(addend))
        .collect();
    match recv_bounded_result(
        &leader_rx,
        Duration::from_secs(30),
        "leader edited during every scan",
    ) {
        Ok(Ok(value)) => {
            if let Err(error) = assert_symbol_source_in(
                &value,
                &acceptable_leader,
                "leader edited during every scan",
            ) {
                failures.push(error);
            }
        }
        Ok(Err(error)) => failures.push(format!(
            "leader refused after edits during every scan: {error}"
        )),
        Err(error) => failures.push(error),
    }
    let _ = leader_handle.join();

    if let Some(handle) = reader2_handle {
        match recv_bounded_result(
            &reader2_rx,
            Duration::from_secs(30),
            "second reader edited during every scan",
        ) {
            Ok(Ok(value)) => {
                if let Err(error) = assert_symbol_source(
                    &value,
                    &anchor_version_source("3333"),
                    "second reader after edits during every scan",
                ) {
                    failures.push(error);
                }
            }
            Ok(Err(error)) => failures.push(format!(
                "second reader refused after edits during every scan: {error}"
            )),
            Err(error) => failures.push(error),
        }
        let _ = handle.join();
    }

    let leader_loads = checkout_load_log_count(&leader_logs);
    if leader_loads > 1 {
        failures.push(format!(
            "leader needed {leader_loads} own loads while every scan was edited, expected at most 1"
        ));
    }
    let reader2_loads = checkout_load_log_count(&reader2_logs);
    if reader2_loads > 1 {
        failures.push(format!(
            "second reader needed {reader2_loads} own loads while every scan was edited, expected at most 1"
        ));
    }

    assert!(
        failures.is_empty(),
        "#1042 T4 edit-during-every-scan load-bound failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn concurrent_readers_on_unchanged_tree_one_load_then_later_read_zero() {
    let _serial = serial_guard();
    let fx = fixture_with_secondary_source_files(4);
    fx.clean_secondary_state();
    let home_index = LiveIndex::load(&fx.home).expect("load home index");
    let cache = Arc::new(SharedCheckoutCache::new());
    let mut failures = Vec::new();
    let barrier = Arc::new(Barrier::new(4));
    let (tx, rx) = mpsc::channel();
    let mut captures = Vec::new();
    let mut handles = Vec::new();
    for index in 0..4usize {
        let logs = Arc::new(Mutex::new(Vec::new()));
        captures.push(Arc::clone(&logs));
        let tx = tx.clone();
        let barrier = Arc::clone(&barrier);
        let reader_index = Arc::clone(&home_index);
        let reader_home = fx.home.clone();
        let reader_cache = Arc::clone(&cache);
        let reader_anchor = fx.secondary.join("src/anchor.rs");
        handles.push(std::thread::spawn(move || {
            let backend = test_reader_backend(&reader_index, &reader_home, reader_cache);
            barrier.wait();
            let result = with_info_capture(&logs, || {
                read_secondary_symbol(&backend, &reader_anchor, SECONDARY_ANCHOR_FN)
            });
            let _ = tx.send((index, result));
        }));
    }
    drop(tx);
    match collect_reader_results(&rx, 4, Duration::from_secs(30)) {
        Ok(results) => {
            for handle in handles {
                let _ = handle.join();
            }
            for (index, result) in results {
                match result {
                    Ok(value) => {
                        if let Err(error) = assert_symbol_source(
                            &value,
                            SECONDARY_ANCHOR_SOURCE,
                            &format!("unchanged-tree concurrent reader {index}"),
                        ) {
                            failures.push(error);
                        }
                    }
                    Err(error) => failures.push(format!(
                        "unchanged-tree concurrent reader {index} failed: {error}"
                    )),
                }
            }
        }
        Err(error) => failures.push(format!(
            "unchanged-tree concurrent readers did not all finish bounded: {error}"
        )),
    }
    let total_loads: usize = captures.iter().map(checkout_load_log_count).sum::<usize>();
    if total_loads != 1 {
        failures.push(format!(
            "four concurrent readers on an unchanged tree used {total_loads} loads, expected 1"
        ));
    }

    let later_logs = Arc::new(Mutex::new(Vec::new()));
    let later_backend = test_reader_backend(&home_index, &fx.home, Arc::clone(&cache));
    let later_result = with_info_capture(&later_logs, || {
        read_secondary_symbol(
            &later_backend,
            &fx.secondary.join("src/anchor.rs"),
            SECONDARY_ANCHOR_FN,
        )
    });
    match later_result {
        Ok(value) => {
            if let Err(error) = assert_symbol_source(
                &value,
                SECONDARY_ANCHOR_SOURCE,
                "later read on unchanged tree",
            ) {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("later read on unchanged tree failed: {error}")),
    }
    let later_loads = checkout_load_log_count(&later_logs);
    if later_loads != 0 {
        failures.push(format!(
            "later read on an unchanged tree used {later_loads} loads, expected 0"
        ));
    }

    assert!(
        failures.is_empty(),
        "#1042 T5 unchanged-tree load-count failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn named_file_bytes_changed_after_publish_force_one_load_and_changes_during_load_still_answer() {
    let _serial = serial_guard();
    let mut failures = Vec::new();

    // Part A: named file's bytes change while a cached slot is being reused.
    // The answer-byte check forces exactly one reload, and the answer matches disk.
    {
        let fx = fixture_with_secondary_source_files(4);
        fx.clean_secondary_state();
        let home_index = LiveIndex::load(&fx.home).expect("load home index");
        let cache = Arc::new(SharedCheckoutCache::new());
        let canonical_secondary =
            dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
        let anchor_path = fx.secondary.join("src/anchor.rs");
        let prime = test_reader_backend(&home_index, &fx.home, Arc::clone(&cache));
        match read_secondary_symbol(&prime, &anchor_path, SECONDARY_ANCHOR_FN) {
            Ok(value) => {
                if let Err(error) = assert_symbol_source(
                    &value,
                    SECONDARY_ANCHOR_SOURCE,
                    "prime for mismatched reuse",
                ) {
                    failures.push(error);
                }
            }
            Err(error) => failures.push(format!("prime for mismatched reuse failed: {error}")),
        }

        let hold = arm_hold_next_checkout_scan_for_test(&canonical_secondary);
        let logs = Arc::new(Mutex::new(Vec::new()));
        let (handle, rx) = spawn_captured_symbol_reader(
            Arc::clone(&home_index),
            fx.home.clone(),
            Arc::clone(&cache),
            anchor_path,
            SECONDARY_ANCHOR_FN,
            Arc::clone(&logs),
        );
        if hold.wait_until_scan_finished(Duration::from_secs(20)) {
            write_anchor_version(&fx, "2025");
            hold.release();
        } else {
            failures.push("reused-checkout scan did not reach its hold".to_string());
            hold.release();
        }
        match recv_bounded_result(
            &rx,
            Duration::from_secs(30),
            "reused checkout with changed named file bytes",
        ) {
            Ok(Ok(value)) => {
                if let Err(error) = assert_symbol_source(
                    &value,
                    &anchor_version_source("2025"),
                    "reused checkout with changed named file bytes",
                ) {
                    failures.push(error);
                }
            }
            Ok(Err(error)) => failures.push(format!(
                "reused checkout with changed named file bytes failed: {error}"
            )),
            Err(error) => failures.push(error),
        }
        let _ = handle.join();
        let loads = checkout_load_log_count(&logs);
        if loads != 1 {
            failures.push(format!(
                "reused checkout with changed named file bytes used {loads} forced loads, expected exactly 1"
            ));
        }
    }

    // Part B: named file changes during the load and again before the answer
    // check. The read must still answer (no refusal) and leave the slot
    // unverified so the next read sees the last edit.
    {
        let fx = fixture_with_secondary_source_files(4);
        fx.clean_secondary_state();
        let home_index = LiveIndex::load(&fx.home).expect("load home index");
        let cache = Arc::new(SharedCheckoutCache::new());
        let canonical_secondary =
            dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
        let anchor_path = fx.secondary.join("src/anchor.rs");
        let holds: Vec<_> = (0..2)
            .map(|_| arm_hold_next_checkout_scan_for_test(&canonical_secondary))
            .collect();
        let logs = Arc::new(Mutex::new(Vec::new()));
        let (handle, rx) = spawn_captured_symbol_reader(
            Arc::clone(&home_index),
            fx.home.clone(),
            Arc::clone(&cache),
            anchor_path.clone(),
            SECONDARY_ANCHOR_FN,
            Arc::clone(&logs),
        );
        if holds[0].wait_until_scan_finished(Duration::from_secs(20)) {
            write_anchor_version(&fx, "11");
            holds[0].release();
        } else {
            failures
                .push("changed-during-load reader did not reach pre-load scan hold".to_string());
            holds[0].release();
        }
        if holds[1].wait_until_scan_finished(Duration::from_secs(20)) {
            write_anchor_version(&fx, "222");
            holds[1].release();
        } else {
            failures
                .push("changed-during-load reader did not reach post-load scan hold".to_string());
            holds[1].release();
        }
        for hold in &holds {
            hold.release();
        }
        match recv_bounded_result(
            &rx,
            Duration::from_secs(30),
            "named file changed during load and again before check",
        ) {
            Ok(Ok(value)) => {
                let acceptable = vec![
                    anchor_version_source("11"),
                    anchor_version_source("222"),
                ];
                if let Err(error) = assert_symbol_source_in(
                    &value,
                    &acceptable,
                    "named file changed during load and again before check",
                ) {
                    failures.push(error);
                }
            }
            Ok(Err(error)) => failures.push(format!(
                "read was refused when named file changed during load and again before check: {error}"
            )),
            Err(error) => failures.push(error),
        }
        let _ = handle.join();
        let loads = checkout_load_log_count(&logs);
        if loads != 1 {
            failures.push(format!(
                "fresh-load read with changed named file bytes used {loads} loads, expected exactly 1"
            ));
        }
        match run_reader_bounded(
            Arc::clone(&home_index),
            fx.home.clone(),
            Arc::clone(&cache),
            anchor_path,
            SECONDARY_ANCHOR_FN,
            Duration::from_secs(20),
        ) {
            Ok(Ok(value)) => {
                if let Err(error) = assert_symbol_source(
                    &value,
                    &anchor_version_source("222"),
                    "next read after named file changed during load",
                ) {
                    failures.push(error);
                }
            }
            Ok(Err(error)) => failures.push(format!(
                "next read after named file changed during load failed: {error}"
            )),
            Err(error) => failures.push(error),
        }
    }

    assert!(
        failures.is_empty(),
        "#1042 T6 named-file byte-check failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn forced_reader_does_not_consume_fingerprint_only_flight() {
    let _serial = serial_guard();
    let fx = fixture_with_secondary_source_files(4);
    fx.clean_secondary_state();
    let home_index = LiveIndex::load(&fx.home).expect("load home index");
    let cache = Arc::new(SharedCheckoutCache::new());
    let canonical_secondary =
        dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
    let mut failures = Vec::new();
    let anchor_path = fx.secondary.join("src/anchor.rs");
    let bulk_path = fx.secondary.join("src/bulk_000.rs");

    // Backend A keeps a cached secondary backend across two reads so the second
    // read skips acquire and hits the answer-byte check directly.
    let backend_a = test_reader_backend(&home_index, &fx.home, Arc::clone(&cache));
    match read_secondary_symbol(&backend_a, &anchor_path, SECONDARY_ANCHOR_FN) {
        Ok(value) => {
            if let Err(error) = assert_symbol_source(
                &value,
                SECONDARY_ANCHOR_SOURCE,
                "prime read for fingerprint-only flight",
            ) {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("prime read failed: {error}")),
    }

    let hold = arm_hold_next_checkout_scan_for_test(&canonical_secondary);
    let b_logs = Arc::new(Mutex::new(Vec::new()));
    let (b_handle, b_rx) = spawn_captured_symbol_reader(
        Arc::clone(&home_index),
        fx.home.clone(),
        Arc::clone(&cache),
        bulk_path,
        "bulk_fn_00000",
        Arc::clone(&b_logs),
    );

    let a_logs = Arc::new(Mutex::new(Vec::new()));
    let (a_tx, a_rx) = mpsc::channel();
    let mut a_handle = None;
    if hold.wait_until_scan_finished(Duration::from_secs(20)) {
        write_anchor_version(&fx, "2025");
        let a_logs_thread = Arc::clone(&a_logs);
        let a_anchor = anchor_path.clone();
        let handle = std::thread::spawn(move || {
            let result = with_info_capture(&a_logs_thread, || {
                read_secondary_symbol(&backend_a, &a_anchor, SECONDARY_ANCHOR_FN)
            });
            let _ = a_tx.send(result);
        });
        a_handle = Some(handle);
        std::thread::sleep(Duration::from_millis(150));
        hold.release();
    } else {
        failures.push("fingerprint-only flight did not reach its scan hold".to_string());
        hold.release();
    }
    hold.release();

    match recv_bounded_result(&b_rx, Duration::from_secs(30), "fingerprint-only B reader") {
        Ok(Ok(value)) => {
            let source = value
                .as_array()
                .and_then(|rows| rows.first())
                .and_then(|row| row["source"].as_str())
                .unwrap_or_default();
            if !source.contains("pub fn bulk_fn_00000()") {
                failures.push(format!(
                    "fingerprint-only B reader returned unexpected bulk source: {value}"
                ));
            }
        }
        Ok(Err(error)) => failures.push(format!("fingerprint-only B reader failed: {error}")),
        Err(error) => failures.push(error),
    }
    let _ = b_handle.join();

    if let Some(handle) = a_handle {
        match recv_bounded_result(&a_rx, Duration::from_secs(30), "forced A reader") {
            Ok(Ok(value)) => {
                if let Err(error) = assert_symbol_source(
                    &value,
                    &anchor_version_source("2025"),
                    "forced reader after fingerprint-only flight",
                ) {
                    failures.push(error);
                }
            }
            Ok(Err(error)) => failures.push(format!("forced reader failed: {error}")),
            Err(error) => failures.push(error),
        }
        let _ = handle.join();
        let a_loads = checkout_load_log_count(&a_logs);
        if a_loads != 1 {
            failures.push(format!(
                "forced reader used {a_loads} loads, expected exactly 1"
            ));
        }
    }
    let b_loads = checkout_load_log_count(&b_logs);
    if b_loads != 0 {
        failures.push(format!(
            "fingerprint-only flight leader used {b_loads} loads, expected 0"
        ));
    }

    assert!(
        failures.is_empty(),
        "#1042 T7 forced-reader flight-consumption failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn root_replaced_during_load_is_still_refused() {
    let _serial = serial_guard();
    let fx = fixture_with_secondary_source_files(4);
    fx.clean_secondary_state();
    let home_index = LiveIndex::load(&fx.home).expect("load home index");
    let cache = Arc::new(SharedCheckoutCache::new());
    let canonical_secondary =
        dunce::canonicalize(&fx.secondary).expect("canonical secondary checkout");
    let mut failures = Vec::new();
    let holds: Vec<_> = (0..2)
        .map(|_| arm_hold_next_checkout_scan_for_test(&canonical_secondary))
        .collect();
    let (tx, rx) = mpsc::channel();
    let reader_home = fx.home.clone();
    let reader_index = Arc::clone(&home_index);
    let reader_cache = Arc::clone(&cache);
    let reader_anchor = fx.secondary.join("src/anchor.rs");
    let handle = std::thread::spawn(move || {
        let backend = test_reader_backend(&reader_index, &reader_home, reader_cache);
        let _ = tx.send(read_secondary_symbol(
            &backend,
            &reader_anchor,
            SECONDARY_ANCHOR_FN,
        ));
    });

    let mut root_replaced = false;
    if holds[0].wait_until_scan_finished(Duration::from_secs(20)) {
        holds[0].release();
        if holds[1].wait_until_scan_finished(Duration::from_secs(20)) {
            let moved = fx
                .secondary
                .with_file_name("secondary_moved_root_replace_1025");
            match std::fs::rename(&fx.secondary, &moved) {
                Ok(()) => {
                    let created = std::fs::create_dir_all(fx.secondary.join("src"));
                    if let Err(error) = created {
                        failures.push(format!(
                            "could not create replacement root during load: {error}"
                        ));
                    } else {
                        write_file(
                            &fx.secondary,
                            "src/anchor.rs",
                            &format!("{}\n", anchor_version_source("9999")),
                        );
                        root_replaced = true;
                    }
                }
                Err(error) => failures.push(format!(
                    "could not replace secondary root during load: {error}"
                )),
            }
            holds[1].release();
        } else {
            failures.push("root-replacement flight did not reach post-load scan hold".to_string());
            holds[1].release();
        }
    } else {
        failures.push("root-replacement flight did not reach pre-load scan hold".to_string());
        holds[0].release();
        holds[1].release();
    }
    for hold in &holds {
        hold.release();
    }

    match recv_bounded_result(&rx, Duration::from_secs(30), "root replaced during load") {
        Ok(Ok(value)) => {
            if root_replaced {
                failures.push(format!(
                    "root replaced during load returned a source instead of a refusal: {value}"
                ));
            }
        }
        Ok(Err(error)) => {
            if root_replaced && !error.contains("The checkout root changed during read admission") {
                failures.push(format!(
                    "root replaced during load refused with unexpected error: {error}"
                ));
            }
        }
        Err(error) => failures.push(error),
    }
    let _ = handle.join();

    assert!(
        failures.is_empty(),
        "#1042 T8 root-replacement failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn evicted_checkout_forced_refresh_returns_disk_bytes() {
    let _serial = serial_guard();
    let fx = fixture_with_secondary_source_files(4);
    fx.clean_secondary_state();
    let home_index = LiveIndex::load(&fx.home).expect("load home index");
    let cache = Arc::new(SharedCheckoutCache::new());
    let mut failures = Vec::new();
    let anchor_path = fx.secondary.join("src/anchor.rs");

    // One long-lived backend wrapper, like one Code Mode script/session, keeps
    // its per-root checkout backend while the shared cache evicts B's slot.
    let backend = test_reader_backend(&home_index, &fx.home, Arc::clone(&cache));
    match read_secondary_symbol(&backend, &anchor_path, SECONDARY_ANCHOR_FN) {
        Ok(value) => {
            if let Err(error) = assert_symbol_source(
                &value,
                SECONDARY_ANCHOR_SOURCE,
                "evicted checkout prime read",
            ) {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!("evicted checkout prime read failed: {error}")),
    }

    // Read more distinct checkout roots than MAX_SHARED_READ_CHECKOUTS (4) so
    // the LRU cache must evict B's slot while the wrapper still holds its old
    // cached index.
    let base_root = fx
        .home
        .parent()
        .expect("fixture base parent for eviction checkouts");
    for index in 0..5usize {
        let extra_root = base_root.join(format!("eviction_checkout_{index}_1025"));
        let symbol = format!("eviction_symbol_{index}_1025");
        let source = format!("pub fn {symbol}() -> u32 {{\n    {}\n}}", index + 1);
        write_file(&extra_root, "src/evict.rs", &format!("{source}\n"));
        init_git_commit(&extra_root);
        match read_secondary_symbol(&backend, &extra_root.join("src/evict.rs"), &symbol) {
            Ok(value) => {
                if let Err(error) = assert_symbol_source(
                    &value,
                    &source,
                    &format!("eviction checkout {index} read"),
                ) {
                    failures.push(error);
                }
            }
            Err(error) => failures.push(format!("eviction checkout {index} read failed: {error}")),
        }
    }

    // Rewrite B on disk only after its shared cache slot was evicted.
    write_anchor_version(&fx, "2025");
    let expected = anchor_version_source("2025");
    match std::fs::read_to_string(&anchor_path) {
        Ok(disk) => {
            if !disk.contains(&expected) {
                failures.push(format!(
                    "precondition: rewritten anchor on disk does not contain expected source; disk={disk:?} expected={expected:?}"
                ));
            }
        }
        Err(error) => failures.push(format!(
            "precondition: read rewritten anchor from disk failed: {error}"
        )),
    }

    match read_secondary_symbol(&backend, &anchor_path, SECONDARY_ANCHOR_FN) {
        Ok(value) => {
            if let Err(error) = assert_symbol_source(
                &value,
                &expected,
                "evicted checkout first read after rewrite",
            ) {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!(
            "evicted checkout first read after rewrite refused or failed: {error}"
        )),
    }

    match read_secondary_symbol(&backend, &anchor_path, SECONDARY_ANCHOR_FN) {
        Ok(value) => {
            if let Err(error) = assert_symbol_source(
                &value,
                &expected,
                "evicted checkout follow-up read after rewrite",
            ) {
                failures.push(error);
            }
        }
        Err(error) => failures.push(format!(
            "evicted checkout follow-up read after rewrite refused or failed: {error}"
        )),
    }

    assert!(
        failures.is_empty(),
        "#1042 evicted-checkout forced-refresh failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

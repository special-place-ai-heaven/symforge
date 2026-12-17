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

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use symforge::domain::{RootResolution, StatePlacement};
use symforge::live_index::{LiveIndex, persist};
use tempfile::TempDir;

const HOME_MARKER_FN: &str = "home_marker_1025";
const HOME_MARKER_SOURCE: &str =
    "pub fn home_marker_1025() -> &'static str {\n    \"home_only_1025\"\n}";
const SECONDARY_ANCHOR_FN: &str = "secondary_anchor_1025";
const SECONDARY_ANCHOR_SOURCE: &str =
    "pub fn secondary_anchor_1025(value: u32) -> u32 {\n    value + 1025\n}";
const SECONDARY_CALLER_TEXT: &str = "    secondary_anchor_1025(7) + 1";
const SECONDARY_NAME: &str = "secondary_checkout_1025";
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
        let control_home = TempDir::new().expect("private SYMFORGE_HOME");
        let mut child = symforge::process_util::hidden_command(env!("CARGO_BIN_EXE_symforge"))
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
            .env("SYMFORGE_WORKSPACE_ROOT", &fx.home)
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

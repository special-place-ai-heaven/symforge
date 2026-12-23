//! Issue #1115: on Windows a process-tree kill of the connector (for example
//! `taskkill /PID <connector> /T /F`) must not take the shared daemon with it.
//! The test is Windows-only because process-tree termination is a Windows
//! mechanism; the Unix spawn path is unchanged.

#![cfg(windows)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use symforge::process_util::hidden_command;
use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};

const SYMFORGE: &str = env!("CARGO_BIN_EXE_symforge");
const STARTUP_BOUND: Duration = Duration::from_secs(90);
const SURVIVAL_BOUND: Duration = Duration::from_secs(10);

/// The client exit wait of `init_integration`.
const CLIENT_EXIT_BOUND: Duration = Duration::from_secs(5);

/// Every test here holds this for its whole run. `cargo test` runs them as
/// threads of one process, and a process that one test starts would inherit the
/// handle another test has made inheritable.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Kills the connector tree and this home's daemon while armed (the pattern of
/// `daemon_job_breakaway`).
struct StartupGuard {
    home: PathBuf,
    connector_pid: u32,
    armed: bool,
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let _ = hidden_command("taskkill")
            .args(["/PID", &self.connector_pid.to_string(), "/T", "/F"])
            .output();
        if let Some(pid) = read_trimmed(&daemon_runtime_path(&self.home, "pid"))
            .and_then(|text| text.parse::<u32>().ok())
        {
            let _ = hidden_command("taskkill")
                .args(["/PID", &pid.to_string(), "/F"])
                .output();
        }
    }
}

struct IsolatedDaemon {
    child: Child,
    stdin: std::process::ChildStdin,
    replies: Receiver<String>,
    daemon_pid: u32,
    daemon_port: u16,
}

impl Drop for IsolatedDaemon {
    fn drop(&mut self) {
        // Stop the isolated daemon before removing its home. Never kill by
        // image name: another daemon may be the shared live one.
        let _ = hidden_command("taskkill")
            .args(["/PID", &self.daemon_pid.to_string(), "/F"])
            .output();
        let _ = hidden_command("taskkill")
            .args(["/PID", &self.child.id().to_string(), "/T", "/F"])
            .output();
        let _ = self.child.wait();
        // Its executable cannot be deleted while it still runs.
        let killed = Instant::now();
        while process_alive(self.daemon_pid) && killed.elapsed() < SURVIVAL_BOUND {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl IsolatedDaemon {
    fn call(&mut self, id: u64, tool: &str, arguments: serde_json::Value) -> serde_json::Value {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        });
        writeln!(self.stdin, "{request}").expect("write tool call");
        self.stdin.flush().expect("flush tool call");
        loop {
            let line = self
                .replies
                .recv_timeout(STARTUP_BOUND)
                .unwrap_or_else(|error| panic!("no reply to {tool}: {error}"));
            let reply: serde_json::Value = serde_json::from_str(&line).expect("JSON-RPC line");
            if reply["id"] == id {
                return reply["result"].clone();
            }
        }
    }
}

fn daemon_runtime_path(home: &Path, suffix: &str) -> PathBuf {
    home.join("daemon").join(format!("daemon.windows.{suffix}"))
}

fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn health_ok(port: u16) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let request =
        format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut response = Vec::new();
    if stream.read_to_end(&mut response).is_err() {
        return false;
    }
    let text = String::from_utf8_lossy(&response);
    text.contains(" 200 ") && text.contains("\"daemon_version\"")
}

fn process_alive(pid: u32) -> bool {
    let Ok(output) = hidden_command("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
}

fn connector_command(workspace: &Path, home: &Path) -> std::process::Command {
    connector_command_of(Path::new(SYMFORGE), workspace, home)
}

fn connector_command_of(program: &Path, workspace: &Path, home: &Path) -> std::process::Command {
    let mut command = hidden_command(program);
    command
        .current_dir(workspace)
        .env("RUST_LOG", "error")
        .env("SYMFORGE_HOME", home)
        .env("SYMFORGE_SURFACE", "code")
        .env_remove("SYMFORGE_NO_DAEMON")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    command
}

fn initialize_request() -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "daemon-spawn-tree", "version": "0.0.0" }
        }
    })
}

/// The pid and port of this home's daemon, once it answers.
fn wait_for_daemon(home: &Path) -> (u32, u16) {
    let started = Instant::now();
    let pid_path = daemon_runtime_path(home, "pid");
    let port_path = daemon_runtime_path(home, "port");
    let (daemon_pid, daemon_port) = loop {
        if let (Some(pid), Some(port)) = (
            read_trimmed(&pid_path).and_then(|text| text.parse::<u32>().ok()),
            read_trimmed(&port_path).and_then(|text| text.parse::<u16>().ok()),
        ) && health_ok(port)
        {
            break (pid, port);
        }
        assert!(
            started.elapsed() < STARTUP_BOUND,
            "isolated daemon did not become healthy within {STARTUP_BOUND:?} (elapsed {:?})",
            started.elapsed()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    eprintln!(
        "daemon_spawn_tree: daemon ready pid={daemon_pid} port={daemon_port} elapsed={:?} bound={STARTUP_BOUND:?}",
        started.elapsed()
    );
    (daemon_pid, daemon_port)
}

fn start_isolated_daemon(connector: &mut std::process::Command, home: &Path) -> IsolatedDaemon {
    let mut child = connector
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn isolated symforge connector");
    let mut startup_guard = StartupGuard {
        home: home.to_path_buf(),
        connector_pid: child.id(),
        armed: true,
    };
    let mut stdin = child.stdin.take().expect("connector stdin");
    let stdout = BufReader::new(child.stdout.take().expect("connector stdout"));
    let (reply, replies) = mpsc::channel();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if reply.send(line).is_err() {
                break;
            }
        }
    });
    writeln!(stdin, "{}", initialize_request()).expect("write initialize");
    stdin.flush().expect("flush initialize");
    let line = replies
        .recv_timeout(STARTUP_BOUND)
        .expect("read initialize response");
    assert!(
        line.contains("\"result\""),
        "initialize did not return a result: {line}"
    );

    let (daemon_pid, daemon_port) = wait_for_daemon(home);
    startup_guard.armed = false;
    IsolatedDaemon {
        child,
        stdin,
        replies,
        daemon_pid,
        daemon_port,
    }
}

/// Set or clear the inherit flag of a handle this process owns.
#[allow(unsafe_code)]
fn set_inheritable(raw: RawHandle, inheritable: bool) -> windows::core::Result<()> {
    let flags = if inheritable {
        HANDLE_FLAG_INHERIT
    } else {
        HANDLE_FLAGS(0)
    };
    // SAFETY: `raw` is a live handle of this process, borrowed for the call;
    // only its inherit flag changes.
    unsafe { SetHandleInformation(HANDLE(raw), HANDLE_FLAG_INHERIT.0, flags) }
}

/// What the harness gave this test process must not reach the connector.
fn keep_harness_handles_private() {
    for raw in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        if !raw.is_null() {
            let _ = set_inheritable(raw, false);
        }
    }
}

/// Reads `pipe` to its end on a thread and reports when the end came, so a held
/// pipe is a failed `recv_timeout` and never a hang.
fn watch_end(mut pipe: impl Read + Send + 'static) -> Receiver<Instant> {
    let (ended, end) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = pipe.read_to_end(&mut Vec::new());
        let _ = ended.send(Instant::now());
    });
    end
}

/// A connector with all three std pipes whose own daemon serves. The guard is
/// first, so it stops that daemon while the connector's pid is still held.
struct PipedClient {
    _guard: StartupGuard,
    _child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout_end: Receiver<Instant>,
    stderr_end: Receiver<Instant>,
    daemon_pid: u32,
}

/// `extra` is this process's copy of a handle the connector only inherits; it
/// is closed as soon as the connector exists.
fn start_piped_client(
    workspace: &Path,
    home: &Path,
    extra: Option<std::io::PipeWriter>,
) -> PipedClient {
    keep_harness_handles_private();
    let mut child = connector_command(workspace, home)
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn isolated symforge connector");
    drop(extra);
    let guard = StartupGuard {
        home: home.to_path_buf(),
        connector_pid: child.id(),
        armed: true,
    };
    let mut stdin = child.stdin.take().expect("connector stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("connector stdout"));
    let stderr_end = watch_end(child.stderr.take().expect("connector stderr"));
    let (answered, answer) = mpsc::channel();
    let (ended, stdout_end) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = stdout.read_line(&mut line);
        let _ = answered.send(line);
        let _ = stdout.read_to_end(&mut Vec::new());
        let _ = ended.send(Instant::now());
    });
    writeln!(stdin, "{}", initialize_request()).expect("write initialize");
    stdin.flush().expect("flush initialize");
    let line = answer
        .recv_timeout(STARTUP_BOUND)
        .expect("read initialize response");
    assert!(
        line.contains("\"result\""),
        "initialize did not return a result: {line}"
    );
    let (daemon_pid, _) = wait_for_daemon(home);
    PipedClient {
        _guard: guard,
        _child: child,
        stdin: Some(stdin),
        stdout_end,
        stderr_end,
        daemon_pid,
    }
}

impl PipedClient {
    /// Close stdin, as a finished caller does, and require both output pipes to
    /// end while the daemon lives on.
    fn close_and_expect_release(&mut self) {
        let daemon_pid = self.daemon_pid;
        assert!(
            process_alive(daemon_pid),
            "daemon {daemon_pid} must be alive before stdin closes"
        );
        drop(self.stdin.take());
        let deadline = Instant::now() + CLIENT_EXIT_BOUND;
        for (name, end) in [("stdout", &self.stdout_end), ("stderr", &self.stderr_end)] {
            assert!(
                end.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .is_ok(),
                "the closed client's {name} pipe is still held after {CLIENT_EXIT_BOUND:?}; its daemon is pid {daemon_pid}"
            );
        }
        assert!(
            process_alive(daemon_pid),
            "daemon {daemon_pid} must outlive its closed client"
        );
    }
}

fn private_project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().expect("temp root");
    let workspace = root.path().join("workspace");
    let home = root.path().join("home");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(workspace.join("main.rs"), "pub fn fixture() -> i32 { 1 }\n")
        .expect("fixture file");
    (root, workspace, home)
}

#[test]
fn process_tree_kill_of_connector_leaves_daemon_alive() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let root = tempfile::tempdir().expect("temp root");
    let workspace = root.path().join("workspace");
    let home = root.path().join("home");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(workspace.join("main.rs"), "pub fn fixture() -> i32 { 1 }\n")
        .expect("fixture file");

    let daemon = start_isolated_daemon(&mut connector_command(&workspace, &home), &home);
    assert!(
        process_alive(daemon.daemon_pid),
        "daemon {} must be alive before the tree kill",
        daemon.daemon_pid
    );

    let taskkill = hidden_command("taskkill")
        .args(["/PID", &daemon.child.id().to_string(), "/T", "/F"])
        .output()
        .expect("run taskkill /T on connector");
    assert!(
        taskkill.status.success(),
        "taskkill /T on the connector failed: {} {}",
        String::from_utf8_lossy(&taskkill.stdout),
        String::from_utf8_lossy(&taskkill.stderr)
    );

    let started = Instant::now();
    while !health_ok(daemon.daemon_port) {
        assert!(
            started.elapsed() < SURVIVAL_BOUND,
            "daemon pid {} stopped answering /health within {SURVIVAL_BOUND:?} after taskkill /T on the connector (elapsed {:?})",
            daemon.daemon_pid,
            started.elapsed()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        process_alive(daemon.daemon_pid),
        "daemon pid {} must survive taskkill /T of its connector",
        daemon.daemon_pid
    );
    eprintln!(
        "daemon_spawn_tree: daemon pid={} port={} answered after taskkill /T; health wait {:?} bound {SURVIVAL_BOUND:?}",
        daemon.daemon_pid,
        daemon.daemon_port,
        started.elapsed()
    );
}

#[test]
fn a_closed_client_releases_its_piped_output_while_its_daemon_lives() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let (_root, workspace, home) = private_project();
    let mut client = start_piped_client(&workspace, &home, None);
    client.close_and_expect_release();
}

/// A handle beyond the three std ones, which the client itself only inherited.
#[test]
fn a_closed_client_releases_an_extra_inherited_handle_while_its_daemon_lives() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let (_root, workspace, home) = private_project();
    let (read, write) = std::io::pipe().expect("extra pipe");
    set_inheritable(write.as_raw_handle(), true).expect("inheritable write end");
    let mut client = start_piped_client(&workspace, &home, Some(write));
    let extra_end = watch_end(read);
    let closed_at = Instant::now();
    client.close_and_expect_release();
    let ended = extra_end
        .recv_timeout((closed_at + CLIENT_EXIT_BOUND).saturating_duration_since(Instant::now()));
    assert!(
        ended.is_ok(),
        "the daemon holds an inherited handle: the extra pipe is still open after {CLIENT_EXIT_BOUND:?}"
    );
}

fn git(directory: &Path, args: &[&str]) {
    let output = hidden_command("git")
        .arg("-C")
        .arg(directory)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The relay gives the daemon no standard handles. It must still write its log
/// lines, serve a session, and run a child process: an edit into a linked
/// worktree makes it run `git worktree list` and read the answer.
#[test]
fn a_relayed_daemon_logs_serves_and_runs_git() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let (_root, workspace, home) = private_project();
    let linked = workspace.with_file_name("linked");
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["add", "."]);
    git(&workspace, &["commit", "-q", "-m", "seed"]);
    let linked_text = linked.to_str().expect("UTF-8 temp path");
    git(
        &workspace,
        &["worktree", "add", "-q", "-b", "linked", linked_text],
    );

    let mut daemon = start_isolated_daemon(
        connector_command(&workspace, &home)
            .env("RUST_LOG", "info")
            .env("SYMFORGE_SURFACE", "full")
            .env("SYMFORGE_AUTO_INDEX", "true")
            .env("SYMFORGE_WORKSPACE_ROOT", &workspace)
            .env_remove("SYMFORGE_TOOLS")
            .env_remove("SYMFORGE_WORKTREE_AWARE"),
        &home,
    );
    writeln!(
        daemon.stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .expect("write initialized");

    let served_by_daemon = |health: &serde_json::Value| {
        health["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("Runtime: mode=daemon_reused_session"))
    };
    let started = Instant::now();
    let mut id = 2;
    loop {
        let health = daemon.call(id, "health", serde_json::json!({}));
        id += 1;
        if served_by_daemon(&health)
            && health["_meta"]["symforge/project_evidence"]["index_state"] == "Ready"
        {
            break;
        }
        assert!(
            started.elapsed() < STARTUP_BOUND,
            "the daemon never served a ready index: {health}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let edited = daemon.call(
        id,
        "edit_within_symbol",
        serde_json::json!({
            "path": "main.rs",
            "name": "fixture",
            "old_text": "{ 1 }",
            "new_text": "{ 2 }",
            "working_directory": linked_text,
        }),
    );
    let written = std::fs::read_to_string(linked.join("main.rs")).expect("linked file");
    assert!(
        written.contains("{ 2 }"),
        "the daemon could not run git for the linked worktree: {edited}"
    );
    let health = daemon.call(id + 1, "health", serde_json::json!({}));
    assert!(
        served_by_daemon(&health),
        "the client served the edit itself, not the daemon: {health}"
    );
}

/// Beyond `MAX_PATH`, this test can start a program only through its `\\?\` path,
/// which `Command` passes on unchanged. The canonical root brings the prefix.
#[test]
fn a_daemon_starts_from_a_program_path_beyond_max_path() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let (root, workspace, home) = private_project();
    let mut folder = root.path().canonicalize().expect("prefixed temp root");
    while folder.as_os_str().len() <= 260 {
        folder.push("a-long-install-folder-name-of-forty-chars");
    }
    std::fs::create_dir_all(&folder).expect("long install folder");
    let program = folder.join("symforge.exe");
    std::fs::copy(SYMFORGE, &program).expect("copy symforge into the long folder");
    let version = hidden_command(&program)
        .arg("--version")
        .env("SYMFORGE_HOME", &home)
        .output();
    assert!(
        version.as_ref().is_ok_and(|output| output.status.success()),
        "this machine refuses a program path of {} characters, so it cannot check the daemon: {version:?}",
        program.as_os_str().len()
    );

    drop(start_isolated_daemon(
        &mut connector_command_of(&program, &workspace, &home),
        &home,
    ));
    root.close().expect("remove the long install folder");
}

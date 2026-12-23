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
use std::time::{Duration, Instant};

use symforge::process_util::hidden_command;
use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};

const STARTUP_BOUND: Duration = Duration::from_secs(90);
const SURVIVAL_BOUND: Duration = Duration::from_secs(10);

/// The client exit wait of `init_integration`.
const CLIENT_EXIT_BOUND: Duration = Duration::from_secs(5);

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
    _stdin: std::process::ChildStdin,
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
    let mut command = hidden_command(env!("CARGO_BIN_EXE_symforge"));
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

fn start_isolated_daemon(workspace: &Path, home: &Path) -> IsolatedDaemon {
    let mut child = connector_command(workspace, home)
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn isolated symforge connector");
    let mut startup_guard = StartupGuard {
        home: home.to_path_buf(),
        connector_pid: child.id(),
        armed: true,
    };
    let mut stdin = child.stdin.take().expect("connector stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("connector stdout"));
    writeln!(stdin, "{}", initialize_request()).expect("write initialize");
    stdin.flush().expect("flush initialize");
    let mut line = String::new();
    stdout
        .read_line(&mut line)
        .expect("read initialize response");
    assert!(
        line.contains("\"result\""),
        "initialize did not return a result: {line}"
    );

    let (daemon_pid, daemon_port) = wait_for_daemon(home);
    startup_guard.armed = false;
    IsolatedDaemon {
        child,
        _stdin: stdin,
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
    let root = tempfile::tempdir().expect("temp root");
    let workspace = root.path().join("workspace");
    let home = root.path().join("home");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(workspace.join("main.rs"), "pub fn fixture() -> i32 { 1 }\n")
        .expect("fixture file");

    let daemon = start_isolated_daemon(&workspace, &home);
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
    let (_root, workspace, home) = private_project();
    let mut client = start_piped_client(&workspace, &home, None);
    client.close_and_expect_release();
}

/// Ledger diagnostic only, never proof of a fix. Run it alone: while the write
/// end is inheritable here, any process this test process starts would get it.
#[test]
#[ignore = "diagnostic: does the daemon inherit an extra handle; run alone"]
fn diagnostic_extra_inheritable_handle_reaches_the_daemon() {
    let (_root, workspace, home) = private_project();
    let (read, write) = std::io::pipe().expect("extra pipe");
    set_inheritable(write.as_raw_handle(), true).expect("inheritable write end");
    let mut client = start_piped_client(&workspace, &home, Some(write));
    let extra_end = watch_end(read);
    let closed_at = Instant::now();
    client.close_and_expect_release();
    let ended = extra_end
        .recv_timeout((closed_at + CLIENT_EXIT_BOUND).saturating_duration_since(Instant::now()));
    eprintln!(
        "daemon_spawn_tree diagnostic: extra pipe end {:?} after stdin closed, bound {CLIENT_EXIT_BOUND:?}, daemon pid {}",
        ended.map(|at| at.duration_since(closed_at)),
        client.daemon_pid
    );
    assert!(
        ended.is_ok(),
        "the daemon holds an inherited handle: the extra pipe is still open after {CLIENT_EXIT_BOUND:?}"
    );
}

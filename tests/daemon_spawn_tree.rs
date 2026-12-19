//! Issue #1115: on Windows a process-tree kill of the connector (for example
//! `taskkill /PID <connector> /T /F`) must not take the shared daemon with it.
//! The test is Windows-only because process-tree termination is a Windows
//! mechanism; the Unix spawn path is unchanged.

#![cfg(windows)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use symforge::process_util::hidden_command;

const STARTUP_BOUND: Duration = Duration::from_secs(90);
const SURVIVAL_BOUND: Duration = Duration::from_secs(10);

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

fn start_isolated_daemon(workspace: &Path, home: &Path) -> IsolatedDaemon {
    let mut child = hidden_command(env!("CARGO_BIN_EXE_symforge"))
        .current_dir(workspace)
        .env("RUST_LOG", "error")
        .env("SYMFORGE_HOME", home)
        .env("SYMFORGE_SURFACE", "code")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn isolated symforge connector");
    let mut stdin = child.stdin.take().expect("connector stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("connector stdout"));
    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "daemon-spawn-tree", "version": "0.0.0" }
        }
    });
    writeln!(stdin, "{initialize}").expect("write initialize");
    stdin.flush().expect("flush initialize");
    let mut line = String::new();
    stdout
        .read_line(&mut line)
        .expect("read initialize response");
    assert!(
        line.contains("\"result\""),
        "initialize did not return a result: {line}"
    );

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
    IsolatedDaemon {
        child,
        _stdin: stdin,
        daemon_pid,
        daemon_port,
    }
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

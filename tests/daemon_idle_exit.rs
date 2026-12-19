//! Issue #1115 idle-exit coverage: a detached/idle daemon exits on its own and
//! removes its runtime files, while authenticated requests keep it alive.
//! Cross-platform; every test uses an isolated SYMFORGE_HOME and never touches
//! the shared live daemon.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use symforge::process_util::hidden_command;

const TEST_IDLE_WINDOW_MS_ENV: &str = "SYMFORGE_TEST_DAEMON_IDLE_WINDOW_MS";
const IDLE_WINDOW_MS: u64 = 2000;
const READY_BOUND: Duration = Duration::from_secs(30);
const EXIT_BOUND: Duration = Duration::from_secs(15);
const ACTIVE_SPAN: Duration = Duration::from_millis(4500);

fn runtime_path(home: &Path, ext: &str) -> PathBuf {
    home.join("daemon")
        .join(format!("daemon.{}.{ext}", std::env::consts::OS))
}

fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn http_request(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let auth = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let body = body.unwrap_or("");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
}

fn http_get(port: u16, path: &str, token: Option<&str>) -> Option<String> {
    http_request(port, "GET", path, token, None)
}

fn http_post(port: u16, path: &str, token: Option<&str>, body: Option<&str>) -> Option<String> {
    http_request(port, "POST", path, token, body)
}

fn response_body(response: &str) -> &str {
    response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or("")
}

fn health_ok(port: u16) -> bool {
    http_get(port, "/health", None)
        .map(|text| text.contains(" 200 ") && text.contains("\"daemon_version\""))
        .unwrap_or(false)
}

fn authed_projects_ok(port: u16, token: &str) -> bool {
    http_get(port, "/v1/projects", Some(token))
        .map(|text| text.contains(" 200 "))
        .unwrap_or(false)
}

fn process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let Ok(output) = hidden_command("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
        else {
            return false;
        };
        String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

fn stop_pid(pid: u32) {
    #[cfg(windows)]
    {
        let _ = hidden_command("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct DaemonProcess {
    child: Option<Child>,
    pid: Option<u32>,
    port: Option<u16>,
    token: Option<String>,
    home: PathBuf,
    spawn_started: Instant,
}

impl DaemonProcess {
    fn spawn(workspace: &Path, home: &Path) -> Self {
        let child = hidden_command(env!("CARGO_BIN_EXE_symforge"))
            .arg("daemon")
            .current_dir(workspace)
            .env("RUST_LOG", "info")
            .env("SYMFORGE_HOME", home)
            .env_remove("SYMFORGE_DAEMON_IDLE_SHUTDOWN_SECS")
            .env(TEST_IDLE_WINDOW_MS_ENV, IDLE_WINDOW_MS.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn isolated daemon");
        Self {
            child: Some(child),
            pid: None,
            port: None,
            token: None,
            home: home.to_path_buf(),
            spawn_started: Instant::now(),
        }
    }

    fn wait_ready(&mut self) -> (u32, u16) {
        let pid_path = runtime_path(&self.home, "pid");
        let port_path = runtime_path(&self.home, "port");
        let token_path = runtime_path(&self.home, "token");
        let started = Instant::now();
        loop {
            if let Some(status) = self
                .child
                .as_mut()
                .expect("child present")
                .try_wait()
                .expect("poll daemon")
            {
                panic!("isolated daemon exited before becoming ready: {status}");
            }
            if let (Some(pid), Some(port), Some(token)) = (
                read_trimmed(&pid_path).and_then(|text| text.parse::<u32>().ok()),
                read_trimmed(&port_path).and_then(|text| text.parse::<u16>().ok()),
                read_trimmed(&token_path),
            ) && health_ok(port)
            {
                self.pid = Some(pid);
                self.port = Some(port);
                self.token = Some(token);
                eprintln!(
                    "daemon_idle_exit: daemon ready pid={pid} port={port} elapsed={:?} bound={READY_BOUND:?}",
                    started.elapsed()
                );
                return (pid, port);
            }
            assert!(
                started.elapsed() < READY_BOUND,
                "isolated daemon did not become healthy within {READY_BOUND:?} (elapsed {:?})",
                started.elapsed()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_exit(&mut self, bound: Duration, label: &str) -> std::process::Output {
        let started = Instant::now();
        loop {
            if let Some(status) = self
                .child
                .as_mut()
                .expect("child present")
                .try_wait()
                .expect("poll daemon")
            {
                assert!(status.success(), "daemon exited with status {status}");
                break;
            }
            assert!(
                started.elapsed() < bound,
                "{label}: daemon did not exit within {bound:?} (elapsed {:?})",
                started.elapsed()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let elapsed = started.elapsed();
        let output = self
            .child
            .take()
            .expect("child present")
            .wait_with_output()
            .expect("collect daemon output");
        eprintln!(
            "daemon_idle_exit: {label}: exited elapsed={elapsed:?} bound={bound:?} (window {IDLE_WINDOW_MS}ms, spawn elapsed {:?})",
            self.spawn_started.elapsed()
        );
        self.pid = None;
        output
    }

    fn child_exited(&mut self) -> bool {
        self.child
            .as_mut()
            .expect("child present")
            .try_wait()
            .expect("poll daemon")
            .is_some()
    }

    fn child_running(&mut self, context: &str) -> bool {
        match self
            .child
            .as_mut()
            .expect("child present")
            .try_wait()
            .expect("poll daemon")
        {
            None => true,
            Some(status) => panic!("{context}: daemon exited early with status {status}"),
        }
    }

    fn wait_exit_and_assert_clean(&mut self, label: &str) {
        let pid = self.pid.expect("daemon pid recorded");
        let port = self.port.expect("daemon port recorded");
        let output = self.wait_exit(EXIT_BOUND, label);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("idle-shutdown window elapsed, shutting down"),
            "daemon did not log its idle shutdown; stderr:\n{stderr}"
        );
        let pid_path = runtime_path(&self.home, "pid");
        let port_path = runtime_path(&self.home, "port");
        assert!(!pid_path.exists(), "pid file left behind: {pid_path:?}");
        assert!(!port_path.exists(), "port file left behind: {port_path:?}");
        assert!(!process_alive(pid), "daemon pid {pid} still alive");
        assert!(!health_ok(port), "daemon port {port} still answering");
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(pid) = self.pid
            && process_alive(pid)
        {
            stop_pid(pid);
        }
    }
}

fn isolated_workspace() -> (tempfile::TempDir, PathBuf, PathBuf) {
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
fn idle_daemon_exits_without_clients_and_removes_runtime_files() {
    let (_root, workspace, home) = isolated_workspace();
    let mut daemon = DaemonProcess::spawn(&workspace, &home);
    let (pid, port) = daemon.wait_ready();
    assert!(
        daemon.child_running("ready"),
        "daemon {pid} must be alive when ready"
    );
    assert!(health_ok(port), "daemon {port} must answer /health");
    daemon.wait_exit_and_assert_clean("no clients");
}

#[test]
fn authenticated_requests_keep_idle_daemon_alive_past_window() {
    let (_root, workspace, home) = isolated_workspace();
    let mut daemon = DaemonProcess::spawn(&workspace, &home);
    let (pid, port) = daemon.wait_ready();
    let token = daemon.token.clone().expect("daemon token");

    let started = Instant::now();
    while started.elapsed() < ACTIVE_SPAN {
        assert!(
            authed_projects_ok(port, &token),
            "authenticated request failed at {:?}",
            started.elapsed()
        );
        assert!(
            daemon.child_running(&format!("active client at {:?}", started.elapsed())),
            "active client: daemon {pid} must stay alive (window {IDLE_WINDOW_MS}ms)"
        );
        std::thread::sleep(Duration::from_millis(150));
    }
    let active_elapsed = started.elapsed();
    assert!(
        active_elapsed >= ACTIVE_SPAN,
        "active span too short: {active_elapsed:?}"
    );
    assert!(
        active_elapsed > Duration::from_millis(IDLE_WINDOW_MS) * 2,
        "active span must exceed two idle windows; measured {:?}, window {IDLE_WINDOW_MS}ms",
        active_elapsed
    );
    assert!(
        health_ok(port) && daemon.child_running("post-active"),
        "daemon {pid} must stay alive and healthy past the idle window"
    );
    eprintln!(
        "daemon_idle_exit: active requests kept daemon alive for {:?} (window {IDLE_WINDOW_MS}ms, required > {:?})",
        active_elapsed,
        Duration::from_millis(IDLE_WINDOW_MS) * 2
    );
    daemon.wait_exit_and_assert_clean("after requests stopped");
}

#[test]
fn heartbeat_only_client_still_idles_out() {
    let (_root, workspace, home) = isolated_workspace();
    let mut daemon = DaemonProcess::spawn(&workspace, &home);
    let (pid, port) = daemon.wait_ready();
    let token = daemon.token.clone().expect("daemon token");

    let open_body = serde_json::json!({
        "project_root": workspace.display().to_string(),
        "client_name": "heartbeat-only-test",
        "pid": null
    })
    .to_string();
    let open_response = http_post(port, "/v1/sessions/open", Some(&token), Some(&open_body))
        .unwrap_or_else(|| panic!("open session failed for daemon {pid} at port {port}"));
    assert!(
        open_response.contains(" 200 "),
        "open session status: {}",
        open_response.lines().next().unwrap_or("")
    );
    let open_json: serde_json::Value =
        serde_json::from_str(response_body(&open_response)).expect("open session json");
    let session_id = open_json["session_id"]
        .as_str()
        .expect("session_id in open response")
        .to_string();

    let heartbeat_bound = Duration::from_secs(15);
    let started = Instant::now();
    let mut beats = 0u64;
    loop {
        if daemon.child_exited() || started.elapsed() >= heartbeat_bound {
            break;
        }
        let ok = http_post(
            port,
            &format!("/v1/sessions/{session_id}/heartbeat"),
            Some(&token),
            None,
        )
        .map(|response| response.contains(" 200 "))
        .unwrap_or(false);
        if ok {
            beats += 1;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    let elapsed = started.elapsed();
    let exited = daemon.child_exited();
    eprintln!(
        "daemon_idle_exit: heartbeat-only client sent {beats} heartbeats over {elapsed:?}; exited={exited} (window {IDLE_WINDOW_MS}ms, bound {heartbeat_bound:?})"
    );
    assert!(
        exited,
        "heartbeat-only client kept daemon {pid} alive for {elapsed:?} (window {IDLE_WINDOW_MS}ms, bound {heartbeat_bound:?}, {beats} heartbeats)"
    );
    assert!(
        beats >= 1,
        "expected at least one successful heartbeat before the idle exit; sent {beats}"
    );
    daemon.wait_exit_and_assert_clean("heartbeat-only client");
}

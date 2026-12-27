//! Issue #1110: an isolated daemon writes a small rotating log under its
//! state directory recording start (version, pid, parent pid), shutdown with
//! reason, and never the auth token or environment values.

use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use symforge::process_util::hidden_command;

const TOKEN: &str = "test-daemon-log-token-6c1f0e9a";
const SHUTDOWN_MS: &str = "2500";
const SHUTDOWN_BOUND: Duration = Duration::from_secs(15);
const CAP_BYTES: u64 = 128;
const CAP_ENV: &str = "SYMFORGE_TEST_DAEMON_LOG_MAX_BYTES";
const LOG_SEAM_ENV: &str = "SYMFORGE_TEST_DAEMON_SHUTDOWN_AFTER_MS";
const CANARY_ENV: &str = "SYMFORGE_TEST_DAEMON_LOG_CANARY";
const CANARY_VALUE: &str = "canary-env-value-never-log";

fn log_path(home: &Path) -> PathBuf {
    home.join("daemon").join("daemon.log")
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_logged_daemon(home: &Path, extra_env: &[(&str, &str)]) -> (ChildGuard, u32) {
    let mut command = hidden_command(env!("CARGO_BIN_EXE_symforge"));
    command
        .arg("daemon")
        .env("SYMFORGE_HOME", home)
        .env("SYMFORGE_DAEMON_AUTH_TOKEN", TOKEN)
        .env("SYMFORGE_DAEMON_IDLE_SHUTDOWN_SECS", "0")
        .env(LOG_SEAM_ENV, SHUTDOWN_MS)
        .env(CANARY_ENV, CANARY_VALUE)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let child = command.spawn().expect("spawn isolated symforge daemon");
    let pid = child.id();
    (ChildGuard(Some(child)), pid)
}

fn wait_exit(mut guard: ChildGuard, bound: Duration) -> ExitStatus {
    let deadline = Instant::now() + bound;
    loop {
        let child = guard.0.as_mut().expect("child still tracked");
        if let Some(status) = child.try_wait().expect("poll isolated daemon") {
            guard.0 = None;
            return status;
        }
        if Instant::now() >= deadline {
            panic!(
                "isolated daemon pid {} did not exit within {bound:?}",
                child.id()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn daemon_log_records_start_shutdown_and_never_the_token() {
    let home = tempfile::tempdir().expect("temp home");
    let (guard, pid) = spawn_logged_daemon(home.path(), &[]);
    let status = wait_exit(guard, SHUTDOWN_BOUND);
    assert!(status.success(), "isolated daemon exited with {status}");

    let log = std::fs::read_to_string(log_path(home.path())).expect("read daemon.log");
    let start = format!(
        "daemon start version={} pid={pid} parent_pid={}",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    );
    assert!(
        log.contains(&start),
        "missing start line {start:?} in:\n{log}"
    );
    assert!(
        log.contains("daemon shutdown reason=test_shutdown"),
        "missing shutdown reason line in:\n{log}"
    );
    assert!(
        log.contains("daemon stopped"),
        "missing end line in:\n{log}"
    );

    assert!(
        !log.contains(TOKEN),
        "daemon log must never contain the auth token:\n{log}"
    );
    assert!(
        !log.contains(CANARY_VALUE),
        "daemon log must never contain environment values:\n{log}"
    );
}

#[test]
fn daemon_log_records_the_configured_memory_ceiling() {
    let home = tempfile::tempdir().expect("temp home");
    let (guard, _) =
        spawn_logged_daemon(home.path(), &[("SYMFORGE_DAEMON_MEMORY_CEILING_MB", "1")]);
    let status = wait_exit(guard, SHUTDOWN_BOUND);
    assert!(status.success(), "isolated daemon exited with {status}");
    let log = std::fs::read_to_string(log_path(home.path())).expect("read daemon.log");
    assert!(log.contains("memory_ceiling_bytes=1048576"), "{log}");
}

#[test]
fn lifecycle_lines_survive_rust_log_error() {
    let home = tempfile::tempdir().expect("temp home");
    let (guard, pid) = spawn_logged_daemon(home.path(), &[("RUST_LOG", "error")]);
    let status = wait_exit(guard, SHUTDOWN_BOUND);
    assert!(status.success(), "isolated daemon exited with {status}");
    let log = std::fs::read_to_string(log_path(home.path())).expect("read daemon.log");
    let start = format!(
        "daemon start version={} pid={pid}",
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        log.contains(&start),
        "start line hidden by RUST_LOG=error:\n{log}"
    );
    assert!(
        log.contains("daemon shutdown reason=test_shutdown"),
        "shutdown line hidden by RUST_LOG=error:\n{log}"
    );
}

#[test]
fn daemon_log_rotates_at_the_configured_cap() {
    let home = tempfile::tempdir().expect("temp home");
    let cap = CAP_BYTES.to_string();
    let (guard, _) = spawn_logged_daemon(home.path(), &[(CAP_ENV, cap.as_str())]);
    let status = wait_exit(guard, SHUTDOWN_BOUND);
    assert!(status.success(), "isolated daemon exited with {status}");

    let dir = home.path().join("daemon");
    let mut logs: Vec<String> = std::fs::read_dir(&dir)
        .expect("read daemon state dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with("daemon.log"))
        .collect();
    logs.sort();
    assert!(
        logs.iter().any(|name| name == "daemon.log"),
        "current log missing; found {logs:?}"
    );
    assert!(
        logs.iter().any(|name| name == "daemon.log.1"),
        "expected at least one rotation; found {logs:?}"
    );
    assert!(
        logs.len() <= 4,
        "expected current + 3 rotations at most; found {logs:?}"
    );
    assert!(!logs.iter().any(|name| name == "daemon.log.4"));
    for name in &logs {
        let size = std::fs::metadata(dir.join(name))
            .expect("log metadata")
            .len();
        assert!(
            size <= CAP_BYTES,
            "{name} is {size} bytes, cap is {CAP_BYTES}"
        );
    }
}

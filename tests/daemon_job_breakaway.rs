//! Issue #1115 part 1b: on Windows the daemon relay must leave the connector's
//! Job object when the job allows breakaway, so closing the job kills only the
//! connector. A job without BREAKAWAY_OK must still start the daemon through the
//! fallback spawn. Windows-only; the Unix spawn path is unchanged.

#![cfg(windows)]
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

use symforge::process_util::hidden_command;

const STARTUP_BOUND: Duration = Duration::from_secs(90);
const SURVIVAL_BOUND: Duration = Duration::from_secs(10);
const CREATE_SUSPENDED: u32 = 0x0000_0004;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct Job(Option<HANDLE>);

impl Job {
    fn new(allow_breakaway: bool) -> Self {
        let handle = unsafe { CreateJobObjectW(None, windows::core::PCWSTR::null()) }
            .expect("create job object");
        let flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.0
            | if allow_breakaway {
                JOB_OBJECT_LIMIT_BREAKAWAY_OK.0
            } else {
                0
            };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags =
            windows::Win32::System::JobObjects::JOB_OBJECT_LIMIT(flags);
        unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        }
        .expect("set job limits");
        Self(Some(handle))
    }

    fn assign(&self, child: &Child) {
        let process = HANDLE(child.as_raw_handle() as _);
        unsafe { AssignProcessToJobObject(self.0.expect("open job"), process) }
            .expect("assign connector to job");
    }

    fn close(&mut self) {
        if let Some(handle) = self.0.take() {
            let _ = unsafe { CloseHandle(handle) };
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.close();
    }
}

struct IsolatedDaemon {
    child: Option<Child>,
    _stdin: ChildStdin,
    job: Job,
    daemon_pid: u32,
    daemon_port: u16,
    console_before: usize,
}

impl Drop for IsolatedDaemon {
    fn drop(&mut self) {
        let _ = hidden_command("taskkill")
            .args(["/PID", &self.daemon_pid.to_string(), "/F"])
            .output();
        if let Some(child) = self.child.as_mut() {
            let _ = hidden_command("taskkill")
                .args(["/PID", &child.id().to_string(), "/T", "/F"])
                .output();
            let _ = child.wait();
        }
        self.job.close();
    }
}

/// Stops what a failed startup leaves behind: the connector tree, then the
/// daemon recorded in this test's own temp `SYMFORGE_HOME` (never the shared
/// live daemon). Disarmed once [`IsolatedDaemon`] exists.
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

fn open_console_count() -> usize {
    let Ok(output) = hidden_command("tasklist")
        .args(["/FI", "IMAGENAME eq OpenConsole.exe", "/NH", "/FO", "CSV"])
        .output()
    else {
        return 0;
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains("OpenConsole.exe"))
        .count()
}

fn resume_process_threads(pid: u32) {
    let snapshot =
        unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }.expect("thread snapshot");
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut found = false;
    let mut has_entry = unsafe { Thread32First(snapshot, &mut entry).is_ok() };
    while has_entry {
        if entry.th32OwnerProcessID == pid
            && let Ok(thread) =
                unsafe { OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID) }
        {
            unsafe {
                let _ = ResumeThread(thread);
                let _ = CloseHandle(thread);
            }
            found = true;
        }
        has_entry = unsafe { Thread32Next(snapshot, &mut entry).is_ok() };
    }
    let _ = unsafe { CloseHandle(snapshot) };
    assert!(found, "no suspended thread found for connector pid {pid}");
}

fn start_connector_in_job(workspace: &Path, home: &Path, allow_breakaway: bool) -> IsolatedDaemon {
    let console_before = open_console_count();
    let job = Job::new(allow_breakaway);
    let mut child = hidden_command(env!("CARGO_BIN_EXE_symforge"))
        .current_dir(workspace)
        .env("RUST_LOG", "error")
        .env("SYMFORGE_HOME", home)
        .env("SYMFORGE_SURFACE", "code")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
        .spawn()
        .expect("spawn isolated symforge connector");
    // Armed from the spawn until the IsolatedDaemon below exists (and its own
    // Drop takes over): every exit path in between, panic included, stops the
    // connector tree and any daemon that already broke away from this temp home.
    let mut startup_guard = StartupGuard {
        home: home.to_path_buf(),
        connector_pid: child.id(),
        armed: true,
    };
    job.assign(&child);
    resume_process_threads(child.id());

    let mut stdin = child.stdin.take().expect("connector stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("connector stdout"));
    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "daemon-job-breakaway", "version": "0.0.0" }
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
        "daemon_job_breakaway: daemon ready pid={daemon_pid} port={daemon_port} breakaway_ok={allow_breakaway} elapsed={:?} bound={STARTUP_BOUND:?}",
        started.elapsed()
    );
    startup_guard.armed = false;
    IsolatedDaemon {
        child: Some(child),
        _stdin: stdin,
        job,
        daemon_pid,
        daemon_port,
        console_before,
    }
}

#[test]
fn closing_breakaway_job_kills_connector_but_leaves_daemon_alive() {
    let root = tempfile::tempdir().expect("temp root");
    let workspace = root.path().join("workspace");
    let home = root.path().join("home");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(workspace.join("main.rs"), "pub fn fixture() -> i32 { 1 }\n")
        .expect("fixture file");

    let mut daemon = start_connector_in_job(&workspace, &home, true);
    assert!(
        process_alive(daemon.daemon_pid),
        "daemon {} must be alive before closing the job",
        daemon.daemon_pid
    );

    // Closing the last handle with KILL_ON_JOB_CLOSE terminates every process
    // still in the job; the connector is in it, the daemon must have broken away.
    daemon.job.close();

    let deadline = Instant::now() + SURVIVAL_BOUND;
    loop {
        if health_ok(daemon.daemon_port) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "daemon pid {} stopped answering /health within {SURVIVAL_BOUND:?} after closing the connector job",
            daemon.daemon_pid
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        process_alive(daemon.daemon_pid),
        "daemon pid {} must survive closing the connector job",
        daemon.daemon_pid
    );
    let console_after = open_console_count();
    assert!(
        console_after <= daemon.console_before,
        "no new OpenConsole.exe windows: before={} after={console_after}",
        daemon.console_before
    );
    eprintln!(
        "daemon_job_breakaway: breakaway case daemon pid={} port={} survived; OpenConsole before={} after={console_after}",
        daemon.daemon_pid, daemon.daemon_port, daemon.console_before
    );
    if let Some(child) = daemon.child.as_mut() {
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            child.try_wait().ok().flatten().is_some(),
            "connector must have exited after its job closed"
        );
        daemon.child = None;
    }
}

#[test]
fn job_without_breakaway_ok_still_starts_daemon_via_fallback() {
    let root = tempfile::tempdir().expect("temp root");
    let workspace = root.path().join("workspace");
    let home = root.path().join("home");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(workspace.join("main.rs"), "pub fn fixture() -> i32 { 1 }\n")
        .expect("fixture file");

    let mut daemon = start_connector_in_job(&workspace, &home, false);
    assert!(
        health_ok(daemon.daemon_port),
        "fallback spawn must still start a healthy daemon in a job without BREAKAWAY_OK"
    );
    assert!(
        process_alive(daemon.daemon_pid),
        "fallback daemon pid {} must be alive",
        daemon.daemon_pid
    );
    let console_after = open_console_count();
    assert!(
        console_after <= daemon.console_before,
        "no new OpenConsole.exe windows: before={} after={console_after}",
        daemon.console_before
    );
    eprintln!(
        "daemon_job_breakaway: fallback case daemon pid={} port={} started in non-breakaway job; OpenConsole before={} after={console_after}",
        daemon.daemon_pid, daemon.daemon_port, daemon.console_before
    );
    // Closing this job kills the connector and the fallback daemon together.
    daemon.job.close();
    if let Some(child) = daemon.child.as_mut() {
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        daemon.child = None;
    }
}

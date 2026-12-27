//! Issue #1115: a shared daemon whose clients only send heartbeats stops itself,
//! and each client's next call works, whatever tool it uses, on one new daemon
//! with the same active project. Everything runs in an isolated SYMFORGE_HOME.
#![cfg(feature = "server")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use symforge::process_util::hidden_command;

/// The shortest window the daemon accepts.
const IDLE_WINDOW_SECS: &str = "60";
/// The window, one reaper tick of 15 s, and slack for a busy machine.
const EXIT_BOUND: Duration = Duration::from_secs(120);
const REPLY_BOUND: Duration = Duration::from_secs(90);
/// Longer than the client's 15 s heartbeat period.
const HEARTBEAT_SPAN: Duration = Duration::from_secs(20);

fn runtime_path(home: &Path, suffix: &str) -> PathBuf {
    home.join("daemon")
        .join(format!("daemon.{}.{suffix}", std::env::consts::OS))
}

fn read_number(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn health(port: u32) -> Option<Value> {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let request =
        format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let mut response = String::new();
    stream.write_all(request.as_bytes()).ok()?;
    stream.read_to_string(&mut response).ok()?;
    let health: Value = serde_json::from_str(response.split_once("\r\n\r\n")?.1).ok()?;
    health["daemon_version"].is_string().then_some(health)
}

fn health_ok(port: u32) -> bool {
    health(port).is_some()
}

/// Daemons of this home that started and have not ended, by its lifecycle log.
fn running_daemons(home: &Path) -> i64 {
    let log = std::fs::read_to_string(home.join("daemon").join("daemon.log")).unwrap_or_default();
    let count = |text: &str| i64::try_from(log.matches(text).count()).expect("small count");
    count("daemon start version=")
        - count("daemon shutdown reason=already_running")
        - count("daemon shutdown reason=start_failed")
        - count("daemon stopped")
        - count("daemon exits with its server task still running")
}

/// The pid and port of this home's daemon, if it answers.
fn live_daemon(home: &Path) -> Option<(u32, u32)> {
    let pid = read_number(&runtime_path(home, "pid"))?;
    let port = read_number(&runtime_path(home, "port"))?;
    health_ok(port).then_some((pid, port))
}

fn wait_until(bound: Duration, what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < bound, "{what} not within {bound:?}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn kill(pid: u32) {
    #[cfg(windows)]
    let mut command = hidden_command("taskkill");
    #[cfg(windows)]
    command.args(["/PID", &pid.to_string(), "/F"]);
    #[cfg(not(windows))]
    let mut command = hidden_command("kill");
    #[cfg(not(windows))]
    command.args(["-KILL", &pid.to_string()]);
    let _ = command.stdin(Stdio::null()).output();
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<Value>,
    next_id: u64,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Ends this home's daemon. Declare it before the clients, so it drops last.
struct DaemonGuard(PathBuf);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        // A daemon a client started may still be on its way up.
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            if let Some((pid, port)) = live_daemon(&self.0) {
                kill(pid);
                while health_ok(port) && started.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Client {
    fn start(workspace: &Path, home: &Path) -> Self {
        let mut child = hidden_command(env!("CARGO_BIN_EXE_symforge"))
            .current_dir(workspace)
            .env("RUST_LOG", "error")
            .env("SYMFORGE_HOME", home)
            .env("SYMFORGE_SURFACE", "full")
            .env("SYMFORGE_DAEMON_IDLE_SHUTDOWN_SECS", IDLE_WINDOW_SECS)
            .env_remove("SYMFORGE_TOOLS")
            .env_remove("SYMFORGE_NO_DAEMON")
            .env_remove("SYMFORGE_DAEMON_AUTOSPAWN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn isolated symforge client");
        let stdin = child.stdin.take().expect("client stdin");
        let stdout = BufReader::new(child.stdout.take().expect("client stdout"));
        let (sender, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let Ok(message) = serde_json::from_str(&line) else {
                    continue;
                };
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            stdin,
            replies,
            next_id: 0,
        };
        client.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "daemon-idle-exit", "version": "0.0.0" }
            }),
        );
        client.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        client
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("write to client");
        self.stdin.flush().expect("flush to client");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let reply = self
                .replies
                .recv_timeout(REPLY_BOUND)
                .unwrap_or_else(|error| panic!("no reply to {method}: {error}"));
            if reply["id"] == id {
                return reply["result"].clone();
            }
        }
    }

    fn call(&mut self, tool: &str, arguments: Value) -> String {
        self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// Repeat a read until the daemon has the client's project ready.
    fn warm(&mut self, symbol: &str) {
        wait_until(REPLY_BOUND, symbol, || {
            self.call("search_symbols", json!({ "query": symbol }))
                .contains("main.rs")
        });
    }
}

fn checkout(root: &Path, name: &str, source: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("checkout dir");
    std::fs::write(dir.join("main.rs"), source).expect("checkout source");
    let git = hidden_command("git")
        .args(["init", "-q"])
        .current_dir(&dir)
        .status()
        .expect("run git init");
    assert!(git.success(), "git init failed: {git}");
    dir
}

#[test]
fn a_daemon_with_only_heartbeats_stops_and_every_next_call_works_on_one_new_one() {
    let root = tempfile::tempdir().expect("temp root");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    let first = checkout(root.path(), "first", "pub fn only_in_first() {}\n");
    let second = checkout(root.path(), "second", "pub fn beta_marker_function() {}\n");
    let sibling = checkout(root.path(), "sibling", "pub fn sibling_marker() {}\n");
    let read = checkout(root.path(), "read", "pub fn read_marker() {}\n");
    let nested = checkout(root.path(), "nested", "pub fn nested_marker() {}\n");
    let written = checkout(root.path(), "written", "pub fn anchor() {}\n");
    let files = ["pid", "port", "token"].map(|suffix| runtime_path(&home, suffix));
    let _daemon = DaemonGuard(home.clone());

    let mut client = Client::start(&first, &home);
    wait_until(REPLY_BOUND, "a running daemon", || {
        live_daemon(&home).is_some()
    });
    let (old_pid, old_port) = live_daemon(&home).expect("running daemon");
    let mut reader = Client::start(&read, &home);
    reader.warm("read_marker");
    let mut nester = Client::start(&nested, &home);
    nester.warm("nested_marker");
    let mut writer = Client::start(&written, &home);
    writer.warm("anchor");
    let sibling_path = sibling.display().to_string();
    wait_until(REPLY_BOUND, "the sibling project", || {
        client
            .call("index_folder", json!({ "path": sibling_path, "add": true }))
            .contains("Indexed")
    });
    let second_path = second.display().to_string();
    wait_until(REPLY_BOUND, "the second project active", || {
        client
            .call("index_folder", json!({ "path": second_path }))
            .contains("Indexed")
    });
    let search = json!({ "query": "beta_marker" });
    let before = client.call("search_symbols", search.clone());
    assert!(before.contains("beta_marker_function"), "{before}");
    let sessions = health(old_port).expect("daemon health")["session_count"].clone();
    assert_eq!(sessions, 4, "every client must use the shared daemon");

    wait_until(EXIT_BOUND, "the idle exit", || !health_ok(old_port));
    let log_path = home.join("daemon").join("daemon.log");
    wait_until(Duration::from_secs(15), "the end of the daemon", || {
        std::fs::read_to_string(&log_path).is_ok_and(|log| log.contains("daemon stopped"))
    });
    let log = std::fs::read_to_string(&log_path).expect("daemon log");
    assert!(log.contains("daemon shutdown reason=idle_exit"), "{log}");

    let quiet = Instant::now();
    while quiet.elapsed() < HEARTBEAT_SPAN {
        for file in &files {
            assert!(!file.exists(), "{} is back or was left", file.display());
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let (after, direct, plan, write) = std::thread::scope(|scope| {
        let after = scope.spawn(|| client.call("search_symbols", search));
        let direct = scope.spawn(|| {
            let code = "search_symbols(query='read_marker')";
            reader.call("code_execute", json!({ "code": code }))
        });
        let plan = scope.spawn(|| {
            let code = "edit_plan(target='nested_marker')";
            nester.call("code_execute", json!({ "code": code }))
        });
        let write = scope.spawn(|| {
            writer.call(
                "insert_symbol",
                json!({
                    "path": "main.rs",
                    "name": "anchor",
                    "content": "pub fn inserted_once() {}",
                    "position": "after"
                }),
            )
        });
        (
            after.join().expect("search"),
            direct.join().expect("direct read in a script"),
            plan.join().expect("nested tool in a script"),
            write.join().expect("write"),
        )
    });
    assert!(after.contains("beta_marker_function"), "{after}");
    assert!(direct.contains("main.rs"), "{direct}");
    assert!(
        plan.contains("main.rs") && !plan.contains("daemon_transport"),
        "{plan}"
    );
    let source = std::fs::read_to_string(written.join("main.rs")).expect("written source");
    assert_eq!(source.matches("inserted_once").count(), 1, "{write}");

    let (new_pid, new_port) = live_daemon(&home).expect("a new daemon serves the calls");
    assert_ne!(new_pid, old_pid);
    let sessions = health(new_port).expect("daemon health")["session_count"].as_u64();
    assert!(
        sessions >= Some(4),
        "a client recovered without the shared daemon: {sessions:?}"
    );
    wait_until(REPLY_BOUND, "exactly one daemon", || {
        running_daemons(&home) == 1
    });

    // The new daemon loads this project on its first use, so the first answers
    // may say that it is loading. They must not name the client's own project.
    let deadline = Instant::now() + REPLY_BOUND;
    let by_name = loop {
        let answer = client.call(
            "search_symbols",
            json!({ "query": "sibling_marker", "project": "sibling" }),
        );
        if !answer.starts_with("Index is loading") || Instant::now() >= deadline {
            break answer;
        }
        assert!(!answer.contains("symforge: first:"), "{answer}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(by_name.contains("main.rs"), "{by_name}");
}

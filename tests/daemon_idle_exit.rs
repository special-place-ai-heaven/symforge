//! Issue #1115: a shared daemon whose client only sends heartbeats stops itself,
//! and that client's next call works on a new daemon with the same active
//! project. Everything runs in an isolated SYMFORGE_HOME.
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

fn health_ok(port: u32) -> bool {
    let Ok(mut stream) = TcpStream::connect(format!("127.0.0.1:{port}")) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let request =
        format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let mut response = String::new();
    stream.write_all(request.as_bytes()).is_ok()
        && stream.read_to_string(&mut response).is_ok()
        && response.contains("\"daemon_version\"")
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
    home: PathBuf,
    next_id: u64,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A daemon this client started may still be on its way up.
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            if let Some((pid, port)) = live_daemon(&self.home) {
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
            home: home.to_path_buf(),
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
fn a_daemon_with_only_heartbeats_stops_and_the_next_call_works_on_a_new_one() {
    let root = tempfile::tempdir().expect("temp root");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    let first = checkout(root.path(), "first", "pub fn only_in_first() {}\n");
    let second = checkout(root.path(), "second", "pub fn beta_marker_function() {}\n");
    let files = ["pid", "port", "token"].map(|suffix| runtime_path(&home, suffix));

    let mut client = Client::start(&first, &home);
    wait_until(REPLY_BOUND, "a running daemon", || {
        live_daemon(&home).is_some()
    });
    let (old_pid, old_port) = live_daemon(&home).expect("running daemon");
    let second_path = second.display().to_string();
    wait_until(REPLY_BOUND, "the second project active", || {
        client
            .call("index_folder", json!({ "path": second_path }))
            .contains("Indexed")
    });
    let search = json!({ "query": "beta_marker" });
    let before = client.call("search_symbols", search.clone());
    assert!(before.contains("beta_marker_function"), "{before}");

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

    let after = client.call("search_symbols", search);
    assert!(after.contains("beta_marker_function"), "{after}");
    let (new_pid, _) = live_daemon(&home).expect("a new daemon serves the call");
    assert_ne!(new_pid, old_pid);
}

//! #1175: when a daemon newer than a connector starts after it, the connector
//! refuses the next tool call, runs nothing, and ends, while the client still
//! holds its stdin open. One started beside a newer daemon keeps serving.
#![cfg(feature = "server")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use symforge::process_util::hidden_command;

const SYMFORGE: &str = env!("CARGO_BIN_EXE_symforge");
const BOUND: Duration = Duration::from_secs(60);
const NEWER: &str = "99.0.0";

fn record(home: &Path, suffix: &str) -> PathBuf {
    home.join("daemon")
        .join(format!("daemon.{}.{suffix}", std::env::consts::OS))
}

fn project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let home = root.path().join("home");
    std::fs::create_dir_all(workspace.join(".git")).unwrap();
    std::fs::create_dir_all(home.join("daemon")).unwrap();
    std::fs::write(workspace.join("main.rs"), "pub fn fixture() -> i32 { 1 }\n").unwrap();
    (root, workspace, home)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Answers `/health` as a newer daemon, after `delay`, and nothing else.
/// Returns how often it was asked.
fn serve_newer_daemon(
    listener: TcpListener,
    home: &Path,
    started_at: u64,
    delay: Duration,
) -> Arc<AtomicUsize> {
    let port = listener.local_addr().unwrap().port();
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let count = Arc::clone(&count);
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut request = [0u8; 65536];
                let read = stream.read(&mut request).unwrap_or(0);
                let (status, body) = if request[..read].starts_with(b"GET /health") {
                    count.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(delay);
                    let health = json!({
                        "project_count": 0,
                        "session_count": 0,
                        "daemon_version": NEWER,
                        "executable_path": SYMFORGE,
                        "pid": std::process::id(),
                        "started_at_unix_secs": started_at,
                    });
                    ("200 OK", health.to_string())
                } else {
                    ("404 Not Found", String::new())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    std::fs::write(record(home, "pid"), std::process::id().to_string()).unwrap();
    std::fs::write(record(home, "port"), port.to_string()).unwrap();
    asked
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_daemon(home: &Path) -> (Process, u16) {
    let daemon = Process(
        hidden_command(SYMFORGE)
            .arg("daemon")
            .env("SYMFORGE_HOME", home)
            .env("RUST_LOG", "error")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    loop {
        if let Some(port) = std::fs::read_to_string(record(home, "port"))
            .ok()
            .and_then(|text| text.trim().parse::<u16>().ok())
            && std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
        {
            return (daemon, port);
        }
        assert!(started.elapsed() < BOUND, "the daemon did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Session {
    process: Process,
    stdin: ChildStdin,
    replies: Receiver<Value>,
    next_id: u64,
}

impl Session {
    fn start(workspace: &Path, home: &Path, env: &[(&str, &str)]) -> Self {
        let mut child = hidden_command(SYMFORGE)
            .current_dir(workspace)
            .env("SYMFORGE_HOME", home)
            .env("SYMFORGE_SURFACE", "code")
            .env("SYMFORGE_DAEMON_AUTOSPAWN", "0")
            .env("RUST_LOG", "error")
            .env_remove("SYMFORGE_NO_DAEMON")
            .env_remove("SYMFORGE_WORKSPACE_ROOT")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if let Ok(reply) = serde_json::from_str(&line)
                    && sender.send(reply).is_err()
                {
                    break;
                }
            }
        });
        let mut session = Self {
            stdin: child.stdin.take().unwrap(),
            process: Process(child),
            replies,
            next_id: 0,
        };
        session.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "connector-upgrade", "version": "0.0.0" }
            }),
        );
        writeln!(
            session.stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
        )
        .unwrap();
        session
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        writeln!(
            self.stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
        )
        .unwrap();
        loop {
            let reply = self
                .replies
                .recv_timeout(BOUND)
                .unwrap_or_else(|error| panic!("no reply to {method}: {error}"));
            if reply["id"] == id {
                return reply;
            }
        }
    }

    fn call(&mut self, tool: &str) -> Value {
        let arguments = match tool {
            "code_execute" => json!({ "code": "search_symbols(query=\"fixture\")" }),
            _ => json!({}),
        };
        self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )
    }

    fn wait_until_serving(&mut self) {
        let started = Instant::now();
        loop {
            let reply = self.call("code_execute").to_string();
            if reply.contains("fixture") && !reply.contains("\"isError\":true") {
                return;
            }
            assert!(started.elapsed() < BOUND, "{reply}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn expect_refusal_and_exit(&mut self, tool: &str) {
        let reply = self.call(tool);
        let text = reply.to_string();
        assert!(text.contains("nothing was run"), "{tool}: {text}");
        assert!(text.contains(NEWER), "{tool}: {text}");
        assert!(text.contains("Reconnect"), "{tool}: {text}");
        assert!(!text.contains("fn fixture"), "{tool}: {text}");
        assert_eq!(reply["result"]["isError"], true, "{tool}: {text}");
        let answered = Instant::now();
        loop {
            if let Some(status) = self.process.0.try_wait().unwrap() {
                assert!(status.success(), "{tool}: {status}");
                return;
            }
            assert!(
                answered.elapsed() < Duration::from_secs(20),
                "{tool}: the stale connector still runs"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn a_connector_started_against_a_newer_daemon_keeps_serving() {
    let (_root, workspace, home) = project();
    let asked = serve_newer_daemon(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        &home,
        now() - 1,
        Duration::ZERO,
    );
    let recorded = std::fs::read(record(&home, "port")).unwrap();

    let mut session = Session::start(&workspace, &home, &[]);
    session.wait_until_serving();
    let asked_at_startup = asked.load(Ordering::SeqCst);
    for tool in ["code_execute", "status", "code_execute", "status"] {
        let text = session.call(tool).to_string();
        assert!(!text.contains("nothing was run"), "{tool}: {text}");
    }

    assert_eq!(
        asked.load(Ordering::SeqCst),
        asked_at_startup,
        "a daemon already judged is not asked again on every call"
    );
    assert!(session.process.0.try_wait().unwrap().is_none());
    assert_eq!(
        std::fs::read(record(&home, "port")).unwrap(),
        recorded,
        "the newer daemon keeps its record"
    );
}

/// A connector without a daemon session: a daemon that does not answer yet
/// holds up no call, and its answer still counts when it comes.
#[test]
fn a_slow_newer_daemon_stalls_no_call_and_is_still_noticed() {
    let (_root, workspace, home) = project();
    let mut session = Session::start(&workspace, &home, &[]);
    session.wait_until_serving();
    serve_newer_daemon(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        &home,
        now() + 1,
        Duration::from_secs(8),
    );

    let started = Instant::now();
    for _ in 0..3 {
        let text = session.call("code_execute").to_string();
        assert!(!text.contains("nothing was run"), "{text}");
    }
    assert!(
        started.elapsed() < Duration::from_secs(7),
        "three calls took {:?}",
        started.elapsed()
    );

    std::thread::sleep(Duration::from_secs(10).saturating_sub(started.elapsed()));
    session.expect_refusal_and_exit("code_execute");
    assert!(
        !workspace.join(".symforge/index.bin").exists(),
        "a stale connector writes no snapshot"
    );
}

/// An upgrade under a live session, once with the new daemon on another port
/// and once on the old one, where the takeover shows only when the call fails.
#[test]
fn an_upgrade_under_a_live_session_refuses_the_next_call_and_ends() {
    for same_port in [false, true] {
        for tool in ["status", "code_execute"] {
            let (_root, workspace, home) = project();
            let (daemon, port) = start_daemon(&home);
            let mut session = Session::start(&workspace, &home, &[]);
            session.wait_until_serving();

            drop(daemon);
            let started = Instant::now();
            let listener = if same_port {
                loop {
                    match TcpListener::bind(("127.0.0.1", port)) {
                        Ok(listener) => break listener,
                        Err(error) => assert!(started.elapsed() < BOUND, "{error}"),
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            } else {
                TcpListener::bind("127.0.0.1:0").unwrap()
            };
            serve_newer_daemon(listener, &home, now() + 1, Duration::ZERO);

            session.expect_refusal_and_exit(tool);
        }
    }
}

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
    serve_daemon_of(NEWER, listener, home, started_at, delay)
}

fn serve_daemon_of(
    version: &'static str,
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
                        "daemon_version": version,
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
    initialized: Value,
}

impl Session {
    fn start(workspace: &Path, home: &Path, env: &[(&str, &str)]) -> Self {
        Self::start_binary(Path::new(SYMFORGE), workspace, home, env)
    }

    fn start_binary(binary: &Path, workspace: &Path, home: &Path, env: &[(&str, &str)]) -> Self {
        let mut child = hidden_command(binary)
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
            initialized: Value::Null,
        };
        session.initialized = session.request(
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
        let id = self.send(method, params);
        self.reply(id)
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        writeln!(
            self.stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
        )
        .unwrap();
        id
    }

    fn reply(&mut self, id: u64) -> Value {
        loop {
            let reply = self
                .replies
                .recv_timeout(BOUND)
                .unwrap_or_else(|error| panic!("no reply to request {id}: {error}"));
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

/// Build the std-only program `source` as `<name>` in `dir`.
fn compile(dir: &Path, name: &str, source: &str) -> PathBuf {
    let file = dir.join(format!("{name}.rs"));
    std::fs::write(&file, source).unwrap();
    let program = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compiled = hidden_command(rustc)
        .args(["--edition", "2021", "-o"])
        .arg(&program)
        .arg(&file)
        .status()
        .unwrap();
    assert!(compiled.success(), "{compiled}");
    program
}

/// Stands in for the updated binary: answers with the promised capabilities and
/// leaves `exited` behind once its stdin closes.
const UPDATED_BINARY: &str = r##"
use std::io::{BufRead, Write};

fn main() {
    if std::env::args().any(|arg| arg == "--version") {
        println!("symforge 99.0.0");
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    let capabilities = std::fs::read_to_string(dir.join("capabilities.json")).unwrap();
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let Some(rest) = line.split("\"id\":").nth(1) else {
            continue;
        };
        let id: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let result = if line.contains("\"method\":\"initialize\"") {
            format!(r#"{{"protocolVersion":"2025-06-18","capabilities":{capabilities},"serverInfo":{{"name":"symforge","version":"99.0.0"}}}}"#)
        } else {
            r#"{"content":[{"type":"text","text":"answered by 99.0.0"}]}"#.to_string()
        };
        writeln!(out, r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#).unwrap();
        out.flush().unwrap();
    }
    std::fs::write(dir.join("exited"), "").unwrap();
}
"##;

#[test]
fn an_upgrade_under_a_live_session_hands_it_to_the_new_binary() {
    swap_in_the_fake_binary(true, true);
}

#[test]
fn an_update_followed_by_no_running_daemon_still_switches() {
    swap_in_the_fake_binary(true, false);
}

#[test]
fn a_local_session_is_not_handed_over() {
    swap_in_the_fake_binary(false, false);
}

/// Replace a live session's binary with the fake one. `daemon`: the session is
/// daemon-backed, else local. `newer_daemon`: a newer daemon starts afterwards.
fn swap_in_the_fake_binary(with_daemon: bool, newer_daemon: bool) {
    let (root, workspace, home) = project();
    let install = root.path().join("install");
    std::fs::create_dir_all(&install).unwrap();
    let binary = install.join(format!("symforge{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(SYMFORGE, &binary).unwrap();
    let daemon = with_daemon.then(|| start_daemon(&home));
    let mut session = Session::start_binary(&binary, &workspace, &home, &[]);
    session.wait_until_serving();

    std::fs::rename(&binary, install.join("symforge.old")).unwrap();
    std::fs::write(
        install.join("capabilities.json"),
        session.initialized["result"]["capabilities"].to_string(),
    )
    .unwrap();
    std::fs::rename(compile(&install, "updated", UPDATED_BINARY), &binary).unwrap();

    drop(daemon);
    if newer_daemon {
        serve_newer_daemon(
            TcpListener::bind("127.0.0.1:0").unwrap(),
            &home,
            now() + 1,
            Duration::ZERO,
        );
    }
    if !with_daemon {
        let reply = session.call("code_execute").to_string();
        assert!(reply.contains("fixture"), "{reply}");
        assert!(!reply.contains("answered by 99.0.0"), "{reply}");
        assert!(!install.join("exited").exists());
        return;
    }

    session.next_id += 1;
    let id = session.next_id;
    writeln!(
        session.stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": "status", "arguments": {} } })
    )
    .unwrap();
    let reply = loop {
        let reply = session.replies.recv_timeout(BOUND).expect("no reply");
        assert_ne!(reply["id"], 1, "a second initialize response: {reply}");
        if reply["id"] == id {
            break reply;
        }
    };
    assert!(reply.to_string().contains("answered by 99.0.0"), "{reply}");
    assert!(session.process.0.try_wait().unwrap().is_none());

    let Session {
        mut process,
        stdin,
        replies,
        ..
    } = session;
    drop(stdin);
    let closed = Instant::now();
    let status = loop {
        if let Some(status) = process.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            closed.elapsed() < Duration::from_secs(20),
            "the relay still runs"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    assert!(
        install.join("exited").exists(),
        "the new binary was not waited for"
    );
    assert!(replies.iter().all(|reply| reply["id"] != 1));
}

/// Stands in for an updated binary that really serves: it names the version in
/// `version`, waits for `go`, then runs the built binary on its own stdio.
const UPDATED_WRAPPER: &str = r##"
use std::process::Command;

fn main() {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    if std::env::args().any(|arg| arg == "--version") {
        println!("symforge {}", read("version"));
        return;
    }
    std::fs::write(dir.join("started"), "").unwrap();
    if dir.join("break").exists() {
        let handover = std::env::var_os("SYMFORGE_HANDOVER_FILE").unwrap();
        std::fs::write(handover, "not json").unwrap();
    }
    while !dir.join("go").exists() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut real = Command::new(read("real"));
    real.args(std::env::args_os().skip(1));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        real.creation_flags(0x0800_0000);
    }
    std::process::exit(real.status().unwrap().code().unwrap_or(1));
}
"##;

/// `search` for the `fn in_*` fixtures until the reply names `expected`.
fn wait_for_symbol(session: &mut Session, project: Option<&str>, expected: &str) {
    let mut arguments = json!({ "code": "search_symbols(query=\"in_\")" });
    if let Some(project) = project {
        arguments["project"] = project.into();
    }
    let started = Instant::now();
    loop {
        let reply = session
            .request(
                "tools/call",
                json!({ "name": "code_execute", "arguments": arguments }),
            )
            .to_string();
        if reply.contains(expected) && !reply.contains("\"isError\":true") {
            return;
        }
        assert!(started.elapsed() < BOUND, "{reply}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The ids of the projects this session has open.
fn project_ids(session: &mut Session) -> std::collections::BTreeSet<String> {
    let reply = session.request(
        "tools/call",
        json!({ "name": "status", "arguments": { "detail": "projects" } }),
    );
    let ids = reply
        .to_string()
        .split("project-v1-")
        .skip(1)
        .map(|rest| rest.chars().take_while(char::is_ascii_hexdigit).collect())
        .collect::<std::collections::BTreeSet<String>>();
    assert!(!ids.is_empty(), "{reply}");
    ids
}

#[test]
fn two_updates_keep_the_active_and_the_added_project() {
    let (root, workspace, home) = project();
    let folder = |name: &str| {
        let folder = root.path().join(name);
        std::fs::create_dir_all(folder.join(".git")).unwrap();
        std::fs::write(folder.join("lib.rs"), format!("pub fn in_{name}() {{}}\n")).unwrap();
        folder
    };
    let (active, added) = (folder("active"), folder("added"));
    let install = root.path().join("install");
    std::fs::create_dir_all(&install).unwrap();
    let binary = install.join(format!("symforge{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(SYMFORGE, &binary).unwrap();
    std::fs::write(install.join("real"), SYMFORGE).unwrap();
    let wrapper = compile(&install, "wrapper", UPDATED_WRAPPER);

    let (mut daemon, _) = start_daemon(&home);
    let mut session =
        Session::start_binary(&binary, &workspace, &home, &[("SYMFORGE_SURFACE", "full")]);
    session.wait_until_serving();
    for arguments in [
        json!({ "path": added, "add": true }),
        json!({ "path": active }),
    ] {
        let reply = session.request(
            "tools/call",
            json!({ "name": "index_folder", "arguments": arguments }),
        );
        assert_ne!(reply["result"]["isError"], true, "{reply}");
    }
    wait_for_symbol(&mut session, None, "in_active");
    let ids = project_ids(&mut session);

    for (round, version) in ["99.0.0", "99.1.0"].into_iter().enumerate() {
        std::fs::rename(&binary, install.join(format!("symforge.old{round}"))).unwrap();
        std::fs::copy(&wrapper, &binary).unwrap();
        std::fs::write(install.join("version"), version).unwrap();
        let _ = std::fs::remove_file(install.join("started"));
        let _ = std::fs::remove_file(install.join("go"));
        drop(daemon);
        serve_daemon_of(
            version,
            TcpListener::bind("127.0.0.1:0").unwrap(),
            &home,
            now() + 1,
            Duration::ZERO,
        );

        let id = session.send("tools/call", json!({ "name": "status", "arguments": {} }));
        let sent = Instant::now();
        while !install.join("started").exists() {
            assert!(sent.elapsed() < BOUND, "round {round}: no new server");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_file(record(&home, "port")).unwrap();
        std::fs::remove_file(record(&home, "pid")).unwrap();
        daemon = start_daemon(&home).0;
        std::fs::write(install.join("go"), "").unwrap();
        let reply = session.reply(id);
        assert!(!reply.to_string().contains("nothing was run"), "{reply}");

        wait_for_symbol(&mut session, None, "in_active");
        wait_for_symbol(&mut session, Some("added"), "in_added");
        assert_eq!(project_ids(&mut session), ids, "round {round}");
    }
    drop(daemon);
}

#[test]
fn a_new_server_that_cannot_restore_ends_with_an_answer() {
    let (root, workspace, home) = project();
    let install = root.path().join("install");
    std::fs::create_dir_all(&install).unwrap();
    let binary = install.join(format!("symforge{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(SYMFORGE, &binary).unwrap();
    let wrapper = compile(&install, "wrapper", UPDATED_WRAPPER);
    let (daemon, _) = start_daemon(&home);
    let mut session = Session::start_binary(&binary, &workspace, &home, &[]);
    session.wait_until_serving();

    std::fs::rename(&binary, install.join("symforge.old")).unwrap();
    std::fs::copy(&wrapper, &binary).unwrap();
    for (name, text) in [("real", SYMFORGE), ("version", "99.0.0"), ("break", "")] {
        std::fs::write(install.join(name), text).unwrap();
    }

    // The new server fails before it answers `initialize`, so the held call
    // goes to the old one, which refuses it and ends.
    drop(daemon);
    serve_newer_daemon(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        &home,
        now() + 1,
        Duration::ZERO,
    );
    let id = session.send("tools/call", json!({ "name": "status", "arguments": {} }));
    let sent = Instant::now();
    while !install.join("started").exists() {
        assert!(sent.elapsed() < BOUND, "no new server");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::remove_file(record(&home, "port")).unwrap();
    std::fs::remove_file(record(&home, "pid")).unwrap();
    let _daemon = start_daemon(&home);
    std::fs::write(install.join("go"), "").unwrap();

    let reply = session.reply(id).to_string();
    assert!(reply.contains("nothing was run"), "{reply}");
    assert!(reply.contains("Reconnect"), "{reply}");
    let answered = Instant::now();
    while session.process.0.try_wait().unwrap().is_none() {
        assert!(answered.elapsed() < BOUND, "the session stayed broken");
        std::thread::sleep(Duration::from_millis(50));
    }
}

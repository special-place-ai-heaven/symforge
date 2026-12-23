//! The PATH-shadow check starts the first `symforge` on PATH with `--version`
//! and gives up on it after 500 ms. That program must not hold the output pipes
//! of the process that asked, must be stopped soon after the answer together
//! with what it started, and must not ask the npm registry.
//!
//! The fake `symforge` is a script in a private folder that starts this test
//! program again. Every started program opens a connection to its test and says
//! what it is. The connection ends with the program, and a waiting program ends
//! when the test ends the connection, after two minutes at the latest.

#![cfg(feature = "server")]

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use symforge::path_shadow::detect_shadow;
use symforge::process_util::{hidden_command, reap_in_background};

const ROLE: &str = "SYMFORGE_TEST_SHADOW_ROLE";
const PROGRAM: &str = "SYMFORGE_TEST_SHADOW_PROGRAM";
const ADDRESS: &str = "SYMFORGE_TEST_SHADOW_ADDRESS";

/// What the check gives its program. An answer after that has given up on it.
const CHECK_LIMIT: Duration = Duration::from_millis(500);
/// The decided limit for the child and what it started, after the answer.
const GONE_LIMIT: Duration = Duration::from_secs(3);
/// A hang, not a slow start.
const SPEECH_LIMIT: Duration = Duration::from_secs(30);
const CALLS: usize = 10;

/// Starts a fake that waits, and leaves a sign if it gets past it.
#[cfg(windows)]
const WAITING: &str = "@set \"SYMFORGE_TEST_SHADOW_ROLE=fake\"\r\n\
    @\"%SYMFORGE_TEST_SHADOW_PROGRAM%\" --exact role_of_a_started_process\r\n\
    @echo done>\"%~dp0went-on\"\r\n";
#[cfg(not(windows))]
const WAITING: &str = "#!/bin/sh\n\
    SYMFORGE_TEST_SHADOW_ROLE=fake \"$SYMFORGE_TEST_SHADOW_PROGRAM\" --exact role_of_a_started_process\n\
    echo done >\"${0%/*}/went-on\"\n";

/// Answers at once and leaves a program running. The version shows the marker.
#[cfg(windows)]
const LEAVING: &str = "@echo symforge 9.9.9-marker%SYMFORGE_VERSION_CHECK%\r\n\
    @set \"SYMFORGE_TEST_SHADOW_ROLE=leaving fake\"\r\n\
    @\"%SYMFORGE_TEST_SHADOW_PROGRAM%\" --exact role_of_a_started_process\r\n";
#[cfg(not(windows))]
const LEAVING: &str = "#!/bin/sh\n\
    echo \"symforge 9.9.9-marker$SYMFORGE_VERSION_CHECK\"\n\
    SYMFORGE_TEST_SHADOW_ROLE='leaving fake' \"$SYMFORGE_TEST_SHADOW_PROGRAM\" --exact role_of_a_started_process\n";

#[cfg(windows)]
const FAILING: &str = "@echo symforge 9.9.9\r\n@exit 1\r\n";
#[cfg(not(windows))]
const FAILING: &str = "#!/bin/sh\necho symforge 9.9.9\nexit 1\n";

fn role_command(role: &str) -> Command {
    let program = std::env::current_exe().expect("this test program");
    let mut command = hidden_command(&program);
    command
        .args(["--exact", "role_of_a_started_process"])
        .env(ROLE, role)
        .env(PROGRAM, &program);
    command
}

/// Opens a connection to the test and says `line`.
fn say(line: &str) -> TcpStream {
    let address = std::env::var(ADDRESS).expect("the address of the test");
    let mut connection = TcpStream::connect(address).expect("connect to the test");
    writeln!(connection, "{line}").expect("speak to the test");
    connection
}

/// Returns when the test ends the connection or is gone, at the latest after two
/// minutes, so that a killed test run leaves nothing behind.
fn wait_for_release(mut connection: TcpStream) {
    let _ = connection.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = connection.read(&mut [0]);
}

/// A program that is left running would otherwise inherit the output pipe of the
/// check, which then never sees the end of the output.
#[cfg(windows)]
#[allow(unsafe_code)]
fn keep_output_private() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation,
    };

    for raw in [
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        // SAFETY: a live standard handle of this process, borrowed for the call;
        // only its inherit flag changes.
        unsafe { SetHandleInformation(HANDLE(raw), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
            .expect("keep the output private");
    }
}

/// Does nothing in a normal run. The tests below start it in a role.
#[test]
fn role_of_a_started_process() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    match role.as_str() {
        // Lives on after the answer, like the daemon behind `health`, and ends
        // when it is released, even while the check still waits.
        "caller" => {
            let connection = say("caller");
            std::thread::spawn(|| {
                let started = Instant::now();
                let report = detect_shadow(Path::new("no-such-folder/symforge"))
                    .expect("the fake symforge is first on PATH");
                if started.elapsed() < CHECK_LIMIT {
                    let version = report.shadow_version.as_deref().unwrap_or("unknown");
                    say(&format!("answer {version}"));
                } else {
                    say("late answer");
                }
            });
            wait_for_release(connection);
        }
        "fake" => {
            let _connection = say("fake");
            role_command("program")
                .status()
                .expect("start the program of the fake");
        }
        "leaving fake" => {
            #[cfg(windows)]
            keep_output_private();
            let program = role_command("program")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("start the program that is left running");
            reap_in_background(program);
        }
        "program" => wait_for_release(say("program")),
        other => panic!("unknown role {other}"),
    }
}

/// Whether the program at the other end of `connection` ends within `limit`. A
/// program that still speaks has not ended. Its one line was read before, so what
/// comes here is wanted by nobody.
fn ends_within(mut connection: &TcpStream, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        connection
            .set_read_timeout(Some(left.max(Duration::from_millis(10))))
            .expect("limit the wait");
        match connection.read(&mut [0; 64]) {
            Ok(0) => return true,
            Ok(_) if Instant::now() < deadline => {}
            Ok(_) => return false,
            Err(error) => {
                return !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut);
            }
        }
    }
}

fn release(connection: &TcpStream) {
    let _ = connection.shutdown(Shutdown::Write);
}

fn is_answer(line: &str) -> bool {
    line == "late answer" || line.starts_with("answer ")
}

/// One process that runs the check, with the fake as the only `symforge` on its
/// PATH, and the connections of all programs that spoke to this test.
struct Call {
    folder: tempfile::TempDir,
    caller: Child,
    said: Receiver<(String, TcpStream)>,
    heard: Vec<(String, TcpStream)>,
}

impl Call {
    fn start(fake: &str, output: fn() -> Stdio) -> Self {
        let folder = tempfile::tempdir().expect("private folder");
        let script = folder.path().join(if cfg!(windows) {
            "symforge.cmd"
        } else {
            "symforge"
        });
        std::fs::write(&script, fake).expect("fake symforge");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("make the fake executable");
        }
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listen to the programs");
        let address = listener.local_addr().expect("the address of this test");
        let (sender, said) = mpsc::channel();
        std::thread::spawn(move || {
            for connection in listener.incoming().flatten() {
                let mut line = String::new();
                let _ = BufReader::new(&connection).read_line(&mut line);
                if sender
                    .send((line.trim_end().to_owned(), connection))
                    .is_err()
                {
                    return;
                }
            }
        });
        let caller = role_command("caller")
            .env(ADDRESS, address.to_string())
            .env("PATH", folder.path())
            .stdin(Stdio::null())
            .stdout(output())
            .stderr(output())
            .spawn()
            .expect("start the caller");
        Self {
            folder,
            caller,
            said,
            heard: Vec::new(),
        }
    }

    /// Listens until a program says something `wanted`.
    fn hear(&mut self, wanted: impl Fn(&str) -> bool) -> Option<String> {
        loop {
            let (line, connection) = self.said.recv_timeout(SPEECH_LIMIT).ok()?;
            self.heard.push((line.clone(), connection));
            if wanted(&line) {
                return Some(line);
            }
        }
    }

    fn connection(&self, name: &str) -> Option<&TcpStream> {
        self.heard
            .iter()
            .find(|(line, _)| line == name)
            .map(|(_, connection)| connection)
    }

    /// The version in the answer of the check, if it came in time.
    fn answer(&mut self) -> Option<String> {
        let line = self.hear(is_answer).expect("the check answers");
        line.strip_prefix("answer ").map(str::to_owned)
    }

    fn release_all(&self) {
        for (_, connection) in &self.heard {
            release(connection);
        }
    }

    /// Whether the script itself still runs: it goes on when its fake ends.
    fn script_goes_on(&self) -> bool {
        self.release_all();
        let sign = self.folder.path().join("went-on");
        (0..50).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            sign.exists()
        })
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.heard.extend(self.said.try_iter());
        self.release_all();
        let _ = self.caller.wait();
        for (_, connection) in &self.heard {
            ends_within(connection, GONE_LIMIT);
        }
    }
}

/// Makes calls until `look` had something to look at. The 500 ms of the check are
/// real time: a very slow machine does not get the fake to run in them.
fn look_at_a_call(look: impl Fn() -> bool) {
    for call in 1..=CALLS {
        if look() {
            if call > 1 {
                println!("this test needed {call} calls");
            }
            return;
        }
    }
    panic!("in {CALLS} calls the fake never ran within the 500 ms, so nothing was checked");
}

/// Reads `pipe` to its end on a thread, so a held pipe is a failed wait and
/// never a hang.
#[cfg(windows)]
fn watch_end(mut pipe: impl Read + Send + 'static) -> Receiver<()> {
    let (ended, end) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = pipe.read_to_end(&mut Vec::new());
        let _ = ended.send(());
    });
    end
}

#[cfg(windows)]
#[test]
fn a_waiting_version_check_does_not_hold_the_pipes_of_its_ended_caller() {
    const PIPE_LIMIT: Duration = Duration::from_secs(5);
    look_at_a_call(|| {
        let mut call = Call::start(WAITING, Stdio::piped);
        let stdout = watch_end(call.caller.stdout.take().expect("stdout"));
        let stderr = watch_end(call.caller.stderr.take().expect("stderr"));
        let first = call.hear(|line| line == "program" || is_answer(line));
        if first.as_deref() != Some("program") {
            return false;
        }
        // The caller ends inside the 500 ms, and with it the thread that would
        // stop the fake. So only the cleared flag can end the pipes.
        release(call.connection("caller").expect("the caller spoke first"));
        call.caller.wait().expect("the caller ends");
        let deadline = Instant::now() + PIPE_LIMIT;
        for (name, end) in [("stdout", stdout), ("stderr", stderr)] {
            assert!(
                end.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .is_ok(),
                "the ended caller's {name} pipe is still held after {PIPE_LIMIT:?} by its version check"
            );
        }
        // A stopped fake would have let go of the pipes too.
        ["fake", "program"].iter().all(|name| {
            call.connection(name)
                .is_some_and(|connection| !ends_within(connection, Duration::ZERO))
        })
    });
}

#[test]
fn a_waiting_version_check_is_stopped_with_what_it_started() {
    look_at_a_call(|| {
        let mut call = Call::start(WAITING, Stdio::null);
        // It comes while the fake still waits for its release.
        call.answer();
        let deadline = Instant::now() + GONE_LIMIT;
        if call.connection("program").is_none() {
            return false;
        }
        let left: Vec<_> = ["fake", "program"]
            .into_iter()
            .filter(|name| {
                let time = deadline.saturating_duration_since(Instant::now());
                !call
                    .connection(name)
                    .is_some_and(|connection| ends_within(connection, time))
            })
            .collect();
        assert!(
            left.is_empty(),
            "still running {GONE_LIMIT:?} after the answer: {left:?}; the script that started them goes on: {}",
            call.script_goes_on()
        );
        true
    });
}

#[test]
fn a_version_check_in_time_is_marked_and_read_and_not_stopped() {
    look_at_a_call(|| {
        let mut call = Call::start(LEAVING, Stdio::null);
        let Some(version) = call.answer() else {
            return false;
        };
        assert_eq!(
            version, "9.9.9-marker1",
            "the check did not mark its program or did not read its version"
        );
        if call.connection("program").is_none() {
            call.hear(|line| line == "program");
        }
        // Past the 500 ms, when a check that is not over would stop it.
        assert!(
            call.connection("program")
                .is_some_and(|connection| !ends_within(connection, Duration::from_secs(1))),
            "the check stopped what its program left running"
        );
        true
    });
}

#[test]
fn the_version_of_a_program_that_fails_is_unknown() {
    look_at_a_call(|| {
        let Some(version) = Call::start(FAILING, Stdio::null).answer() else {
            return false;
        };
        assert_eq!(
            version, "unknown",
            "the check accepted the version of a program that failed"
        );
        true
    });
}

/// How often `symforge --version` connects to its proxy, and what it prints.
fn version_call(marker: Option<&str>) -> (usize, String) {
    let proxy = TcpListener::bind(("127.0.0.1", 0)).expect("bind the proxy");
    let address = proxy.local_addr().expect("proxy address");
    let counter = std::thread::spawn(move || {
        let mut connections = 0;
        loop {
            let (mut stream, _) = proxy.accept().expect("accept a connection");
            let mut start = [0; 4];
            if stream.read_exact(&mut start).is_ok() && &start == b"stop" {
                return connections;
            }
            connections += 1;
        }
    });
    let home = tempfile::tempdir().expect("private home");
    let mut command = hidden_command(env!("CARGO_BIN_EXE_symforge"));
    command
        .arg("--version")
        .env("SYMFORGE_HOME", home.path())
        .env("HTTPS_PROXY", format!("http://{address}"))
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env_remove("SYMFORGE_VERSION_CHECK");
    if let Some(marker) = marker {
        command.env("SYMFORGE_VERSION_CHECK", marker);
    }
    let output = command.output().expect("run symforge --version");
    // The last connection is ours: all others came before it.
    TcpStream::connect(address)
        .and_then(|mut stream| stream.write_all(b"stop"))
        .expect("stop the proxy");
    (
        counter.join().expect("the proxy"),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

const VERSION_LINE: &str = concat!("symforge ", env!("CARGO_PKG_VERSION"), "\n");

#[test]
fn a_marked_version_call_prints_its_version_and_does_not_ask_npm() {
    let (connections, printed) = version_call(Some("1"));
    assert_eq!(printed, VERSION_LINE);
    assert_eq!(connections, 0, "a marked version call asked npm");
}

#[test]
fn a_version_call_of_a_person_still_asks_npm_once() {
    let (connections, printed) = version_call(None);
    assert_eq!(printed, VERSION_LINE);
    assert_eq!(connections, 1, "a plain version call must ask npm");
}

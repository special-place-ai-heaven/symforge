//! Helper for spawning child processes without flashing console windows.
//!
//! The daemon runs detached with no console (see `spawn_daemon_process`).
//! On Windows, a console-subsystem child spawned from a console-less parent
//! allocates a brand-new conhost window — so every periodic `tasklist`
//! liveness check, `taskkill`, `git worktree list`, or PATH-shadow
//! `--version` probe used to flash a visible terminal window at the user.
//!
//! Every `Command` built here carries `CREATE_NO_WINDOW` on Windows (the
//! standard flag for background children; no AV heuristic keys on it) and is
//! a plain `std::process::Command` everywhere else.

use std::ffi::OsStr;
use std::process::{Child, Command};

/// Build a `Command` that never opens a console window on Windows.
///
/// Use this for EVERY helper-process spawn (`tasklist`, `taskkill`, `git`,
/// `npm`, version probes). The two deliberate exceptions, both in
/// `src/daemon.rs`, set their own `DETACHED_PROCESS | CREATE_NO_WINDOW`
/// combination: `spawn_daemon_process`, and on Windows
/// `spawn_daemon_from_relay`, which calls `CreateProcessW` itself.
pub fn hidden_command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Collect `child` when it exits, on a detached thread, for a child this
/// process deliberately does not wait for (a detached daemon, a browser
/// opener). Dropping a `Child` never waits on Unix: one that exits while this
/// process lives stays a zombie, and when this process exits it is re-parented
/// to PID 1 still unreaped, which a PID 1 that is not an init never collects
/// (#877). A child that outlives this process is re-parented alive instead.
pub fn reap_in_background(mut child: Child) {
    // A failed thread spawn drops the child unreaped, exactly as before.
    let _ = std::thread::Builder::new()
        .name("symforge-child-reaper".to_owned())
        .spawn(move || {
            let _ = child.wait();
        });
}

/// Called before the start of a child that may outlive the call it is for. A
/// Windows child inherits EVERY inheritable handle of its parent, not just the
/// three it is given, so it would hold this process's own stdio: a harness pipe
/// of a stdio session, or the caller's pipe in `symforge update | tee`. A held
/// write end keeps that reader from ever seeing EOF (measured: a piped
/// `symforge update` hung until the daemon exited). Such children are the relay
/// of `spawn_daemon_process` and the program of a PATH-shadow version check.
/// Clearing the inherit flag is safe for later children: `Stdio::inherit`
/// duplicates the std handles into a fresh inheritable copy.
#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn stop_std_handle_inheritance() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation,
    };

    for (name, raw) in [
        ("stdin", std::io::stdin().as_raw_handle()),
        ("stdout", std::io::stdout().as_raw_handle()),
        ("stderr", std::io::stderr().as_raw_handle()),
    ] {
        if raw.is_null() {
            continue; // no such handle, nothing to inherit
        }
        // SAFETY: `raw` is this process's live std handle, borrowed for the
        // call only; SetHandleInformation changes its inherit flag and touches
        // no memory we own.
        if let Err(error) =
            unsafe { SetHandleInformation(HANDLE(raw), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
        {
            tracing::warn!("could not stop children inheriting {name}: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// INCIDENT GUARD (2026-07-11): SymForge must NEVER spawn a visible
    /// console window. On Windows, any console-subsystem child spawned from a
    /// console-less parent allocates a brand-new conhost window that steals
    /// focus — during the 2026-07-11 fork-bomb incident this flooded the
    /// desktop and made the machine unusable. Every process spawn must go
    /// through [`hidden_command`] (CREATE_NO_WINDOW); the TWO deliberate
    /// exceptions are in `src/daemon.rs` and set their own `DETACHED_PROCESS |
    /// CREATE_NO_WINDOW` combination: `spawn_daemon_process`, and
    /// `spawn_daemon_from_relay` with a direct `CreateProcessW`. This tripwire
    /// scans the source tree and fails on any new raw `Command::new(` or
    /// `CreateProcessW(` call.
    #[test]
    fn test_no_raw_command_spawns_outside_hidden_command() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut offenders: Vec<String> = Vec::new();
        for tree in ["src", "tests"] {
            let tree_root = manifest.join(tree);
            let mut stack = vec![tree_root.clone()];
            while let Some(dir) = stack.pop() {
                for entry in std::fs::read_dir(&dir).expect("read source dir") {
                    let entry = entry.expect("dir entry");
                    let path = entry.path();
                    if path.is_dir() {
                        // Vendored test corpora are third-party code, not ours.
                        if tree == "tests"
                            && path.file_name().is_some_and(|name| name == "fixtures")
                        {
                            continue;
                        }
                        stack.push(path);
                        continue;
                    }
                    if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                        continue;
                    }
                    let relative = path
                        .strip_prefix(&tree_root)
                        .expect("under tree root")
                        .to_string_lossy()
                        .replace('\\', "/");
                    // the one place allowed to build raw Commands
                    let builds_commands = tree == "src" && relative == "process_util.rs";
                    let contents = std::fs::read_to_string(&path).expect("read source file");
                    let mut hits = 0usize;
                    let mut direct_starts = Vec::new();
                    for (number, line) in contents.lines().enumerate() {
                        let trimmed = line.trim_start();
                        if trimmed.starts_with("//") || trimmed.starts_with("//!") {
                            continue; // docs/comments may mention the pattern
                        }
                        if line.contains("Command::new(") && !builds_commands {
                            hits += 1;
                            offenders.push(format!("{tree}/{relative}:{}", number + 1));
                        }
                        // concat! keeps this line from matching itself.
                        if line.contains(concat!("CreateProcessW", "(")) {
                            direct_starts.push(format!("{tree}/{relative}:{}", number + 1));
                        }
                    }
                    if tree == "src" && relative == "daemon.rs" && hits == 1 {
                        // The single spawn_daemon_process site carries its own
                        // DETACHED_PROCESS | CREATE_NO_WINDOW flags.
                        offenders.pop();
                    }
                    if tree == "tests" && relative == "connector_upgrade.rs" && hits == 1 {
                        // The source of a separate program, which sets
                        // CREATE_NO_WINDOW itself.
                        offenders.pop();
                    }
                    if tree == "src" && relative == "daemon.rs" && direct_starts.len() == 1 {
                        // So does the single spawn_daemon_from_relay site.
                        direct_starts.clear();
                    }
                    offenders.append(&mut direct_starts);
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "raw Command::new( or CreateProcessW spawns found — route them through \
             process_util::hidden_command so no console window can ever open: {offenders:?}"
        );
    }

    /// The helper must behave like a normal Command: spawn, capture output,
    /// report exit status. (Window visibility itself is not assertable in a
    /// headless test; this pins the plumbing.)
    #[test]
    fn test_hidden_command_runs_and_captures_output() {
        #[cfg(windows)]
        let output = hidden_command("cmd")
            .args(["/C", "echo hidden-ok"])
            .output()
            .expect("hidden_command should spawn");
        #[cfg(not(windows))]
        let output = hidden_command("sh")
            .args(["-c", "echo hidden-ok"])
            .output()
            .expect("hidden_command should spawn");

        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("hidden-ok"));
    }
}

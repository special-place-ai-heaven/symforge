//! Subprocess-level end-to-end tests for `run_hook`'s adoption-log dispatch
//! sites.
//!
//! Follow-up to the in-crate tests added in `src/cli/hook.rs` by the
//! daemon-and-sidecar tentacle (swarm-2). Those tests pin the metric
//! rendering + the counter wire-up from `record_hook_outcome` into
//! `ADOPTION_LOG_FILE` by calling `record_hook_outcome` directly. That
//! leaves the three dispatch sites inside `run_hook` itself
//! code-review-guarded: someone could remove a `record_hook_outcome*` call
//! and the in-crate tests would still pass.
//!
//! These tests spawn the real `symforge` binary in a tempdir and pin each
//! site end-to-end:
//!
//!   1. `no_sidecar` — sidecar descriptor missing and daemon fallback fails.
//!      Exercises `record_hook_outcome_with_detail(NoSidecar,
//!      reason="sidecar_port_missing")`.
//!   2. `refused_sidecar_without_daemon` — sidecar descriptor present but its
//!      port is closed and no daemon port record exists. Exercises
//!      `record_hook_outcome_with_detail(NoSidecar,
//!      reason="sidecar_port_stale")` and the once-per-window hint.
//!   3. `routed_success` — sidecar descriptor points at a minimal in-test TCP
//!      responder that returns `HTTP/1.1 200 OK`. Exercises the plain
//!      `record_hook_outcome(Routed)` call on the success path.
//!   4. `stale_sidecar_with_live_daemon` — descriptor present but the
//!      sidecar is dead, while a mock daemon is reachable via
//!      `SYMFORGE_HOME`. Pins the stale-sidecar daemon fallback: the hook
//!      must serve the daemon's ENRICHED body and record `DaemonFallback`,
//!      not fail open. This is the reliability-gap regression guard.
//!   5. `unanswered_read` — sidecar and daemon both accept and never answer.
//!      Pins the degrade-to-pass-through guarantee: the hook stops at its
//!      budget and records `sidecar-error` with `reason=timeout`.
//!
//! The adoption-log sites assert against the tab-separated substring format
//! written by `append_hook_adoption_event*`:
//! `<session>\t<workflow>\t<outcome>`. The session id is left unpinned
//! (normalized to `-` when no daemon session file is present), leaving only
//! the `(workflow, outcome)` pair checked.
#![cfg(feature = "server")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// Mirrors `ADOPTION_LOG_FILE` in `src/cli/hook.rs`. Intentionally
/// duplicated: if the constant is renamed, the in-crate test
/// `test_record_hook_outcome_writes_to_adoption_log_file_constant`
/// catches it; if the constant's consumer inside `run_hook` drops its
/// call site, these tests catch it. The pair pins the full chain.
const ADOPTION_LOG_FILE: &str = "hook-adoption.log";

fn write_sidecar_descriptor(control_root: &Path, project_root: &Path, port: u16) {
    let control_state = symforge::domain::ControlStateDir::new(control_root.to_path_buf());
    symforge::sidecar::port_file::write_session_descriptor(
        &control_state,
        port,
        None,
        Some(project_root),
        None,
    )
    .expect("write sidecar session descriptor");
}

fn write_daemon_session_descriptor(
    control_root: &Path,
    project_root: &Path,
    port: u16,
    session_id: &str,
) {
    let control_state = symforge::domain::ControlStateDir::new(control_root.to_path_buf());
    symforge::sidecar::port_file::write_session_descriptor(
        &control_state,
        port,
        Some(session_id),
        Some(project_root),
        None,
    )
    .expect("write daemon-backed session descriptor");
}

fn write_daemon_port(control_root: &Path, port: u16) {
    let control_state = symforge::domain::ControlStateDir::new(control_root.to_path_buf());
    let daemon_dir = symforge::paths::control_state_path(&control_state, "daemon");
    std::fs::create_dir_all(&daemon_dir).expect("create daemon control directory");
    std::fs::write(
        daemon_dir.join(symforge::paths::os_tagged_runtime_file_name(
            "daemon", "port",
        )),
        port.to_string(),
    )
    .expect("write daemon port file");
}

/// Minimal PostToolUse/Read payload for the stdin-routing path. The
/// `.rs` extension keeps `should_fail_open_read` from downgrading the
/// workflow to PassThrough (which skips `record_hook_outcome` and would
/// turn every test in this file into a no-op).
const READ_PAYLOAD: &str = r#"{"tool_name":"Read","tool_input":{"file_path":"src/foo.rs"}}"#;

/// Pin site 1: no sidecar, no daemon fallback.
#[test]
fn run_hook_no_sidecar_writes_source_read_no_sidecar_event() {
    let tmp = TempDir::new().expect("tempdir creation");
    let contents = run_hook_in_tempdir(tmp.path(), READ_PAYLOAD);
    assert!(
        contents.contains("\tsource-read\tno-sidecar"),
        "log must contain a tab-separated `source-read\\tno-sidecar` entry \
         (regression: record_hook_outcome_with_detail removed from the \
         port-file-missing dispatch branch); got:\n{contents}"
    );
}

/// Pin site 3: port file points at a responder; HTTP call succeeds.
#[test]
fn run_hook_routed_success_writes_source_read_routed_event() {
    // Bind first so the port is known before the subprocess launches.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let port = listener
        .local_addr()
        .expect("mock sidecar local_addr")
        .port();

    // Minimal multi-shot HTTP responder. Started BEFORE the subprocess
    // spawns so the accept loop is already waiting when the subprocess
    // connects, so no thread start-up race can eat the hook budget.
    // GET /health answers a DaemonHealth JSON body (the descriptor
    // boot-epoch probe; no epoch = legacy-compatible accept for a legacy
    // descriptor); any other request gets a fixed 200-OK and drops the
    // stream, which closes the connection and lets the subprocess's
    // `read_to_string` return.
    let mock = thread::spawn(move || {
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut buf = [0u8; 2048];
            let Ok(read) = stream.read(&mut buf) else {
                return;
            };
            if read == 0 {
                continue;
            }
            if buf.starts_with(b"GET /health ") {
                let body = br#"{"project_count":0,"session_count":0,"daemon_version":"10.1.0","executable_path":"x","auth_required":true,"pid":0}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    String::from_utf8_lossy(body)
                );
                let _ = stream.write_all(response.as_bytes());
            } else {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                return;
            }
        }
    });

    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), port);

    let contents = run_hook_in_tempdir_with_env(
        tmp.path(),
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    )
    .1;

    // Best-effort join: if the subprocess served successfully, the mock
    // has already exited. If it failed early, the accept thread may still
    // block; we don't want to hang the test runner, so the JoinHandle is
    // consumed with a non-blocking check and otherwise detached — the
    // thread dies when the test binary process exits.
    drop(mock);

    assert!(
        contents.contains("\tsource-read\trouted"),
        "log must contain a tab-separated `source-read\\trouted` entry \
         (regression: record_hook_outcome removed from the success \
         dispatch branch); got:\n{contents}"
    );
}

/// SF-TE-09: a regex Grep has nothing worth asking the sidecar. The hook must
/// fail open with empty context, send no enrichment request (no `/health`
/// stand-in), and record no `routed` row.
#[test]
fn run_hook_regex_grep_skips_enrichment_without_routed_row() {
    const HEALTH_MARKER: &str = "index-health-json-must-not-escape";
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let port = listener
        .local_addr()
        .expect("mock sidecar local_addr")
        .port();
    listener
        .set_nonblocking(true)
        .expect("set mock sidecar listener non-blocking");
    let stop = Arc::new(AtomicBool::new(false));
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let mock = {
        let stop = Arc::clone(&stop);
        let requests = Arc::clone(&requests);
        thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let request = read_http_request(&mut stream);
                let Some(line) = request.lines().next() else {
                    continue;
                };
                requests
                    .lock()
                    .expect("requests lock")
                    .push(line.to_string());
                let body = format!(r#"{{"index_state":"Ready","marker":"{HEALTH_MARKER}"}}"#);
                write_http_ok(&mut stream, &body);
            }
        })
    };

    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    // Daemon-backed descriptor: selecting it would send a GET /health
    // boot-epoch probe, so an empty request list proves the skip happens
    // before descriptor selection.
    write_daemon_session_descriptor(home.path(), tmp.path(), port, "session-1");
    // The helper asserts the log exists; a skip must leave it empty.
    std::fs::write(home.path().join(ADOPTION_LOG_FILE), "").expect("seed adoption log");

    let payload = r#"{"tool_name":"Grep","tool_input":{"pattern":"compact|SYMFORGE_SURFACE"}}"#;
    let (stdout, log, _stderr) = run_hook_in_tempdir_with_env_and_stderr(
        tmp.path(),
        payload,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    stop.store(true, Ordering::SeqCst);
    mock.join().expect("mock sidecar thread joins");

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid JSON");
    assert_eq!(
        parsed["hookSpecificOutput"]["additionalContext"], "",
        "a skipped Grep must inject no context; got:\n{stdout}"
    );
    assert!(
        !stdout.contains(HEALTH_MARKER),
        "health body leaked:\n{stdout}"
    );
    assert!(
        !log.contains("routed"),
        "a skipped Grep must not be counted as routed; got:\n{log}"
    );
    let requests = requests.lock().expect("requests lock");
    assert!(
        requests.is_empty(),
        "a skipped Grep must send no HTTP request at all (not even the epoch probe); got: {requests:?}"
    );
}

/// SF-ADOPT-01: a Ready sidecar whose freshness is degraded only by an
/// unreadable file answers 200 with a staleness marker; the hook injects it
/// and records `routed`, not a refusal.
#[test]
fn run_hook_observation_degraded_sidecar_records_routed_with_marker() {
    const BODY: &str = "[symforge: index may be stale — freshness degraded (ObservationFailed, ReconciliationPending); see health for unreadable files]\nsrc/foo.rs outline";

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let port = listener
        .local_addr()
        .expect("mock sidecar local_addr")
        .port();
    let mock = thread::spawn(move || serve_mock_http_response(listener, "200 OK", BODY));

    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), port);
    let (stdout, log, _stderr) = run_hook_in_tempdir_with_env_and_stderr(
        tmp.path(),
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    mock.join().expect("mock sidecar thread joins");

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid JSON");
    let context = parsed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("additionalContext is a string");
    assert!(
        context.starts_with("[symforge: index may be stale"),
        "the staleness marker must reach the agent; got:\n{stdout}"
    );
    assert!(
        log.contains("\tsource-read\trouted"),
        "a served degraded answer is routed work; got:\n{log}"
    );
}

#[test]
fn ledger_mcp_8_session_start_refreshes_only_outdated_symforge_guidance_and_managed_skills() {
    let workspace = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let claude = home.path().join("claude-custom");
    let codex = home.path().join(".codex");
    let guidance = claude.join("CLAUDE.md");
    let agents = codex.join("AGENTS.md");
    let skill = claude.join("skills/code-mode/SKILL.md");
    let reference = claude.join("skills/code-mode/references/patterns.md");
    let custom_skill = claude.join("skills/triage-debug/SKILL.md");
    let settings = claude.join("settings.json");
    let current_version = env!("CARGO_PKG_VERSION");
    for file in [
        &guidance,
        &agents,
        &skill,
        &reference,
        &custom_skill,
        &settings,
    ] {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    }
    let before = "Personal instructions  \r\n<!-- SYMFORGE START -->\r\n";
    let after = "<!-- SYMFORGE END -->\r\n\r\nLast line  ";
    std::fs::write(
        &guidance,
        format!("{before}<!-- symforge-version: 0.1.0 -->\r\n## SymForge MCP — code mode\r\nold workflow\r\n{after}"),
    )
    .unwrap();
    let future = "<!-- SYMFORGE START -->\n<!-- symforge-version: 9999.0.0 -->\nfuture workflow\n<!-- SYMFORGE END -->\n";
    std::fs::write(&agents, future).unwrap();
    std::fs::write(&skill, "<!-- SYMFORGE MANAGED SKILL -->\nstale skill").unwrap();
    std::fs::write(
        &reference,
        "<!-- SYMFORGE MANAGED SKILL -->\nstale reference",
    )
    .unwrap();
    std::fs::write(&custom_skill, "personal skill").unwrap();
    std::fs::write(&settings, r#"{"personal":"setting"}"#).unwrap();
    let local = workspace.path().join("CLAUDE.md");
    std::fs::write(&local, "<!-- SYMFORGE START -->\nlocal notes").unwrap();

    let run_session_start = || {
        let home_path = home.path().to_str().unwrap();
        let (stdout, _, _) = run_hook_subcommand_in_tempdir(
            workspace.path(),
            &["session-start"],
            "{}",
            &[
                ("HOME", if cfg!(windows) { "" } else { home_path }),
                ("USERPROFILE", home_path),
                ("CLAUDE_CONFIG_DIR", claude.to_str().unwrap()),
                ("SYMFORGE_HOME", home_path),
            ],
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(stdout.trim()).unwrap()["hookSpecificOutput"]
                ["hookEventName"],
            "SessionStart"
        );
    };
    run_session_start();

    let refreshed = std::fs::read_to_string(&guidance).unwrap();
    assert!(!refreshed.contains("old workflow"));
    assert!(refreshed.contains(&format!("<!-- symforge-version: {current_version} -->")));
    assert!(refreshed.starts_with(before));
    assert!(refreshed.ends_with(after));
    assert_eq!(std::fs::read_to_string(&agents).unwrap(), future);
    assert_eq!(
        std::fs::read_to_string(&custom_skill).unwrap(),
        "personal skill"
    );
    assert_eq!(
        std::fs::read_to_string(&settings).unwrap(),
        r#"{"personal":"setting"}"#
    );
    assert_eq!(
        std::fs::read_to_string(&local).unwrap(),
        "<!-- SYMFORGE START -->\nlocal notes"
    );
    let installed = std::fs::read_to_string(&skill).unwrap();
    assert!(installed.contains("name: code-mode"));
    for text in [&installed, &refreshed] {
        for step in [
            "code_search(query=\"reindex\")",
            "add=True",
            "project_id",
            "no API fees",
        ] {
            assert!(text.contains(step), "missing {step}");
        }
    }
    assert!(
        !std::fs::read_to_string(&reference)
            .unwrap()
            .contains("stale reference")
    );

    std::fs::write(
        &agents,
        "Codex notes\n<!-- SYMFORGE START -->\n## SymForge MCP — task-to-tool map\nlegacy workflow\n<!-- SYMFORGE END -->\n",
    )
    .unwrap();
    let current_claude = refreshed.replace("SymForge runs in code mode:", "Current version text:");
    std::fs::write(&guidance, &current_claude).unwrap();
    run_session_start();
    assert_eq!(std::fs::read_to_string(&guidance).unwrap(), current_claude);
    let refreshed_agents = std::fs::read_to_string(&agents).unwrap();
    assert!(refreshed_agents.starts_with("Codex notes\n"));
    assert!(refreshed_agents.contains(&format!("<!-- symforge-version: {current_version} -->")));
    assert!(refreshed_agents.contains("Direct tools:"));
    assert!(refreshed_agents.contains("code_search(query=\"reindex\")"));
    assert!(!refreshed_agents.contains("legacy workflow"));
    assert!(!codex.join("skills").exists());
}

/// A session that starts while the index is still loading gets the one-line
/// initial-indexing notice instead of empty context, and never the 503 body.
#[test]
fn run_hook_session_start_while_indexing_injects_the_initial_indexing_notice() {
    const PARTIAL_MARKER: &str = "partial-index-context-must-not-escape";

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let port = listener
        .local_addr()
        .expect("mock sidecar local_addr")
        .port();
    let mock = thread::spawn(move || {
        serve_mock_http_response(listener, "503 Service Unavailable", PARTIAL_MARKER)
    });

    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), port);

    let (stdout, log, _stderr) = run_hook_subcommand_in_tempdir(
        tmp.path(),
        &["session-start"],
        "{}",
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    mock.join().expect("mock sidecar thread joins");

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid JSON");
    assert_eq!(
        parsed["hookSpecificOutput"]["hookEventName"],
        "SessionStart"
    );
    let context = parsed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("additionalContext is a string");
    assert!(
        context.starts_with("symforge: ")
            && context.contains("indexing of this project is in progress"),
        "a loading index must be announced in one line; got:\n{stdout}"
    );
    assert!(
        !stdout.contains(PARTIAL_MARKER),
        "503 body leaked:\n{stdout}"
    );
    assert!(
        log.contains("\tsidecar-error"),
        "the refusal keeps its honest outcome lane; got:\n{log}"
    );
}

#[test]
fn run_hook_session_start_waits_for_a_server_that_is_still_starting() {
    const MAP_MARKER: &str = "repo-map-from-a-server-that-started-late";

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let port = listener
        .local_addr()
        .expect("mock sidecar local_addr")
        .port();
    let mock = thread::spawn(move || serve_mock_http_response(listener, "200 OK", MAP_MARKER));

    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    let late_descriptor = {
        let home = home.path().to_path_buf();
        let root = tmp.path().to_path_buf();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(600));
            write_sidecar_descriptor(&home, &root, port);
        })
    };

    let (stdout, log, _stderr) = run_hook_subcommand_in_tempdir(
        tmp.path(),
        &["session-start"],
        r#"{"session_id":"cold-start"}"#,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    late_descriptor.join().expect("descriptor writer joins");
    mock.join().expect("mock sidecar thread joins");

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid JSON");
    assert_eq!(
        parsed["hookSpecificOutput"]["additionalContext"], MAP_MARKER,
        "the first session gets its map once the server is up; log:\n{log}"
    );
    assert!(log.contains("\trepo-start\trouted"), "{log}");
    assert!(!log.contains("sidecar_port_missing"), "{log}");
    assert!(
        log.contains("\twaited_ms="),
        "the row records the time spent waiting for the server; got:\n{log}"
    );
}

#[test]
fn run_hook_session_start_without_any_server_gives_up_inside_the_hook_budget() {
    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    let started = Instant::now();

    let (stdout, _, _) = run_hook_subcommand_in_tempdir(
        tmp.path(),
        &["session-start"],
        r#"{"session_id":"no-server"}"#,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid JSON");
    assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    assert!(
        started.elapsed() < Duration::from_millis(4_000),
        "the session-start entry allows 5 s; took {:?}",
        started.elapsed()
    );
}

#[test]
fn run_hook_index_not_ready_fails_open_as_sidecar_error() {
    const PARTIAL_MARKER: &str = "partial-index-context-must-not-escape";

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let port = listener
        .local_addr()
        .expect("mock sidecar local_addr")
        .port();
    let mock = thread::spawn(move || {
        serve_mock_http_response(listener, "503 Service Unavailable", PARTIAL_MARKER)
    });

    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), port);

    let (stdout, log, stderr) = run_hook_in_tempdir_with_env_and_stderr(
        tmp.path(),
        READ_PAYLOAD,
        &[
            ("SYMFORGE_HOME", home.path().to_string_lossy().as_ref()),
            ("SYMFORGE_HOOK_VERBOSE", "1"),
        ],
    );
    mock.join().expect("mock sidecar thread joins");

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
    assert_eq!(parsed["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    assert_eq!(
        parsed["hookSpecificOutput"]["additionalContext"], "",
        "an index-loading refusal must fail open with empty context"
    );
    assert!(
        !stdout.contains(PARTIAL_MARKER),
        "503 response body must not be injected into hook context; got:\n{stdout}"
    );
    assert!(
        log.contains("\tsource-read\tsidecar-error"),
        "an index-loading refusal must use the honest sidecar-error lane; \
         stderr:\n{stderr}\nlog:\n{log}"
    );
    assert!(
        !log.contains("sidecar_port_stale"),
        "an index-loading refusal must not suggest restarting a live sidecar; got:\n{log}"
    );
    assert!(
        log.contains("\treason=index_not_ready\t"),
        "SF-ADOPT-02: the refusal reason must be persisted; got:\n{log}"
    );
    assert!(
        stderr.contains("index not ready"),
        "verbose diagnostics must name the live-but-loading condition; got:\n{stderr}"
    );
    assert!(
        !stderr.contains("sidecar not running"),
        "a live sidecar's 503 must not emit the restart diagnostic; got:\n{stderr}"
    );
    let hint_marker = symforge::paths::control_state_path(
        &symforge::domain::ControlStateDir::new(home.path().to_path_buf()),
        "hook-hint-shown",
    );
    assert!(
        !hint_marker.exists(),
        "an index-loading refusal must not create the sidecar restart-hint marker"
    );
}

#[test]
fn run_hook_local_http_500_fails_open_as_http_failure_without_restart_hint() {
    const ERROR_MARKER: &str = "live-sidecar-500-body-must-not-escape";

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let port = listener
        .local_addr()
        .expect("mock sidecar local_addr")
        .port();
    let mock = thread::spawn(move || {
        serve_mock_http_response(listener, "500 Internal Server Error", ERROR_MARKER)
    });

    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), port);

    let (stdout, log, stderr) = run_hook_in_tempdir_with_env_and_stderr(
        tmp.path(),
        READ_PAYLOAD,
        &[
            ("SYMFORGE_HOME", home.path().to_string_lossy().as_ref()),
            ("SYMFORGE_HOOK_VERBOSE", "1"),
        ],
    );
    mock.join().expect("mock sidecar thread joins");

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
    assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    assert!(!stdout.contains(ERROR_MARKER));
    assert!(
        log.contains("\tsource-read\tsidecar-error"),
        "a live sidecar's 500 must use the HTTP-error lane; stderr:\n{stderr}\nlog:\n{log}"
    );
    assert!(!log.contains("sidecar_port_stale"));
    assert!(
        log.contains("\treason=http_failure\t"),
        "SF-ADOPT-02: the refusal reason must be persisted; got:\n{log}"
    );
    assert!(stderr.contains("outcome=SidecarError reason=http_failure"));
    assert!(!stderr.contains("sidecar not running"));
    assert!(!stderr.contains("restart_sidecar"));
    let hint_marker = symforge::paths::control_state_path(
        &symforge::domain::ControlStateDir::new(home.path().to_path_buf()),
        "hook-hint-shown",
    );
    assert!(!hint_marker.exists());
}

#[test]
fn run_hook_root_conflict_fails_open_without_stale_sidecar_hint() {
    const CONFLICT_MARKER: &str = "wrong-project-context-must-not-escape";

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let port = listener
        .local_addr()
        .expect("mock sidecar local_addr")
        .port();
    let mock =
        thread::spawn(move || serve_mock_http_response(listener, "409 Conflict", CONFLICT_MARKER));

    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), port);
    let (stdout, log, stderr) = run_hook_in_tempdir_with_env_and_stderr(
        tmp.path(),
        READ_PAYLOAD,
        &[
            ("SYMFORGE_HOME", home.path().to_string_lossy().as_ref()),
            ("SYMFORGE_HOOK_VERBOSE", "1"),
        ],
    );
    mock.join().expect("mock sidecar thread joins");

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
    assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    assert!(!stdout.contains(CONFLICT_MARKER));
    assert!(log.contains("\tsource-read\tsidecar-error"));
    assert!(
        log.contains("\treason=root_conflict\t"),
        "SF-ADOPT-02: the refusal reason must be persisted; got:\n{log}"
    );
    assert!(!log.contains("sidecar_port_stale"));
    assert!(stderr.contains("root conflict"));
    assert!(!stderr.contains("sidecar not running"));
    let hint_marker = symforge::paths::control_state_path(
        &symforge::domain::ControlStateDir::new(home.path().to_path_buf()),
        "hook-hint-shown",
    );
    assert!(!hint_marker.exists());
}

#[test]
fn run_hook_index_not_ready_uses_ready_daemon_fallback() {
    const PARTIAL_MARKER: &str = "partial-local-sidecar-context-must-not-escape";

    let sidecar = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let sidecar_port = sidecar
        .local_addr()
        .expect("mock sidecar local_addr")
        .port();
    let sidecar_thread = thread::spawn(move || {
        serve_mock_http_response(sidecar, "503 Service Unavailable", PARTIAL_MARKER)
    });

    let daemon = TcpListener::bind("127.0.0.1:0").expect("bind mock daemon listener");
    let daemon_port = daemon.local_addr().expect("daemon local_addr").port();
    let tmp = TempDir::new().expect("tempdir creation");
    let canonical_root = canonical_root_for_mock(tmp.path());
    let project_id = project_id_for_mock(tmp.path());
    let daemon_thread =
        thread::spawn(move || serve_mock_daemon(daemon, &canonical_root, &project_id));

    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), sidecar_port);
    write_daemon_port(home.path(), daemon_port);

    let (stdout, log) = run_hook_in_tempdir_with_env(
        tmp.path(),
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    sidecar_thread
        .join()
        .expect("mock loading sidecar thread joins");
    daemon_thread.join().expect("mock daemon thread joins");

    assert!(
        stdout.contains(ENRICHED_MARKER),
        "a ready daemon must enrich when the selected local sidecar is still loading; got:\n{stdout}"
    );
    assert!(
        !stdout.contains(PARTIAL_MARKER),
        "the local 503 body must never be injected; got:\n{stdout}"
    );
    assert!(
        log.contains("mock-session\tsource-read\tdaemon-fallback"),
        "daemon-routed enrichment must be attributed to the daemon session; got:\n{log}"
    );
}

#[test]
fn run_hook_daemon_index_not_ready_uses_daemon_session_error() {
    const LOCAL_PARTIAL: &str = "partial-local-context-must-not-escape";
    const DAEMON_PARTIAL: &str = "partial-daemon-context-must-not-escape";

    let sidecar = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let sidecar_port = sidecar
        .local_addr()
        .expect("mock sidecar local_addr")
        .port();
    let sidecar_thread = thread::spawn(move || {
        serve_mock_http_response(sidecar, "503 Service Unavailable", LOCAL_PARTIAL)
    });

    let daemon = TcpListener::bind("127.0.0.1:0").expect("bind mock daemon listener");
    let daemon_port = daemon.local_addr().expect("daemon local_addr").port();
    let tmp = TempDir::new().expect("tempdir creation");
    let canonical_root = canonical_root_for_mock(tmp.path());
    let project_id = project_id_for_mock(tmp.path());
    let daemon_thread = thread::spawn(move || {
        serve_mock_daemon_with_enrichment(
            daemon,
            &canonical_root,
            &project_id,
            "503 Service Unavailable",
            DAEMON_PARTIAL,
        )
    });

    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), sidecar_port);
    write_daemon_port(home.path(), daemon_port);

    let (stdout, log) = run_hook_in_tempdir_with_env(
        tmp.path(),
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    sidecar_thread
        .join()
        .expect("mock loading sidecar thread joins");
    daemon_thread.join().expect("mock daemon thread joins");

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
    assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    assert!(!stdout.contains(LOCAL_PARTIAL));
    assert!(!stdout.contains(DAEMON_PARTIAL));
    assert!(
        log.contains("mock-session\tsource-read\tsidecar-error"),
        "the daemon's 503 must be attributed to the daemon session; got:\n{log}"
    );
    assert!(!log.contains("sidecar_port_stale"));
    assert!(!log.contains("restart_sidecar"));
}

#[test]
fn run_hook_daemon_root_conflict_uses_daemon_session_error() {
    const LOCAL_PARTIAL: &str = "partial-local-context-before-daemon-conflict";
    const DAEMON_CONFLICT: &str = "wrong-project-daemon-context-must-not-escape";

    let sidecar = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let sidecar_port = sidecar
        .local_addr()
        .expect("mock sidecar local_addr")
        .port();
    let sidecar_thread = thread::spawn(move || {
        serve_mock_http_response(sidecar, "503 Service Unavailable", LOCAL_PARTIAL)
    });

    let daemon = TcpListener::bind("127.0.0.1:0").expect("bind mock daemon listener");
    let daemon_port = daemon.local_addr().expect("daemon local_addr").port();
    let tmp = TempDir::new().expect("tempdir creation");
    let canonical_root = canonical_root_for_mock(tmp.path());
    let project_id = project_id_for_mock(tmp.path());
    let daemon_thread = thread::spawn(move || {
        serve_mock_daemon_with_enrichment(
            daemon,
            &canonical_root,
            &project_id,
            "409 Conflict",
            DAEMON_CONFLICT,
        )
    });

    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), sidecar_port);
    write_daemon_port(home.path(), daemon_port);
    let (stdout, log, stderr) = run_hook_in_tempdir_with_env_and_stderr(
        tmp.path(),
        READ_PAYLOAD,
        &[
            ("SYMFORGE_HOME", home.path().to_string_lossy().as_ref()),
            ("SYMFORGE_HOOK_VERBOSE", "1"),
        ],
    );
    sidecar_thread
        .join()
        .expect("mock loading sidecar thread joins");
    daemon_thread.join().expect("mock daemon thread joins");

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
    assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    assert!(!stdout.contains(LOCAL_PARTIAL));
    assert!(!stdout.contains(DAEMON_CONFLICT));
    assert!(log.contains("mock-session\tsource-read\tsidecar-error"));
    assert!(!log.contains("sidecar_port_stale"));
    assert!(stderr.contains("reason=root_conflict"));
    assert!(!stderr.contains("restart_sidecar"));
}

#[test]
fn run_hook_initial_daemon_index_not_ready_fails_open_without_retry() {
    const DAEMON_PARTIAL: &str = "initial-daemon-partial-context-must-not-escape";

    let daemon = TcpListener::bind("127.0.0.1:0").expect("bind mock daemon listener");
    let daemon_port = daemon.local_addr().expect("daemon local_addr").port();
    let tmp = TempDir::new().expect("tempdir creation");
    let canonical_root = canonical_root_for_mock(tmp.path());
    let project_id = project_id_for_mock(tmp.path());
    let expected_project_id = project_id.clone();
    let daemon_thread = thread::spawn(move || {
        serve_initially_discovered_loading_daemon(
            daemon,
            &canonical_root,
            &project_id,
            DAEMON_PARTIAL,
        )
    });

    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_port(home.path(), daemon_port);
    let (stdout, log) = run_hook_in_tempdir_with_env(
        tmp.path(),
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let daemon_requests = daemon_thread.join().expect("mock daemon thread joins");
    let safe_routes = daemon_requests
        .iter()
        .map(|path| {
            let route = path.split('?').next().unwrap_or(path);
            if route == "/v1/projects" {
                "/v1/projects"
            } else if route.starts_with("/v1/projects/") && route.ends_with("/sessions") {
                "/v1/projects/{id}/sessions"
            } else if route.starts_with("/v1/sessions/") && route.ends_with("/sidecar/outline") {
                "/v1/sessions/{id}/sidecar/outline"
            } else {
                "<other-route>"
            }
        })
        .collect::<Vec<_>>();
    let safe_events = log
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.split('\t').take(4).collect::<Vec<_>>().join("|"))
        .collect::<Vec<_>>();

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
    assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    assert!(!stdout.contains(DAEMON_PARTIAL));
    assert!(
        log.contains("mock-session\tsource-read\tsidecar-error"),
        "the initially selected daemon's 503 must use its own session; routes={safe_routes:?}; events={safe_events:?}"
    );
    assert!(!log.contains("sidecar_port_stale"));
    let project_sessions_route = format!("/v1/projects/{expected_project_id}/sessions");
    assert_request_routes(
        &daemon_requests,
        &[
            "/v1/projects",
            project_sessions_route.as_str(),
            "/v1/sessions/mock-session/sidecar/outline",
        ],
        "initial daemon discovery",
    );
    assert!(
        daemon_requests
            .last()
            .is_some_and(|path| path.contains("caller_root=")),
        "the initially discovered daemon request must retain the root fence; got {daemon_requests:?}"
    );
}

#[test]
fn run_hook_daemon_descriptor_index_not_ready_is_not_retried() {
    const DAEMON_PARTIAL: &str = "descriptor-daemon-partial-context-must-not-escape";

    let daemon = TcpListener::bind("127.0.0.1:0").expect("bind mock daemon listener");
    let daemon_port = daemon.local_addr().expect("daemon local_addr").port();
    let tmp = TempDir::new().expect("tempdir creation");
    let canonical_root = canonical_root_for_mock(tmp.path());
    let project_id = project_id_for_mock(tmp.path());
    let daemon_thread = thread::spawn(move || {
        serve_descriptor_selected_loading_daemon(
            daemon,
            &canonical_root,
            &project_id,
            DAEMON_PARTIAL,
        )
    });

    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_session_descriptor(home.path(), tmp.path(), daemon_port, "mock-session");
    // Keep daemon discovery available so the regression would make a second
    // enrichment request instead of merely failing to find a fallback port.
    write_daemon_port(home.path(), daemon_port);

    let (stdout, log) = run_hook_in_tempdir_with_env(
        tmp.path(),
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let enrichment_requests = daemon_thread.join().expect("mock daemon thread joins");

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
    assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    assert!(!stdout.contains(DAEMON_PARTIAL));
    assert_eq!(
        enrichment_requests, 1,
        "a descriptor-selected daemon must not be rediscovered and called twice after 503"
    );
    assert!(log.contains("mock-session\tsource-read\tsidecar-error"));
    assert!(!log.contains("sidecar_port_stale"));
}

#[test]
fn run_hook_empty_descriptor_session_503_routes_locally_then_falls_back() {
    assert_blank_descriptor_session_routes_locally_then_falls_back(
        "",
        "503 Service Unavailable",
        "empty-session-local-503-must-not-escape",
    );
}

#[test]
fn run_hook_whitespace_descriptor_session_409_routes_locally_then_falls_back() {
    assert_blank_descriptor_session_routes_locally_then_falls_back(
        " \t ",
        "409 Conflict",
        "whitespace-session-local-409-must-not-escape",
    );
}

fn assert_blank_descriptor_session_routes_locally_then_falls_back(
    descriptor_session_id: &str,
    initial_status: &'static str,
    initial_body: &'static str,
) {
    let initial = TcpListener::bind("127.0.0.1:0").expect("bind descriptor endpoint");
    let initial_port = initial.local_addr().expect("descriptor local_addr").port();
    let initial_thread = thread::spawn(move || {
        serve_recording_descriptor_endpoint(initial, initial_status, initial_body)
    });

    let fallback = TcpListener::bind("127.0.0.1:0").expect("bind fallback daemon");
    let fallback_port = fallback.local_addr().expect("fallback local_addr").port();
    let tmp = TempDir::new().expect("tempdir creation");
    let canonical_root = canonical_root_for_mock(tmp.path());
    let project_id = project_id_for_mock(tmp.path());
    let expected_project_id = project_id.clone();
    let sessions_json = serde_json::json!([
        {"session_id":"fresh-session","project_id":project_id.as_str(),"last_seen_at_unix_secs":1}
    ])
    .to_string();
    let fallback_thread = thread::spawn(move || {
        serve_recording_daemon(
            fallback,
            &canonical_root,
            &project_id,
            &sessions_json,
            "fresh-session",
        )
    });

    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_session_descriptor(home.path(), tmp.path(), initial_port, descriptor_session_id);
    write_daemon_port(home.path(), fallback_port);

    let (stdout, log) = run_hook_in_tempdir_with_env(
        tmp.path(),
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let initial_requests = initial_thread
        .join()
        .expect("descriptor endpoint thread joins");
    let fallback_requests = fallback_thread
        .join()
        .expect("fallback daemon thread joins");

    assert!(
        stdout.contains(ENRICHED_MARKER),
        "a blank descriptor session id must remain local and permit one daemon fallback; got:\n{stdout}"
    );
    assert!(
        !stdout.contains(initial_body),
        "the initial refusal body must never escape into hook context; got:\n{stdout}"
    );
    assert!(
        log.contains("fresh-session\tsource-read\tdaemon-fallback"),
        "the successful fallback must be attributed to the discovered daemon session; got:\n{log}"
    );

    assert_request_routes(
        &initial_requests,
        &["/health", "/outline"],
        "blank-session descriptor endpoint",
    );
    let local_request = initial_requests
        .last()
        .expect("local enrichment request must exist");
    assert!(
        local_request.contains("path=") && local_request.contains("caller_root="),
        "the local request must preserve both source path and root fence; got {local_request:?}"
    );
    let project_sessions_route = format!("/v1/projects/{expected_project_id}/sessions");
    assert_request_routes(
        &fallback_requests,
        &[
            "/v1/projects",
            project_sessions_route.as_str(),
            "/v1/sessions/fresh-session/sidecar/outline",
        ],
        "blank-session daemon fallback",
    );
    assert!(
        fallback_requests
            .last()
            .is_some_and(|path| path.contains("caller_root=")),
        "the fallback enrichment request must retain the root fence; got {fallback_requests:?}"
    );
}

#[test]
fn run_hook_daemon_descriptor_404_rediscovers_different_session() {
    assert_descriptor_daemon_failure_rediscovers_different_session(
        "404 Not Found",
        "closed-descriptor-session-must-not-escape",
    );
}

#[test]
fn run_hook_daemon_descriptor_409_rediscovers_different_session() {
    assert_descriptor_daemon_failure_rediscovers_different_session(
        "409 Conflict",
        "conflicted-descriptor-session-must-not-escape",
    );
}

fn assert_descriptor_daemon_failure_rediscovers_different_session(
    initial_status: &'static str,
    initial_body: &'static str,
) {
    let initial = TcpListener::bind("127.0.0.1:0").expect("bind descriptor daemon");
    let initial_port = initial
        .local_addr()
        .expect("descriptor daemon local_addr")
        .port();
    let initial_thread = thread::spawn(move || {
        serve_recording_descriptor_endpoint(initial, initial_status, initial_body)
    });

    let fallback = TcpListener::bind("127.0.0.1:0").expect("bind alternate daemon");
    let fallback_port = fallback.local_addr().expect("alternate local_addr").port();
    let tmp = TempDir::new().expect("tempdir creation");
    let canonical_root = canonical_root_for_mock(tmp.path());
    let project_id = project_id_for_mock(tmp.path());
    let expected_project_id = project_id.clone();
    let sessions_json = serde_json::json!([
        {"session_id":"stale-session","project_id":project_id.as_str(),"last_seen_at_unix_secs":2},
        {"session_id":"fresh-session","project_id":project_id.as_str(),"last_seen_at_unix_secs":1}
    ])
    .to_string();
    let fallback_thread = thread::spawn(move || {
        serve_recording_daemon(
            fallback,
            &canonical_root,
            &project_id,
            &sessions_json,
            "fresh-session",
        )
    });

    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_session_descriptor(home.path(), tmp.path(), initial_port, "stale-session");
    write_daemon_port(home.path(), fallback_port);

    let (stdout, log) = run_hook_in_tempdir_with_env(
        tmp.path(),
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let initial_requests = initial_thread
        .join()
        .expect("descriptor daemon thread joins");
    let fallback_requests = fallback_thread
        .join()
        .expect("alternate daemon thread joins");

    assert!(
        stdout.contains(ENRICHED_MARKER),
        "a closed or conflicted descriptor session must recover through a different active session; got:\n{stdout}"
    );
    assert!(
        !stdout.contains(initial_body),
        "the failed descriptor session body must never escape into hook context; got:\n{stdout}"
    );
    assert!(
        log.contains("fresh-session\tsource-read\tdaemon-fallback"),
        "the recovered request must be attributed to the alternate session; got:\n{log}"
    );

    assert_request_routes(
        &initial_requests,
        &["/health", "/v1/sessions/stale-session/sidecar/outline"],
        "descriptor-selected daemon",
    );
    assert!(
        initial_requests
            .last()
            .is_some_and(|path| path.contains("caller_root=")),
        "the failed descriptor request must be root-fenced; got {initial_requests:?}"
    );
    let project_sessions_route = format!("/v1/projects/{expected_project_id}/sessions");
    assert_request_routes(
        &fallback_requests,
        &[
            "/v1/projects",
            project_sessions_route.as_str(),
            "/v1/sessions/fresh-session/sidecar/outline",
        ],
        "alternate daemon discovery",
    );
    assert!(
        fallback_requests
            .last()
            .is_some_and(|path| path.contains("caller_root=")),
        "the alternate daemon request must retain the root fence; got {fallback_requests:?}"
    );
}

/// Pin the stale-sidecar daemon-fallback path: the sidecar port file points
/// at a dead listener (HTTP times out), but a live mock daemon is reachable
/// via `SYMFORGE_HOME`. The hook must route the SAME enrichment request
/// through the daemon and emit ENRICHED output — never a bare pass-through.
///
/// Regression guard for the asymmetry where `run_hook` only attempted the
/// daemon fallback on a MISSING port file, silently failing open whenever the
/// port file existed but the sidecar was dead.
#[test]
fn run_hook_stale_sidecar_with_live_daemon_routes_via_daemon_fallback() {
    // 1. Dead sidecar: bind-and-hold a port that never accepts, so the
    //    first request runs out of its share of the budget and the hook
    //    falls back to the daemon with the rest.
    let dead_sidecar = TcpListener::bind("127.0.0.1:0").expect("bind dead sidecar listener");
    let stale_port = dead_sidecar
        .local_addr()
        .expect("dead sidecar local_addr")
        .port();

    // 2. Live mock daemon serving the three fallback endpoints + enrichment.
    let daemon = TcpListener::bind("127.0.0.1:0").expect("bind mock daemon listener");
    let daemon_port = daemon.local_addr().expect("daemon local_addr").port();

    // The repo cwd whose canonical root the daemon must advertise.
    let tmp = TempDir::new().expect("tempdir creation");

    // The daemon process matches projects by canonical root (same
    // canonicalization + normalization the hook applies), so advertise the
    // canonicalized tempdir.
    let canonical_root = canonical_root_for_mock(tmp.path());
    let project_id = project_id_for_mock(tmp.path());

    // SYMFORGE_HOME hosts the daemon port file the hook's daemon fallback reads.
    let home = TempDir::new().expect("home tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), stale_port);
    write_daemon_port(home.path(), daemon_port);

    let daemon_thread =
        thread::spawn(move || serve_mock_daemon(daemon, &canonical_root, &project_id));

    let (stdout, log) = run_hook_in_tempdir_with_env(
        tmp.path(),
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );

    drop(dead_sidecar);
    let _ = daemon_thread.join();

    // The enriched marker body served by the mock daemon must reach stdout —
    // proves the hook served the daemon's enriched result, not a fail-open.
    assert!(
        stdout.contains(ENRICHED_MARKER),
        "stdout must contain the daemon-served enriched body marker \
         `{ENRICHED_MARKER}` (regression: stale-sidecar path failed open \
         instead of routing through the daemon); got:\n{stdout}"
    );
    // The adoption log must record the degraded-but-routed state honestly.
    assert!(
        log.contains("mock-session\tsource-read\tdaemon-fallback"),
        "log must contain a tab-separated `source-read\\tdaemon-fallback` \
         entry (regression: stale sidecar served via daemon must record \
         DaemonFallback, not no-sidecar); got:\n{log}"
    );
    assert!(
        !log.contains("\tsource-read\tno-sidecar"),
        "stale sidecar with a live daemon must NOT record no-sidecar; got:\n{log}"
    );
}

fn adoption_row_columns<'a>(log: &'a str, lane: &str) -> Vec<(&'a str, &'a str)> {
    let row = log
        .lines()
        .find(|line| line.contains(lane))
        .unwrap_or_else(|| panic!("no `{lane}` row in adoption log:\n{log}"));
    row.split('\t')
        .filter_map(|column| column.split_once('='))
        .collect()
}

fn adoption_column<'a>(columns: &[(&'a str, &'a str)], key: &str) -> Option<&'a str> {
    columns
        .iter()
        .find_map(|(name, value)| (*name == key).then_some(*value))
}

fn hint_marker_path(home: &Path) -> std::path::PathBuf {
    symforge::paths::control_state_path(
        &symforge::domain::ControlStateDir::new(home.to_path_buf()),
        "hook-hint-shown",
    )
}

const SLOW_IMPACT_MARKER: &str = "IMPACT_ANSWERED_AFTER_TWO_SECONDS";
const EDIT_PAYLOAD: &str = r#"{"tool_name":"Edit","tool_input":{"file_path":"src/foo.rs"}}"#;

fn spawn_sidecar_answering_impact_after(
    delay: Duration,
    status: &'static str,
) -> (u16, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow sidecar listener");
    let port = listener.local_addr().expect("slow sidecar address").port();
    listener
        .set_nonblocking(true)
        .expect("set slow sidecar non-blocking");
    let mock = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("slow sidecar accept failed: {error}"),
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let request = read_http_request(&mut stream);
            if request.is_empty() {
                continue;
            }
            thread::sleep(delay);
            write_http_response(&mut stream, status, SLOW_IMPACT_MARKER);
            wait_for_mock_client_close(&mut stream);
            return request;
        }
        panic!("hook never asked the slow sidecar for impact");
    });
    (port, mock)
}

#[test]
fn run_hook_background_edit_waits_for_a_slow_impact_answer() {
    let (port, mock) = spawn_sidecar_answering_impact_after(Duration::from_secs(2), "200 OK");
    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), port);
    let (stdout, log, _) = run_hook_subcommand_in_tempdir(
        tmp.path(),
        &["--background"],
        EDIT_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let request = mock.join().expect("slow sidecar thread joins");

    assert!(
        request.starts_with("GET /impact"),
        "the hook must ask for impact; got:\n{request}"
    );
    assert!(
        stdout.contains(SLOW_IMPACT_MARKER),
        "a background after-edit hook must wait for a slow impact answer; got:\n{stdout}"
    );
    assert!(
        log.contains("\tpost-edit-impact\trouted"),
        "a served impact answer is routed work; got:\n{log}"
    );
}

#[test]
fn run_hook_pending_impact_records_the_wait_and_fails_open() {
    let (port, mock) = spawn_sidecar_answering_impact_after(Duration::ZERO, "202 Accepted");
    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), port);
    let (stdout, log, _) = run_hook_subcommand_in_tempdir(
        tmp.path(),
        &["--background"],
        r#"{"tool_name":"Edit","session_id":"claude-session-7","tool_input":{"file_path":"src/foo.rs"}}"#,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let request = mock.join().expect("pending sidecar thread joins");

    assert!(
        request.starts_with("GET /impact") && request.contains("&hook_session=claude-session-7"),
        "the hook names its Claude Code session so the follow-up reaches it; got:\n{request}"
    );
    assert!(
        stdout.contains(r#""additionalContext":"""#) && !stdout.contains(SLOW_IMPACT_MARKER),
        "a pending answer adds no context; got:\n{stdout}"
    );
    let columns = adoption_row_columns(&log, "\tpost-edit-impact\trouted");
    assert_eq!(adoption_column(&columns, "reason"), Some("impact_pending"));
    assert_eq!(adoption_column(&columns, "endpoint"), Some("/impact"));
    assert!(adoption_column(&columns, "elapsed_ms").is_some(), "{log}");
    assert!(adoption_column(&columns, "budget_ms").is_some(), "{log}");
}

#[test]
fn run_hook_foreground_edit_stops_at_the_short_budget() {
    let (port, mock) = spawn_sidecar_answering_impact_after(Duration::from_secs(2), "200 OK");
    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), port);
    let started = Instant::now();
    let (stdout, log, _) = run_hook_subcommand_in_tempdir(
        tmp.path(),
        &[],
        EDIT_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let wall = started.elapsed();
    mock.join().expect("slow sidecar thread joins");

    assert!(
        wall < Duration::from_secs(2),
        "an entry without --background may block the tool call, so it must not wait for the \
         slow answer; wall={wall:?}"
    );
    assert!(
        !stdout.contains(SLOW_IMPACT_MARKER),
        "the answer arrived after the hook stopped; got:\n{stdout}"
    );
    let columns = adoption_row_columns(&log, "\tpost-edit-impact\tsidecar-error");
    assert_eq!(adoption_column(&columns, "reason"), Some("timeout"));
    let budget_ms: u64 = adoption_column(&columns, "budget_ms")
        .expect("timeout row carries budget_ms")
        .parse()
        .expect("budget_ms is a number");
    assert!(
        (150..=175).contains(&budget_ms),
        "the row names the deadline the local sidecar request had: half of what was left of \
         the 300 ms budget when it was sent; budget_ms={budget_ms}"
    );
    let elapsed_ms: u64 = adoption_column(&columns, "elapsed_ms")
        .expect("timeout row carries elapsed_ms")
        .parse()
        .expect("elapsed_ms is a number");
    assert!(
        elapsed_ms <= 400,
        "a foreground hook stops within its 300 ms budget; elapsed_ms={elapsed_ms}"
    );
}

#[test]
fn run_hook_unanswered_read_reports_timeout_at_its_budget() {
    let silent_sidecar = TcpListener::bind("127.0.0.1:0").expect("bind silent sidecar");
    let sidecar_port = silent_sidecar.local_addr().expect("sidecar address").port();
    let silent_daemon = TcpListener::bind("127.0.0.1:0").expect("bind silent daemon");
    let daemon_port = silent_daemon.local_addr().expect("daemon address").port();

    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), sidecar_port);
    write_daemon_port(home.path(), daemon_port);

    let started = Instant::now();
    let (stdout, log, stderr) = run_hook_subcommand_in_tempdir(
        tmp.path(),
        &["--background"],
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let wall = started.elapsed();
    drop(silent_sidecar);
    drop(silent_daemon);

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
    assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    let columns = adoption_row_columns(&log, "\tsource-read\tsidecar-error");
    assert_eq!(
        adoption_column(&columns, "reason"),
        Some("timeout"),
        "an unanswered request is a timeout, not a missing sidecar; log:\n{log}"
    );
    assert_eq!(adoption_column(&columns, "endpoint"), Some("/outline"));
    let budget_ms: u64 = adoption_column(&columns, "budget_ms")
        .expect("timeout row carries budget_ms")
        .parse()
        .expect("budget_ms is a number");
    assert!(
        (500..=525).contains(&budget_ms),
        "the row names the deadline the local sidecar request had: half of what was left of \
         the 1 s budget when it was sent; budget_ms={budget_ms}"
    );
    let elapsed_ms: u64 = adoption_column(&columns, "elapsed_ms")
        .expect("timeout row carries elapsed_ms")
        .parse()
        .expect("elapsed_ms is a number");
    assert!(
        (900..=1300).contains(&elapsed_ms),
        "the read budget is 1 s; elapsed_ms={elapsed_ms}"
    );
    assert!(
        wall >= Duration::from_millis(900) && wall < Duration::from_secs(5),
        "the hook must give the read its whole budget and then stop; wall={wall:?}"
    );
    assert!(!log.contains("sidecar_port_stale"));
    assert!(
        !stderr.contains("symforge init"),
        "a server that is slow to answer must not be reported as missing; stderr:\n{stderr}"
    );
    assert!(!hint_marker_path(home.path()).exists());
}

#[test]
fn run_hook_refused_sidecar_without_daemon_prints_the_unreachable_hint_once() {
    let closed_port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind port to close");
        listener.local_addr().expect("closed port address").port()
    };
    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), closed_port);
    let env = [("SYMFORGE_HOME", home.path().to_string_lossy().into_owned())];
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();

    let (_, log, first_stderr) =
        run_hook_subcommand_in_tempdir(tmp.path(), &["--background"], READ_PAYLOAD, &env);
    let (_, _, second_stderr) =
        run_hook_subcommand_in_tempdir(tmp.path(), &["--background"], READ_PAYLOAD, &env);

    let columns = adoption_row_columns(&log, "\tsource-read\tno-sidecar");
    assert_eq!(
        adoption_column(&columns, "reason"),
        Some("sidecar_port_stale")
    );
    assert!(
        first_stderr.contains("No SymForge server answered on 127.0.0.1")
            && first_stderr.contains("symforge init"),
        "a refused sidecar with no daemon record must print the hint; stderr:\n{first_stderr}"
    );
    assert!(
        !second_stderr.contains("No SymForge server answered"),
        "the hint must not repeat inside its window; stderr:\n{second_stderr}"
    );
}

#[test]
fn run_hook_http_404_records_status_and_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sidecar listener");
    let port = listener.local_addr().expect("mock sidecar address").port();
    let mock =
        thread::spawn(move || serve_mock_http_response(listener, "404 Not Found", "not indexed"));
    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), port);

    let (_, log) = run_hook_in_tempdir_with_env(
        tmp.path(),
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    mock.join().expect("mock sidecar thread joins");

    let columns = adoption_row_columns(&log, "\tsource-read\tsidecar-error");
    assert_eq!(adoption_column(&columns, "reason"), Some("http_failure"));
    assert_eq!(adoption_column(&columns, "status"), Some("404"));
    assert_eq!(adoption_column(&columns, "endpoint"), Some("/outline"));
}

#[test]
fn run_hook_read_outside_workspace_sends_nothing() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind counting sidecar");
    let port = listener
        .local_addr()
        .expect("counting sidecar address")
        .port();
    listener
        .set_nonblocking(true)
        .expect("set counting sidecar non-blocking");
    let stop = Arc::new(AtomicBool::new(false));
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = {
        let stop = Arc::clone(&stop);
        let connections = Arc::clone(&connections);
        thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        connections.fetch_add(1, Ordering::SeqCst);
                        write_http_response(&mut stream, "404 Not Found", "");
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        })
    };

    let tmp = TempDir::new().expect("tempdir creation");
    let elsewhere = TempDir::new().expect("outside tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), tmp.path(), port);
    std::fs::write(home.path().join(ADOPTION_LOG_FILE), "").expect("seed adoption log");
    let outside = elsewhere.path().join("lib.rs");
    let payload = serde_json::json!({
        "tool_name": "Read",
        "tool_input": {"file_path": outside.to_string_lossy()},
    })
    .to_string();

    let (stdout, log) = run_hook_in_tempdir_with_env(
        tmp.path(),
        &payload,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    stop.store(true, Ordering::SeqCst);
    counter.join().expect("counting sidecar joins");

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
    assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    assert_eq!(
        connections.load(Ordering::SeqCst),
        0,
        "a file outside the workspace must not reach the sidecar"
    );
    assert!(
        log.is_empty(),
        "nothing was asked, so nothing is recorded; got:\n{log}"
    );
}

#[test]
fn run_hook_rows_carry_time_and_the_claude_session_id() {
    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    let payload =
        r#"{"tool_name":"Read","tool_input":{"file_path":"src/foo.rs"},"session_id":"probe-7_a"}"#;
    let before_ms = unix_millis();

    let (_, log, stderr) = run_hook_in_tempdir_with_env_and_stderr(
        tmp.path(),
        payload,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );

    let columns = adoption_row_columns(&log, "\tsource-read\tno-sidecar");
    assert_eq!(
        adoption_column(&columns, "reason"),
        Some("sidecar_port_missing"),
        "with no daemon port record the row keeps its cause; log:\n{log}"
    );
    assert_eq!(adoption_column(&columns, "hook_session"), Some("probe-7_a"));
    let ts: u128 = adoption_column(&columns, "ts")
        .unwrap_or_else(|| panic!("every row carries ts=; log:\n{log}"))
        .parse()
        .expect("ts is unix milliseconds");
    assert!(
        ts >= before_ms && ts <= unix_millis(),
        "ts={ts} must fall inside the hook run"
    );
    assert!(
        stderr.contains("No SymForge server answered"),
        "no daemon port record still prints the unreachable hint; stderr:\n{stderr}"
    );
}

#[test]
fn run_hook_without_any_server_records_one_missing_row_per_claude_session() {
    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    let env = [("SYMFORGE_HOME", home.path().to_string_lossy().into_owned())];
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let payload_for = |session: &str| {
        format!(
            r#"{{"tool_name":"Read","tool_input":{{"file_path":"src/foo.rs"}},"session_id":"{session}"}}"#
        )
    };

    for session in ["probe-a", "probe-a", "probe-a", "probe-b", "probe-b"] {
        let (stdout, _, _) =
            run_hook_subcommand_in_tempdir(tmp.path(), &[], &payload_for(session), &env);
        let parsed: serde_json::Value =
            serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
        assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    }

    let log = std::fs::read_to_string(home.path().join(ADOPTION_LOG_FILE)).expect("log readable");
    let missing_rows = |session: &str| {
        log.lines()
            .filter(|line| {
                line.contains("reason=sidecar_port_missing")
                    && line.contains(&format!("hook_session={session}"))
            })
            .count()
    };
    assert_eq!(
        (missing_rows("probe-a"), missing_rows("probe-b")),
        (1, 1),
        "with no SymForge server a Claude session records its missing-server row once; log:\n{log}"
    );
}

fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_millis()
}

struct ProjectDaemon {
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: thread::JoinHandle<Vec<String>>,
}

impl ProjectDaemon {
    fn start(projects_json: String, sessions_json: String) -> Self {
        Self::start_with_list_delay(projects_json, sessions_json, Duration::ZERO)
    }

    fn start_with_list_delay(
        projects_json: String,
        sessions_json: String,
        list_delay: Duration,
    ) -> Self {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind project daemon");
        let port = listener
            .local_addr()
            .expect("project daemon address")
            .port();
        listener
            .set_nonblocking(true)
            .expect("set project daemon non-blocking");
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut requests = Vec::new();
                let deadline = Instant::now() + Duration::from_secs(20);
                while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                    let (mut stream, _) = match listener.accept() {
                        Ok(pair) => pair,
                        Err(_) => {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                    };
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let request = read_http_request(&mut stream);
                    let Some(path) = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .map(str::to_string)
                    else {
                        continue;
                    };
                    let route = path.split('?').next().unwrap_or(&path).to_string();
                    requests.push(path);
                    let (status, body) = if route == "/health" {
                        ("200 OK", r#"{"project_count":1,"session_count":1,"daemon_version":"10.0.3","executable_path":"mock","auth_required":true,"pid":0}"#.to_string())
                    } else if route == "/v1/projects" {
                        thread::sleep(list_delay);
                        ("200 OK", projects_json.clone())
                    } else if route.starts_with("/v1/projects/") && route.ends_with("/sessions") {
                        ("200 OK", sessions_json.clone())
                    } else if route.starts_with("/v1/sessions/") && route.contains("/sidecar/") {
                        ("200 OK", ENRICHED_MARKER.to_string())
                    } else {
                        ("404 Not Found", String::new())
                    };
                    write_http_response(&mut stream, status, &body);
                    wait_for_mock_client_close(&mut stream);
                }
                requests
            })
        };
        Self { port, stop, thread }
    }

    fn finish(self) -> Vec<String> {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        self.thread.join().expect("project daemon thread joins")
    }
}

fn listed_project(root: &Path, session_count: usize) -> serde_json::Value {
    serde_json::json!({
        "project_id": project_id_for_mock(root),
        "canonical_root": canonical_root_for_mock(root),
        "session_count": session_count,
    })
}

fn query_value(request_path: &str, key: &str) -> Option<String> {
    let query = request_path.split_once('?')?.1;
    let prefix = format!("{key}=");
    let raw = query
        .split('&')
        .find_map(|pair| pair.strip_prefix(prefix.as_str()))?;
    let mut decoded = Vec::new();
    let mut bytes = raw.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            decoded.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

fn file_project_fixture() -> (TempDir, TempDir, std::path::PathBuf) {
    let project = TempDir::new().expect("project tempdir creation");
    let session_folder = TempDir::new().expect("session folder tempdir creation");
    std::fs::create_dir_all(project.path().join(".git")).expect("project .git");
    std::fs::create_dir_all(project.path().join("src")).expect("project src");
    let file = project.path().join("src").join("a.rs");
    std::fs::write(&file, "pub fn alpha() {}\n").expect("project source file");
    (project, session_folder, file)
}

fn read_payload_for(file: &Path, cwd: &Path) -> String {
    serde_json::json!({
        "tool_name": "Read",
        "tool_input": {"file_path": file.to_string_lossy()},
        "cwd": cwd.to_string_lossy(),
        "session_id": "probe",
    })
    .to_string()
}

fn assert_file_project_routed(with_descriptor: bool) {
    let (project, session_folder, file) = file_project_fixture();
    let project_id = project_id_for_mock(project.path());
    let sessions = serde_json::json!([
        {"session_id":"p-session","project_id":project_id.as_str(),"last_seen_at_unix_secs":1}
    ]);
    let daemon = ProjectDaemon::start(
        serde_json::json!([listed_project(project.path(), 1)]).to_string(),
        sessions.to_string(),
    );
    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_port(home.path(), daemon.port);
    if with_descriptor {
        write_daemon_session_descriptor(home.path(), project.path(), daemon.port, "p-session");
    }

    let (stdout, log, stderr) = run_hook_in_tempdir_with_env_and_stderr(
        session_folder.path(),
        &read_payload_for(&file, session_folder.path()),
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let requests = daemon.finish();

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid JSON");
    let context = parsed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("additionalContext is a string");
    let project_line = format!(
        "SymForge project: {} (not this session's folder)\n",
        canonical_root_for_mock(project.path())
    );
    assert!(
        context.starts_with(&project_line) && context.contains(ENRICHED_MARKER),
        "a file in another listed project must be answered by that project and named; \
         context:\n{context}\nstderr:\n{stderr}\nrequests: {requests:?}"
    );
    let enrichment = requests
        .iter()
        .find(|path| path.starts_with("/v1/sessions/p-session/sidecar/outline?"))
        .unwrap_or_else(|| panic!("no outline request to the project's session: {requests:?}"));
    assert_eq!(query_value(enrichment, "path").as_deref(), Some("src/a.rs"));
    let caller_root = query_value(enrichment, "caller_root").expect("caller_root is sent");
    assert_eq!(
        canonical_root_for_mock(Path::new(&caller_root)),
        canonical_root_for_mock(project.path()),
        "caller_root must be the file's project, not the session folder"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|path| path.as_str() == "/v1/projects")
            .count(),
        1,
        "the project list is read once per run: {requests:?}"
    );
    let lane = if with_descriptor {
        "p-session\tsource-read\trouted"
    } else {
        "p-session\tsource-read\tdaemon-fallback"
    };
    assert!(log.contains(lane), "expected `{lane}`; log:\n{log}");
}

#[test]
fn run_hook_read_in_another_listed_project_routes_to_its_session() {
    assert_file_project_routed(true);
}

#[test]
fn run_hook_read_in_another_listed_project_without_descriptor_uses_the_daemon() {
    assert_file_project_routed(false);
}

fn assert_file_read_asks_only_for_the_project_list(
    listed: &Path,
    file: &Path,
    session_folder: &Path,
) {
    let daemon = ProjectDaemon::start(
        serde_json::json!([listed_project(listed, 1)]).to_string(),
        "[]".to_string(),
    );
    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_port(home.path(), daemon.port);
    std::fs::write(home.path().join(ADOPTION_LOG_FILE), "").expect("seed adoption log");

    let (stdout, log, stderr) = run_hook_in_tempdir_with_env_and_stderr(
        session_folder,
        &read_payload_for(file, session_folder),
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let requests = daemon.finish();

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
    assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    assert_eq!(
        requests,
        ["/v1/projects"],
        "the project list must be asked exactly once and nothing else"
    );
    assert!(log.is_empty(), "no project, no row; got:\n{log}");
    assert!(stderr.is_empty(), "nothing on stderr; got:\n{stderr}");
}

#[test]
fn run_hook_read_in_no_listed_project_records_nothing() {
    let (project, session_folder, _) = file_project_fixture();
    let unlisted = TempDir::new().expect("unlisted tempdir creation");
    let file = unlisted.path().join("b.rs");
    std::fs::write(&file, "pub fn beta() {}\n").expect("unlisted source file");
    assert_file_read_asks_only_for_the_project_list(project.path(), &file, session_folder.path());
}

fn sessions_for(root: &Path, session_id: &str) -> String {
    serde_json::json!([
        {"session_id": session_id, "project_id": project_id_for_mock(root), "last_seen_at_unix_secs": 1}
    ])
    .to_string()
}

fn assert_outline_asked(requests: &[String], session_id: &str, path: &str, caller_root: &Path) {
    let prefix = format!("/v1/sessions/{session_id}/sidecar/outline?");
    let outline = requests
        .iter()
        .find(|request| request.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no outline request to {session_id}: {requests:?}"));
    assert_eq!(query_value(outline, "path").as_deref(), Some(path));
    let sent_root = query_value(outline, "caller_root").expect("caller_root is sent");
    assert_eq!(
        canonical_root_for_mock(Path::new(&sent_root)),
        canonical_root_for_mock(caller_root)
    );
}

fn hook_context(stdout: &str) -> String {
    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid JSON");
    parsed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("additionalContext is a string")
        .to_string()
}

#[test]
fn run_hook_read_in_an_unlisted_checkout_nested_in_a_listed_project_uses_that_project() {
    let (project, session_folder, _) = file_project_fixture();
    let worktree = project.path().join("vendor").join("x");
    std::fs::create_dir_all(worktree.join("src")).expect("nested checkout src");
    std::fs::write(worktree.join(".git"), "gitdir: elsewhere\n").expect("nested .git file");
    let file = worktree.join("src").join("a.rs");
    std::fs::write(&file, "pub fn gamma() {}\n").expect("nested source file");
    let daemon = ProjectDaemon::start(
        serde_json::json!([listed_project(project.path(), 1)]).to_string(),
        sessions_for(project.path(), "p-session"),
    );
    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_port(home.path(), daemon.port);

    let (stdout, log, _) = run_hook_in_tempdir_with_env_and_stderr(
        session_folder.path(),
        &read_payload_for(&file, session_folder.path()),
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let requests = daemon.finish();

    assert_outline_asked(&requests, "p-session", "vendor/x/src/a.rs", project.path());
    let context = hook_context(&stdout);
    assert!(
        context.starts_with(&format!(
            "SymForge project: {} (not this session's folder)\n",
            canonical_root_for_mock(project.path())
        )) && context.contains(ENRICHED_MARKER),
        "the listed project indexes the checkout nested in it; context:\n{context}"
    );
    assert!(
        log.contains("p-session\tsource-read\tdaemon-fallback"),
        "{log}"
    );
}

#[test]
fn run_hook_read_in_a_listed_checkout_inside_the_session_folder_routes_to_that_checkout() {
    let outer = TempDir::new().expect("outer tempdir creation");
    std::fs::create_dir_all(outer.path().join(".git")).expect("outer .git");
    let inner = outer.path().join("libs").join("inner");
    std::fs::create_dir_all(inner.join(".git")).expect("inner .git");
    std::fs::create_dir_all(inner.join("src")).expect("inner src");
    let file = inner.join("src").join("a.rs");
    std::fs::write(&file, "pub fn delta() {}\n").expect("inner source file");
    let daemon = ProjectDaemon::start(
        serde_json::json!([listed_project(outer.path(), 1), listed_project(&inner, 1)]).to_string(),
        sessions_for(&inner, "inner-session"),
    );
    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_port(home.path(), daemon.port);

    let (stdout, log, _) = run_hook_in_tempdir_with_env_and_stderr(
        outer.path(),
        &read_payload_for(&file, outer.path()),
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let requests = daemon.finish();

    assert_outline_asked(&requests, "inner-session", "src/a.rs", &inner);
    let context = hook_context(&stdout);
    assert!(
        context.starts_with(&format!(
            "SymForge project: {} (not this session's folder)\n",
            canonical_root_for_mock(&inner)
        )) && context.contains(ENRICHED_MARKER),
        "context:\n{context}"
    );
    assert!(
        log.contains("inner-session\tsource-read\tdaemon-fallback"),
        "{log}"
    );
}

#[test]
fn run_hook_read_from_a_session_subfolder_routes_to_the_enclosing_project() {
    let outer = TempDir::new().expect("outer tempdir creation");
    std::fs::create_dir_all(outer.path().join(".git")).expect("outer .git");
    let frontend = outer.path().join("frontend");
    std::fs::create_dir_all(&frontend).expect("frontend folder");
    let file = frontend.join("app.ts");
    std::fs::write(&file, "export const app = 1;\n").expect("frontend source file");
    let daemon = ProjectDaemon::start(
        serde_json::json!([listed_project(outer.path(), 1)]).to_string(),
        sessions_for(outer.path(), "outer-session"),
    );
    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_port(home.path(), daemon.port);

    let (stdout, log, _) = run_hook_in_tempdir_with_env_and_stderr(
        &frontend,
        &read_payload_for(&file, &frontend),
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let requests = daemon.finish();

    assert_outline_asked(&requests, "outer-session", "frontend/app.ts", outer.path());
    assert!(hook_context(&stdout).contains(ENRICHED_MARKER), "{stdout}");
    assert!(
        log.contains("outer-session\tsource-read\tdaemon-fallback"),
        "{log}"
    );
}

#[test]
fn run_hook_session_start_in_a_served_subfolder_does_not_wait_for_a_descriptor() {
    let outer = TempDir::new().expect("outer tempdir creation");
    std::fs::create_dir_all(outer.path().join(".git")).expect("outer .git");
    let frontend = outer.path().join("frontend");
    std::fs::create_dir_all(&frontend).expect("frontend folder");
    let daemon = ProjectDaemon::start(
        serde_json::json!([listed_project(outer.path(), 1)]).to_string(),
        sessions_for(outer.path(), "outer-session"),
    );
    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_port(home.path(), daemon.port);
    let started = Instant::now();

    let (stdout, log, _) = run_hook_subcommand_in_tempdir(
        &frontend,
        &["session-start"],
        r#"{"session_id":"warm-subfolder"}"#,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let elapsed = started.elapsed();
    daemon.finish();

    assert!(hook_context(&stdout).contains(ENRICHED_MARKER), "{stdout}");
    assert!(
        log.contains("outer-session\trepo-start\tdaemon-fallback"),
        "{log}"
    );
    assert!(
        !log.contains("waited_ms="),
        "a folder the daemon already serves must not wait for a descriptor; got:\n{log}"
    );
    assert!(
        elapsed < Duration::from_millis(4_000),
        "the session-start entry allows 5 s; took {elapsed:?}"
    );
}

const SLOW_PROJECT_LIST: Duration = Duration::from_millis(600);

#[test]
fn run_hook_slow_project_list_leaves_the_session_sidecar_its_share() {
    let session_folder = TempDir::new().expect("session tempdir creation");
    let inner = session_folder.path().join("libs").join("inner");
    std::fs::create_dir_all(inner.join("src")).expect("nested checkout src");
    std::fs::write(inner.join(".git"), "gitdir: elsewhere\n").expect("nested .git file");
    let file = inner.join("src").join("a.rs");
    std::fs::write(&file, "pub fn epsilon() {}\n").expect("nested source file");
    let (sidecar_port, sidecar) = spawn_sidecar_answering_impact_after(Duration::ZERO, "200 OK");
    let daemon =
        ProjectDaemon::start_with_list_delay("[]".to_string(), "[]".to_string(), SLOW_PROJECT_LIST);
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), session_folder.path(), sidecar_port);
    write_daemon_port(home.path(), daemon.port);

    let (stdout, log, _) = run_hook_subcommand_in_tempdir(
        session_folder.path(),
        &["--background"],
        &read_payload_for(&file, session_folder.path()),
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );

    assert!(
        hook_context(&stdout).contains(SLOW_IMPACT_MARKER),
        "a slow project list must not take the session sidecar's time; log:\n{log}"
    );
    let request = sidecar.join().expect("session sidecar thread joins");
    assert!(request.starts_with("GET /outline"), "{request}");
    daemon.finish();
}

#[test]
fn run_hook_slow_project_list_still_sends_the_project_request() {
    let (project, session_folder, file) = file_project_fixture();
    let (sidecar_port, sidecar) = spawn_sidecar_answering_impact_after(Duration::ZERO, "200 OK");
    let daemon = ProjectDaemon::start_with_list_delay(
        serde_json::json!([listed_project(project.path(), 0)]).to_string(),
        "[]".to_string(),
        SLOW_PROJECT_LIST,
    );
    let home = TempDir::new().expect("control-state tempdir creation");
    write_sidecar_descriptor(home.path(), project.path(), sidecar_port);
    write_daemon_port(home.path(), daemon.port);

    let (stdout, log, _) = run_hook_subcommand_in_tempdir(
        session_folder.path(),
        &["--background"],
        &read_payload_for(&file, session_folder.path()),
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );

    assert!(
        hook_context(&stdout).contains(SLOW_IMPACT_MARKER),
        "the project's sidecar must still be asked after a slow project list; log:\n{log}"
    );
    assert!(log.contains("\tsource-read\trouted"), "{log}");
    let request = sidecar.join().expect("project sidecar thread joins");
    assert!(request.starts_with("GET /outline"), "{request}");
    daemon.finish();
}

#[test]
fn run_hook_unusable_project_list_names_the_cause() {
    let (_project, session_folder, file) = file_project_fixture();
    let daemon = ProjectDaemon::start("not a project list".to_string(), "[]".to_string());
    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_port(home.path(), daemon.port);

    let (stdout, log, _) = run_hook_in_tempdir_with_env_and_stderr(
        session_folder.path(),
        &read_payload_for(&file, session_folder.path()),
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let requests = daemon.finish();

    assert_eq!(hook_context(&stdout), "");
    assert_eq!(requests, ["/v1/projects"]);
    let columns = adoption_row_columns(&log, "\tsource-read\tno-sidecar");
    assert_eq!(
        adoption_column(&columns, "reason"),
        Some("daemon_list_unusable"),
        "a daemon that answered with a list the hook cannot use is not a slow daemon; log:\n{log}"
    );
}

#[test]
fn run_hook_prompt_in_an_unlisted_folder_records_nothing_and_prints_no_hint() {
    let (project, session_folder, _) = file_project_fixture();
    let daemon = ProjectDaemon::start(
        serde_json::json!([listed_project(project.path(), 1)]).to_string(),
        "[]".to_string(),
    );
    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_port(home.path(), daemon.port);
    std::fs::write(home.path().join(ADOPTION_LOG_FILE), "").expect("seed adoption log");

    let (stdout, log, stderr) = run_hook_in_tempdir_with_env_and_stderr(
        session_folder.path(),
        r#"{"prompt":"explain alpha","session_id":"probe"}"#,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    let requests = daemon.finish();

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("hook output must be valid fail-open JSON");
    assert_eq!(parsed["hookSpecificOutput"]["additionalContext"], "");
    assert!(
        log.is_empty(),
        "a folder the daemon does not list is not a missing sidecar; log:\n{log}\nrequests: {requests:?}"
    );
    assert!(!stderr.contains("No SymForge server answered"), "{stderr}");
    assert!(!hint_marker_path(home.path()).exists());
}

#[test]
fn run_hook_listed_project_without_a_session_keeps_the_missing_row_without_hint() {
    let tmp = TempDir::new().expect("tempdir creation");
    let daemon = ProjectDaemon::start(
        serde_json::json!([listed_project(tmp.path(), 0)]).to_string(),
        "[]".to_string(),
    );
    let home = TempDir::new().expect("control-state tempdir creation");
    write_daemon_port(home.path(), daemon.port);

    let (_, log, stderr) = run_hook_in_tempdir_with_env_and_stderr(
        tmp.path(),
        READ_PAYLOAD,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );
    daemon.finish();

    let columns = adoption_row_columns(&log, "\tsource-read\tno-sidecar");
    assert_eq!(
        adoption_column(&columns, "reason"),
        Some("sidecar_port_missing")
    );
    assert_eq!(
        adoption_column(&columns, "suggestion"),
        Some("start_mcp_session")
    );
    assert!(!stderr.contains("No SymForge server answered"), "{stderr}");
    assert!(!hint_marker_path(home.path()).exists());
}

#[test]
fn run_hook_pre_tool_prints_nothing_and_writes_nothing() {
    let tmp = TempDir::new().expect("tempdir creation");
    let home = TempDir::new().expect("control-state tempdir creation");
    let payload = serde_json::json!({
        "tool_name": "Edit",
        "tool_input": {"file_path": tmp.path().join("settings.json").to_string_lossy()},
        "cwd": tmp.path().to_string_lossy(),
    })
    .to_string();

    let (stdout, stderr) = spawn_hook(
        tmp.path(),
        &["pre-tool"],
        &payload,
        home.path(),
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    );

    assert_eq!(
        stdout, "",
        "the before-tool hook must print nothing; stderr:\n{stderr}"
    );
    for dir in [tmp.path(), home.path()] {
        let created: Vec<_> = std::fs::read_dir(dir)
            .expect("read tempdir")
            .map(|entry| entry.expect("dir entry").file_name())
            .filter(|name| name != "versions.json")
            .collect();
        assert!(
            created.is_empty(),
            "the before-tool hook must create nothing in {}: {created:?}",
            dir.display()
        );
    }
}

/// Regression guard: a hook whose stdin is held open without data must exit
/// fail-open instead of hanging.
///
/// `parse_stdin_input` reads stdin on a bounded helper thread and gives up
/// after `STDIN_READ_TIMEOUT_MS`, treating the payload as empty. Before that
/// bound existed, the read blocked until EOF — forever, when the spawning
/// environment kept the inherited pipe open with no writer. The same unbounded
/// read also wedged `sidecar_integration` whenever its harness was launched
/// with an open stdin (the recurring 0-CPU test stall).
#[test]
fn run_hook_stdin_held_open_exits_fail_open_within_deadline() {
    let tmp = TempDir::new().expect("tempdir creation");
    let bin = env!("CARGO_BIN_EXE_symforge");
    let mut child = symforge::process_util::hidden_command(bin)
        .arg("hook")
        .current_dir(tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("symforge binary should spawn");

    // Deliberately neither write to nor close the child's stdin: the pipe
    // stays open with no writer for the child's whole lifetime. The 5s
    // deadline is generous headroom over the 250ms stdin bound; the kill
    // inside wait_with_timeout keeps a regression from leaking the child.
    let status = wait_with_timeout(&mut child, Duration::from_secs(5))
        .expect("wait on hook subprocess")
        .expect("hook must exit fail-open despite stdin held open, not hang");
    assert!(
        status.success(),
        "hook with held-open stdin must exit zero (fail-open): {status:?}"
    );

    drop(child.stdin.take());
}

/// Marker body returned by the mock daemon's enrichment endpoint. Distinct
/// from any fail-open output so the test can prove enrichment was served.
const ENRICHED_MARKER: &str = "MOCK_DAEMON_ENRICHED_OUTLINE";

fn canonical_root_for_mock(root: &Path) -> String {
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let exact = dunce::simplified(&canonical).to_string_lossy();
    if cfg!(windows) {
        exact.replace('\\', "/")
    } else {
        exact.into_owned()
    }
}

/// Obtain the same native-safe project ID production writes into a session
/// descriptor. Mock daemons must not invent an arbitrary ID: hook discovery
/// now requires the advertised ID and canonical root to describe one project.
fn project_id_for_mock(root: &Path) -> String {
    let scratch = TempDir::new().expect("project-id scratch tempdir");
    let control = symforge::domain::ControlStateDir::new(scratch.path().to_path_buf());
    symforge::sidecar::port_file::write_session_descriptor(&control, 0, None, Some(root), None)
        .expect("write project-id probe descriptor");
    let symforge_dir = symforge::sidecar::port_file::ensure_symforge_dir(&control)
        .expect("resolve project-id probe directory");
    let descriptor_path = std::fs::read_dir(symforge_dir.join("sessions"))
        .expect("read project-id probe descriptors")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .expect("project-id probe descriptor exists");
    let descriptor: serde_json::Value = serde_json::from_slice(
        &std::fs::read(descriptor_path).expect("read project-id probe descriptor"),
    )
    .expect("parse project-id probe descriptor");
    descriptor["project_id"]
        .as_str()
        .expect("descriptor carries project_id")
        .to_string()
}

fn assert_request_routes(requests: &[String], expected: &[&str], label: &str) {
    let actual: Vec<_> = requests
        .iter()
        .map(|path| path.split('?').next().unwrap_or(path))
        .collect();
    assert_eq!(
        actual.as_slice(),
        expected,
        "{label} must make exactly the expected requests; full paths: {requests:?}"
    );
}

/// Records the semantic HTTP requests made to a descriptor endpoint. The
/// descriptor scan may also open a bare TCP liveness connection; empty reads
/// are intentionally ignored because they are not hook HTTP requests.
fn serve_recording_descriptor_endpoint(
    listener: TcpListener,
    enrichment_status: &str,
    enrichment_body: &str,
) -> Vec<String> {
    listener
        .set_nonblocking(true)
        .expect("set descriptor endpoint non-blocking");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut requests = Vec::new();
    let mut held_connections = Vec::new();

    while Instant::now() < deadline {
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => panic!("descriptor endpoint accept failed: {error}"),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let request = read_http_request(&mut stream);
        if request.is_empty() {
            continue;
        }
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("")
            .to_string();
        let route = path.split('?').next().unwrap_or(&path);
        requests.push(path.clone());

        if route == "/health" {
            let health = r#"{"project_count":0,"session_count":1,"daemon_version":"10.0.3","executable_path":"mock","auth_required":true,"pid":0}"#;
            write_http_frame(&mut stream, "200 OK", health);
            retain_mock_connection(&mut held_connections, stream);
            continue;
        }

        write_http_frame(&mut stream, enrichment_status, enrichment_body);
        wait_for_mock_client_close(&mut stream);
        return requests;
    }

    panic!("hook never sent enrichment to descriptor endpoint; requests={requests:?}")
}

/// Records one complete daemon rediscovery: root lookup, active-session lookup,
/// then the root-fenced enrichment request through `expected_session_id`.
fn serve_recording_daemon(
    listener: TcpListener,
    canonical_root: &str,
    project_id: &str,
    sessions_json: &str,
    expected_session_id: &str,
) -> Vec<String> {
    listener
        .set_nonblocking(true)
        .expect("set recording daemon non-blocking");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut requests = Vec::new();
    let mut held_connections = Vec::new();
    let expected_enrichment_route = format!("/v1/sessions/{expected_session_id}/sidecar/outline");

    while Instant::now() < deadline {
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => panic!("recording daemon accept failed: {error}"),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let request = read_http_request(&mut stream);
        if request.is_empty() {
            continue;
        }
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("")
            .to_string();
        let route = path.split('?').next().unwrap_or(&path);
        requests.push(path.clone());

        if route == "/v1/projects" {
            let body = format!(
                r#"[{{"project_id":"{}","canonical_root":"{}","session_count":2}}]"#,
                project_id,
                canonical_root.replace('"', "\\\"")
            );
            write_http_frame(&mut stream, "200 OK", &body);
            retain_mock_connection(&mut held_connections, stream);
        } else if route == format!("/v1/projects/{project_id}/sessions") {
            write_http_frame(&mut stream, "200 OK", sessions_json);
            retain_mock_connection(&mut held_connections, stream);
        } else if route == expected_enrichment_route {
            let body = format!(r#"{{"enriched":"{ENRICHED_MARKER}"}}"#);
            write_http_frame(&mut stream, "200 OK", &body);
            wait_for_mock_client_close(&mut stream);
            return requests;
        } else {
            write_http_frame(
                &mut stream,
                "404 Not Found",
                "unexpected recording-daemon route",
            );
            wait_for_mock_client_close(&mut stream);
            return requests;
        }
    }

    panic!("hook did not complete daemon rediscovery; requests={requests:?}")
}

/// Single-purpose mock daemon HTTP server for the fallback test. Serves each
/// `Connection: close` request the hook makes — `/v1/projects`, the project's
/// `/sessions` list, then the `/v1/sessions/{id}/sidecar/outline` enrichment —
/// routing by request-line path. Loops until the enrichment request is served
/// or the listener is dropped.
fn serve_mock_daemon(listener: TcpListener, canonical_root: &str, project_id: &str) {
    let body = format!("{{\"enriched\":\"{ENRICHED_MARKER}\"}}");
    serve_mock_daemon_with_enrichment(listener, canonical_root, project_id, "200 OK", &body);
}

fn serve_mock_daemon_with_enrichment(
    listener: TcpListener,
    canonical_root: &str,
    project_id: &str,
    enrichment_status: &str,
    enrichment_body: &str,
) {
    // Non-blocking accept so a missing enrichment request can never hang the
    // join() on the test thread — the deadline always wins.
    listener
        .set_nonblocking(true)
        .expect("set mock daemon listener non-blocking");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut held_connections = Vec::new();
    while Instant::now() < deadline {
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(_) => return,
        };
        // The accepted stream inherits non-blocking; restore blocking + a read
        // timeout so the request read below behaves like a normal server.
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let request = read_http_request(&mut stream);
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("");
        let route = path.split('?').next().unwrap_or(path);

        let body: String = if route.starts_with("/v1/projects/") && route.contains("/sessions") {
            // Include a newer session whose active project no longer matches.
            // The hook must filter it out and route through `mock-session`.
            serde_json::json!([
                {"session_id":"wrong-session","project_id":"other-project","last_seen_at_unix_secs":2},
                {"session_id":"mock-session","project_id":project_id,"last_seen_at_unix_secs":1}
            ])
            .to_string()
        } else if route == "/v1/projects" {
            // Projects list — advertise our canonical root.
            format!(
                r#"[{{"project_id":"{}","canonical_root":"{}","session_count":1}}]"#,
                project_id,
                canonical_root.replace('"', "\\\"")
            )
        } else if route == "/v1/sessions/mock-session/sidecar/outline"
            && path.contains("caller_root=")
        {
            write_http_frame(&mut stream, enrichment_status, enrichment_body);
            wait_for_mock_client_close(&mut stream);
            return;
        } else {
            write_http_frame(&mut stream, "404 Not Found", "unexpected mock-daemon route");
            retain_mock_connection(&mut held_connections, stream);
            continue;
        };

        write_http_frame(&mut stream, "200 OK", &body);
        retain_mock_connection(&mut held_connections, stream);
    }
}

/// Record an initially discovered daemon's complete request sequence and keep
/// listening briefly after its first 503. An erroneous fallback retry then
/// reaches the same live mock and becomes an observable duplicate discovery.
fn serve_initially_discovered_loading_daemon(
    listener: TcpListener,
    canonical_root: &str,
    project_id: &str,
    enrichment_body: &str,
) -> Vec<String> {
    listener
        .set_nonblocking(true)
        .expect("set initially discovered daemon listener non-blocking");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut first_enrichment_at: Option<Instant> = None;
    let mut requests = Vec::new();
    let mut held_connections = Vec::new();

    while Instant::now() < deadline {
        if first_enrichment_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(750)) {
            return requests;
        }
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => panic!("initially discovered daemon accept failed: {error}"),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let request = read_http_request(&mut stream);
        if request.is_empty() {
            continue;
        }
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("")
            .to_string();
        let route = path.split('?').next().unwrap_or(&path);
        requests.push(path.clone());

        if route == "/v1/projects" {
            let body = format!(
                r#"[{{"project_id":"{}","canonical_root":"{}","session_count":1}}]"#,
                project_id,
                canonical_root.replace('"', "\\\"")
            );
            write_http_frame(&mut stream, "200 OK", &body);
        } else if route == format!("/v1/projects/{project_id}/sessions") {
            let body = serde_json::json!([
                {"session_id":"mock-session","project_id":project_id,"last_seen_at_unix_secs":1}
            ])
            .to_string();
            write_http_frame(&mut stream, "200 OK", &body);
        } else if route == "/v1/sessions/mock-session/sidecar/outline"
            && path.contains("caller_root=")
        {
            first_enrichment_at.get_or_insert_with(Instant::now);
            write_http_frame(&mut stream, "503 Service Unavailable", enrichment_body);
        } else {
            write_http_frame(&mut stream, "404 Not Found", "unexpected mock-daemon route");
        }
        retain_mock_connection(&mut held_connections, stream);
    }

    requests
}

/// Serve a daemon selected directly from a session descriptor and keep it
/// alive briefly after the first 503. If the hook incorrectly rediscovers
/// the same daemon, this mock serves the discovery endpoints and counts the
/// second enrichment request deterministically.
fn serve_descriptor_selected_loading_daemon(
    listener: TcpListener,
    canonical_root: &str,
    project_id: &str,
    enrichment_body: &str,
) -> usize {
    listener
        .set_nonblocking(true)
        .expect("set descriptor daemon listener non-blocking");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut first_enrichment_at: Option<Instant> = None;
    let mut enrichment_requests = 0usize;
    let mut held_connections = Vec::new();

    while Instant::now() < deadline {
        if first_enrichment_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(750)) {
            return enrichment_requests;
        }
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => panic!("descriptor daemon accept failed: {error}"),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let request = read_http_request(&mut stream);
        if request.is_empty() {
            continue;
        }
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("");
        let route = path.split('?').next().unwrap_or(path);

        if route == "/health" {
            let health = r#"{"project_count":0,"session_count":1,"daemon_version":"10.0.3","executable_path":"mock","auth_required":true,"pid":0}"#;
            write_http_frame(&mut stream, "200 OK", health);
        } else if route == "/v1/projects" {
            let body = format!(
                r#"[{{"project_id":"{}","canonical_root":"{}","session_count":1}}]"#,
                project_id,
                canonical_root.replace('"', "\\\"")
            );
            write_http_frame(&mut stream, "200 OK", &body);
        } else if route.starts_with("/v1/projects/") && route.contains("/sessions") {
            let body = serde_json::json!([
                {"session_id":"mock-session","project_id":project_id,"last_seen_at_unix_secs":1}
            ])
            .to_string();
            write_http_frame(&mut stream, "200 OK", &body);
        } else if route == "/v1/sessions/mock-session/sidecar/outline"
            && path.contains("caller_root=")
        {
            enrichment_requests += 1;
            first_enrichment_at.get_or_insert_with(Instant::now);
            write_http_frame(&mut stream, "503 Service Unavailable", enrichment_body);
            if enrichment_requests > 1 {
                wait_for_mock_client_close(&mut stream);
                return enrichment_requests;
            }
        } else {
            write_http_frame(&mut stream, "404 Not Found", "unexpected mock-daemon route");
        }
        retain_mock_connection(&mut held_connections, stream);
    }

    panic!("hook never sent an enrichment request to the descriptor-selected daemon")
}

/// Serve one real HTTP response while tolerating descriptor-liveness probes
/// that connect without sending a request. The non-blocking deadline keeps a
/// failed hook connection from stranding the test on `join()`.
fn serve_mock_http_response(listener: TcpListener, status: &str, body: &str) {
    listener
        .set_nonblocking(true)
        .expect("set mock sidecar listener non-blocking");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => panic!("mock sidecar accept failed: {error}"),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let request = read_http_request(&mut stream);
        if request.is_empty() {
            continue;
        }
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("");
        if path.split('?').next().unwrap_or(path) == "/health" {
            let health = r#"{"project_count":0,"session_count":0,"daemon_version":"10.0.3","executable_path":"mock","auth_required":true,"pid":0}"#;
            write_http_ok(&mut stream, health);
            continue;
        }

        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .expect("write mock HTTP response");
        stream.flush().expect("flush mock HTTP response");
        // Keep the final frame alive until the client closes, so server-side
        // teardown cannot race this fixture's framed response. This terminal
        // wait cannot delay a later request.
        wait_for_mock_client_close(&mut stream);
        return;
    }
    panic!("hook never sent an HTTP request to the mock sidecar before the deadline");
}

fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    const MAX_REQUEST_BYTES: usize = 16 * 1024;
    let mut request = Vec::new();
    while request.len() < MAX_REQUEST_BYTES {
        let mut chunk = [0u8; 1024];
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

/// Write a minimal `200 OK` HTTP response with the given body and close.
fn write_http_ok(stream: &mut std::net::TcpStream, body: &str) {
    write_http_response(stream, "200 OK", body);
}

fn write_http_response(stream: &mut std::net::TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn write_http_frame(stream: &mut std::net::TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream
        .write_all(response.as_bytes())
        .expect("mock HTTP response should be written");
    stream
        .flush()
        .expect("mock HTTP response should be flushed");
}

fn retain_mock_connection(held: &mut Vec<std::net::TcpStream>, stream: std::net::TcpStream) {
    assert!(
        held.len() < 16,
        "mock daemon exceeded bounded held connections"
    );
    held.push(stream);
}

fn wait_for_mock_client_close(stream: &mut std::net::TcpStream) {
    const MAX_DRAIN_BYTES: usize = 16 * 1024;
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut drained = 0usize;
    let mut discard = [0u8; 1024];
    while drained < MAX_DRAIN_BYTES {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining == Duration::ZERO {
            break;
        }
        stream
            .set_read_timeout(Some(remaining))
            .expect("mock close wait should have a bounded timeout");
        let capacity = (MAX_DRAIN_BYTES - drained).min(discard.len());
        match stream.read(&mut discard[..capacity]) {
            Ok(0) => break,
            Ok(read) => drained += read,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                break;
            }
            Err(error) => panic!("mock close wait failed: {error}"),
        }
    }
}

/// Spawn `symforge hook` in `cwd`, pipe `payload` on stdin, wait for exit,
/// and return the adoption log contents. Panics with a clear message if
/// the subprocess doesn't exit, exits non-zero, or doesn't create the
/// log file. Shared across all three site tests.
fn run_hook_in_tempdir(cwd: &Path, payload: &str) -> String {
    let home = TempDir::new().expect("control-state tempdir creation");
    run_hook_in_tempdir_with_env(
        cwd,
        payload,
        &[("SYMFORGE_HOME", home.path().to_string_lossy().as_ref())],
    )
    .1
}

/// Like `run_hook_in_tempdir` but allows injecting extra environment variables
/// and returns `(stdout, adoption_log_contents)` so callers can assert on the
/// enriched body emitted to stdout as well as the recorded outcome.
fn run_hook_in_tempdir_with_env(
    cwd: &Path,
    payload: &str,
    extra_env: &[(&str, &str)],
) -> (String, String) {
    let (stdout, log, _) = run_hook_in_tempdir_with_env_and_stderr(cwd, payload, extra_env);
    (stdout, log)
}

fn run_hook_in_tempdir_with_env_and_stderr(
    cwd: &Path,
    payload: &str,
    extra_env: &[(&str, &str)],
) -> (String, String, String) {
    run_hook_subcommand_in_tempdir(cwd, &[], payload, extra_env)
}

fn run_hook_subcommand_in_tempdir(
    cwd: &Path,
    subcommand: &[&str],
    payload: &str,
    extra_env: &[(&str, &str)],
) -> (String, String, String) {
    let control_root = extra_env
        .iter()
        .rev()
        .find_map(|(key, value)| (*key == "SYMFORGE_HOME").then_some(Path::new(*value)))
        .expect("hook subprocess tests must inject an isolated SYMFORGE_HOME");
    let (stdout, stderr) = spawn_hook(cwd, subcommand, payload, control_root, extra_env);

    let log_path = control_root.join(ADOPTION_LOG_FILE);
    assert!(
        log_path.exists(),
        "run_hook must append to {ADOPTION_LOG_FILE} under the injected control-state root; \
         missing at {}. This usually means a record_hook_outcome* call was \
         removed from the run_hook dispatch branch being exercised.",
        log_path.display()
    );

    let log = std::fs::read_to_string(&log_path).expect("log readable");
    (stdout, log, stderr)
}

fn spawn_hook(
    cwd: &Path,
    subcommand: &[&str],
    payload: &str,
    control_root: &Path,
    extra_env: &[(&str, &str)],
) -> (String, String) {
    let bin = env!("CARGO_BIN_EXE_symforge");
    let mut command = symforge::process_util::hidden_command(bin);
    command
        .arg("hook")
        .args(subcommand)
        .current_dir(cwd)
        .env("HOME", control_root)
        .env("CLAUDE_CONFIG_DIR", control_root.join(".claude"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("symforge binary should spawn");

    child
        .stdin
        .as_mut()
        .expect("piped stdin")
        .write_all(payload.as_bytes())
        .expect("write hook payload to child stdin");
    drop(child.stdin.take());

    let status = wait_with_timeout(&mut child, Duration::from_secs(15))
        .expect("hook subprocess should exit within 15s")
        .expect("hook subprocess status readable");
    assert!(
        status.success(),
        "symforge hook exited non-zero: {status:?}"
    );

    // Capture stdout after exit. The hook emits a single short JSON line, far
    // below the pipe buffer size, so reading post-exit cannot deadlock.
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout);
    }
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }
    (stdout, stderr)
}

/// Poll the child for exit with a timeout. `Ok(Some)` on clean exit,
/// `Ok(None)` on timeout (after killing the child), `Err` on wait
/// failure. Local to avoid pulling in an async runtime just for this.
fn wait_with_timeout(child: &mut Child, timeout: Duration) -> std::io::Result<Option<ExitStatus>> {
    let start = Instant::now();
    loop {
        match child.try_wait()? {
            Some(status) => return Ok(Some(status)),
            None => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(None);
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

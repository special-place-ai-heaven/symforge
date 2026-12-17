//! #1049: confirmation prompts must name the resolved folder or the edit
//! operation and its target file(s), sanitize control characters and bound
//! their length, and keep the named target bound to the approval.
#![cfg(feature = "server")]

#[path = "support/confirmation_stdio.rs"]
mod confirmation_stdio;
#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::daemon::{connect_existing_session_at, spawn_daemon_at};
use symforge::domain::ControlStateDir;
use symforge::live_index::LiveIndex;
use symforge::process_util::hidden_command;
use symforge::protocol::SymForgeServer;
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;

use confirmation_stdio::{
    Mode, StdioClient, form_capabilities, input_required_parts, is_error, result_text,
};

fn git(dir: &Path, args: &[&str]) -> String {
    let output = hidden_command("git")
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} failed in {}:\nstdout: {}\nstderr: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init_git_repo(dir: &Path, file_count: usize, marker: &str) {
    std::fs::create_dir_all(dir).expect("create git fixture dir");
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.name", "fixture"]);
    git(dir, &["config", "user.email", "fixture@example.invalid"]);
    git(dir, &["config", "core.autocrlf", "false"]);
    let exclude = dir.join(".git").join("info").join("exclude");
    std::fs::create_dir_all(exclude.parent().unwrap()).expect("create git info");
    std::fs::write(&exclude, ".symforge/\n").expect("write git exclude");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).expect("create src dir");
    std::fs::write(
        src.join("marker.rs"),
        format!("pub fn {marker}() -> i32 {{\n    1049\n}}\n"),
    )
    .expect("write marker");
    for index in 0..file_count.saturating_sub(1) {
        std::fs::write(src.join(format!("file_{index:04}.rs")), "").expect("write fixture file");
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "fixture"]);
}

fn normalize_path(path: &Path) -> String {
    let resolved = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolved
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn normalize_text(text: &str) -> String {
    text.replace('\\', "/").to_ascii_lowercase()
}

fn standalone_server(root: Option<PathBuf>) -> SymForgeServer {
    SymForgeServer::new(
        LiveIndex::empty(),
        "confirmation-target-test".to_owned(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        root,
        None,
    )
    .with_stdio_transport_lane()
}

fn large_file_folder(name: &str) -> (TempDir, PathBuf) {
    let tmp = TempDir::new().expect("temp large folder root");
    let folder = tmp.path().join(name);
    std::fs::create_dir_all(&folder).expect("create large folder");
    for index in 0..1_001 {
        std::fs::write(
            folder.join(format!("candidate_{index:04}.rs")),
            "pub fn candidate() {}\n",
        )
        .expect("write candidate file");
    }
    (tmp, folder)
}

fn code_add(path: &Path) -> String {
    let rendered = serde_json::to_string(path.to_str().expect("UTF-8 fixture path")).unwrap();
    format!("index_folder(path={rendered}, add=True)")
}

fn prompt_message(mode: Mode, client: &StdioClient, result: &Value) -> Option<String> {
    match mode {
        Mode::Legacy => {
            let prompts = client.legacy_prompt_messages();
            if prompts.len() != 1 {
                return None;
            }
            prompts.first().cloned()
        }
        Mode::Modern => input_required_parts(result).map(|(_, message)| message),
    }
}

fn names_operation(message: &str, tool: &str, verb: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains(tool) || lower.contains(verb)
}

async fn run_direct_index_names_folder() -> Vec<String> {
    let (_tmp, folder) = large_file_folder("Target Folder With Space");
    let expected = normalize_path(&folder);
    let mut failures = Vec::new();
    for mode in [Mode::Legacy, Mode::Modern] {
        let server = standalone_server(None);
        let mut client =
            StdioClient::connect(server, mode, form_capabilities(), "decline", None).await;
        let result = client
            .call_tool(
                "index_folder",
                json!({"path": folder.display().to_string()}),
                None,
            )
            .await;
        match prompt_message(mode, &client, &result) {
            Some(message) => {
                if !normalize_text(&message).contains(&expected) {
                    failures.push(format!(
                        "{} direct index prompt must name resolved folder {expected:?}: {message:?}",
                        mode.label()
                    ));
                }
                if message.chars().any(char::is_control) {
                    failures.push(format!(
                        "{} direct index prompt contains control characters: {message:?}",
                        mode.label()
                    ));
                }
            }
            None => failures.push(format!(
                "{} direct index did not issue a confirmation prompt: result={}",
                mode.label(),
                result_text(&result)
            )),
        }
        if folder.join(".symforge").exists() {
            failures.push(format!(
                "{} direct index declined prompt wrote .symforge",
                mode.label()
            ));
        }
        client.close().await;
    }
    failures
}

async fn run_direct_edit_names_operation_and_file() -> Vec<String> {
    let tmp = TempDir::new().expect("temp edit workspace");
    let workspace = tmp.path().join("Edit Workspace With Space");
    std::fs::create_dir_all(workspace.join("src")).expect("create src");
    let source = workspace.join("src").join("Feature File.rs");
    let original = "pub fn target() {}\n";
    std::fs::write(&source, original).expect("write source");
    let root = Some(dunce::canonicalize(&workspace).expect("canonical workspace"));
    let large_insert = format!(
        "pub fn inserted() {{\n{}}}\n",
        "    let _ = 1;\n".repeat(201)
    );
    let long_path = format!("longprefix_{}/file.rs", "a".repeat(8_192));
    let control_path = "src/\u{1b}[31mred\nline\ttab/evil.rs";
    let cases = [
        ("normal", "src/Feature File.rs", "feature file.rs"),
        ("control chars", control_path, "evil.rs"),
        ("long path", &long_path, "longprefix_"),
    ];

    let mut failures = Vec::new();
    for mode in [Mode::Legacy, Mode::Modern] {
        let server = standalone_server(root.clone());
        let mut client =
            StdioClient::connect(server, mode, form_capabilities(), "decline", None).await;
        for (label, path_arg, file_marker) in cases {
            client.server_requests.clear();
            let result = client
                .call_tool(
                    "insert_symbol",
                    json!({
                        "path": path_arg,
                        "name": "target",
                        "content": large_insert,
                    }),
                    None,
                )
                .await;
            let message = prompt_message(mode, &client, &result);
            let Some(message) = message else {
                failures.push(format!(
                    "{} direct edit {label}: no confirmation prompt: result={}",
                    mode.label(),
                    result_text(&result)
                ));
                continue;
            };
            if !names_operation(&message, "insert_symbol", "insert") {
                failures.push(format!(
                    "{} direct edit {label}: prompt must name the insert operation: {message:?}",
                    mode.label()
                ));
            }
            let lower = message.to_ascii_lowercase();
            let named = if label == "long path" {
                lower.contains("longprefix_") || lower.contains("file.rs")
            } else {
                lower.contains(file_marker)
            };
            if !named {
                failures.push(format!(
                    "{} direct edit {label}: prompt must name target file ({file_marker}): {message:?}",
                    mode.label()
                ));
            }
            if message.chars().any(char::is_control) {
                failures.push(format!(
                    "{} direct edit {label}: prompt contains control characters: {message:?}",
                    mode.label()
                ));
            }
            if label == "long path" && message.chars().count() > 2_048 {
                failures.push(format!(
                    "{} direct edit long path: prompt length {} exceeds 2048 chars",
                    mode.label(),
                    message.chars().count()
                ));
            }
            if mode == Mode::Modern && result.get("isError").is_some() {
                failures.push(format!(
                    "modern direct edit {label}: input_required must not carry isError: {result}"
                ));
            }
        }
        client.close().await;
    }
    if std::fs::read_to_string(&source).expect("read source") != original {
        failures.push("declined edit confirmation modified the source file".to_owned());
    }
    if workspace.join("src").join("Other File.rs").exists() {
        failures.push("unexpected target file was created".to_owned());
    }

    // Modern target binding: the prompt names the file, and approving with a
    // changed file argument must be refused without touching either file.
    let server = standalone_server(root);
    let mut client =
        StdioClient::connect(server, Mode::Modern, form_capabilities(), "accept", None).await;
    let first = client
        .call_tool(
            "insert_symbol",
            json!({
                "path": "src/Feature File.rs",
                "name": "target",
                "content": large_insert,
            }),
            None,
        )
        .await;
    let Some((state, message)) = input_required_parts(&first) else {
        failures.push(format!(
            "modern direct edit binding: expected input_required: {first}"
        ));
        client.close().await;
        return failures;
    };
    if !message.to_ascii_lowercase().contains("feature file.rs") {
        failures.push(format!(
            "modern direct edit binding: prompt must name the file: {message:?}"
        ));
    }
    let changed = client
        .call_tool(
            "insert_symbol",
            json!({
                "path": "src/Other File.rs",
                "name": "target",
                "content": large_insert,
            }),
            Some((&state, json!({"confirm": {"action": "accept"}}))),
        )
        .await;
    if !is_error(&changed) {
        failures.push(format!(
            "modern direct edit binding: changed file approval must be refused: {}",
            result_text(&changed)
        ));
    } else {
        let text = result_text(&changed).to_ascii_lowercase();
        if !text.contains("expired or did not match") || !text.contains("did not run") {
            failures.push(format!(
                "modern direct edit binding: refusal must be the binding refusal: {text:?}"
            ));
        }
    }
    client.close().await;
    if std::fs::read_to_string(&source).expect("read source") != original {
        failures.push("changed-target refusal modified the named file".to_owned());
    }
    if workspace.join("src").join("Other File.rs").exists() {
        failures.push("changed-target refusal created the other file".to_owned());
    }
    failures
}

async fn run_code_mode_index_names_folder_and_binds_target() -> Vec<String> {
    let a_parent = TempDir::new().expect("temp active workspace parent");
    let a_root = a_parent.path().join("Active Workspace");
    init_git_repo(&a_root, 1, "active_marker");
    let home = TempDir::new().expect("private daemon home");
    let control = ControlStateDir::new(home.path().to_path_buf());
    let daemon = spawn_daemon_at("127.0.0.1", &control)
        .await
        .expect("spawn private daemon");
    let session = connect_existing_session_at(
        &a_root,
        "confirmation-target-test",
        Some(std::process::id()),
        &control,
    )
    .await
    .expect("connect daemon session")
    .expect("daemon session available");

    let b_parent = TempDir::new().expect("temp added folder parent");
    let b_root = b_parent.path().join("Added Folder With Space");
    init_git_repo(&b_root, 1_001, "b_marker");
    let expected_b = normalize_path(&b_root);
    let code = code_add(&b_root);
    let mut failures = Vec::new();

    // Legacy Code Mode nested confirmation names the resolved folder and
    // decline leaves both projects untouched.
    {
        let server = SymForgeServer::new_daemon_proxy(session.clone()).with_stdio_transport_lane();
        let mut client =
            StdioClient::connect(server, Mode::Legacy, form_capabilities(), "decline", None).await;
        let result = client
            .call_tool("code_execute", json!({"code": code}), None)
            .await;
        match prompt_message(Mode::Legacy, &client, &result) {
            Some(message) => {
                if !normalize_text(&message).contains(&expected_b) {
                    failures.push(format!(
                        "legacy Code Mode index prompt must name resolved folder {expected_b:?}: {message:?}"
                    ));
                }
                if message.chars().any(char::is_control) {
                    failures.push(format!(
                        "legacy Code Mode index prompt contains controls: {message:?}"
                    ));
                }
            }
            None => failures.push(format!(
                "legacy Code Mode index did not issue a prompt: {}",
                result_text(&result)
            )),
        }
        client.close().await;
    }
    if b_root.join(".symforge").exists() {
        failures.push("legacy Code Mode declined add created B .symforge".to_owned());
    }
    if daemon.state.list_projects().len() != 1 {
        failures.push("legacy Code Mode declined add changed daemon projects".to_owned());
    }

    // Modern Code Mode nested confirmation names the resolved folder. Moving
    // the named folder before approval must refuse and index neither path.
    {
        let server = SymForgeServer::new_daemon_proxy(session.clone()).with_stdio_transport_lane();
        let mut client =
            StdioClient::connect(server, Mode::Modern, form_capabilities(), "accept", None).await;
        let first = client
            .call_tool("code_execute", json!({"code": code}), None)
            .await;
        match input_required_parts(&first) {
            Some((state, message)) => {
                if !normalize_text(&message).contains(&expected_b) {
                    failures.push(format!(
                        "modern Code Mode index prompt must name resolved folder {expected_b:?}: {message:?}"
                    ));
                }
                if message.chars().any(char::is_control) {
                    failures.push(format!(
                        "modern Code Mode index prompt contains controls: {message:?}"
                    ));
                }
                let moved_parent = TempDir::new().expect("moved target parent");
                let moved = moved_parent.path().join("Added Folder Moved");
                std::fs::rename(&b_root, &moved).expect("move named target before approval");
                let retry = client
                    .call_tool(
                        "code_execute",
                        json!({"code": code}),
                        Some((&state, json!({"confirm": {"action": "accept"}}))),
                    )
                    .await;
                let text = result_text(&retry);
                if !is_error(&retry) {
                    failures.push(format!(
                        "modern Code Mode changed target approval must be refused: {text}"
                    ));
                }
                if text.contains("Indexed ") || text.contains("project_id=") {
                    failures.push(format!(
                        "modern Code Mode changed target approval indexed something: {text}"
                    ));
                }
                if moved.join(".symforge").exists() {
                    failures.push("modern Code Mode moved target was indexed".to_owned());
                }
                if b_root.exists() {
                    failures.push("named target should have been moved".to_owned());
                }
            }
            None => failures.push(format!(
                "modern Code Mode index did not issue input_required: {first}"
            )),
        }
        client.close().await;
    }
    if daemon.state.list_projects().len() != 1 {
        failures.push("modern Code Mode changed target altered daemon projects".to_owned());
    }
    let _ = session.close().await;
    let _ = daemon.shutdown_tx.send(());
    failures
}

async fn run_code_mode_batch_edit_names_operation_and_files() -> Vec<String> {
    let _tools = stel_surface_env::EnvVarGuard::set("SYMFORGE_TOOLS", "code_execute,batch_edit");
    let tmp = TempDir::new().expect("temp code mode workspace");
    let workspace = tmp.path().join("Batch Workspace With Space");
    std::fs::create_dir_all(workspace.join("src")).expect("create src");
    let root = Some(dunce::canonicalize(&workspace).expect("canonical batch workspace"));
    let edits: Vec<String> = (1..=25)
        .map(|index| format!("src/File {index:02}.rs::alpha => delete"))
        .collect();
    let edits_literal = serde_json::to_string(&edits).expect("serialize edits");
    let script = format!("edits = {edits_literal}\nout = batch_edit(edits=edits)\nout");

    let mut failures = Vec::new();
    for mode in [Mode::Legacy, Mode::Modern] {
        let server = standalone_server(root.clone());
        let mut client =
            StdioClient::connect(server, mode, form_capabilities(), "decline", None).await;
        client.server_requests.clear();
        let result = client
            .call_tool("code_execute", json!({"code": script}), None)
            .await;
        match prompt_message(mode, &client, &result) {
            Some(message) => {
                let lower = message.to_ascii_lowercase();
                if !(lower.contains("batch") && lower.contains("edit")) {
                    failures.push(format!(
                        "{} Code Mode batch_edit prompt must name the operation: {message:?}",
                        mode.label()
                    ));
                }
                if !lower.contains("25") {
                    failures.push(format!(
                        "{} Code Mode batch_edit prompt must name the file count 25: {message:?}",
                        mode.label()
                    ));
                }
                for file in ["file 01.rs", "file 02.rs"] {
                    if !lower.contains(file) {
                        failures.push(format!(
                            "{} Code Mode batch_edit prompt must name first file ({file}): {message:?}",
                            mode.label()
                        ));
                    }
                }
                if message.chars().any(char::is_control) {
                    failures.push(format!(
                        "{} Code Mode batch_edit prompt contains controls: {message:?}",
                        mode.label()
                    ));
                }
            }
            None => failures.push(format!(
                "{} Code Mode batch_edit did not issue a prompt: {}",
                mode.label(),
                result_text(&result)
            )),
        }
        client.close().await;
    }
    failures
}

#[tokio::test]
async fn confirmations_name_targets_and_keep_approval_bound() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    let mut failures = Vec::new();
    {
        let _surface = stel_surface_env::set_symforge_surface("full");
        failures.extend(run_direct_index_names_folder().await);
        failures.extend(run_direct_edit_names_operation_and_file().await);
    }
    {
        let _surface = stel_surface_env::set_symforge_surface("code");
        failures.extend(run_code_mode_index_names_folder_and_binds_target().await);
        failures.extend(run_code_mode_batch_edit_names_operation_and_files().await);
    }
    assert!(
        failures.is_empty(),
        "confirmation target naming failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

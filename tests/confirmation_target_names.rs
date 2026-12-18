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

fn token_after<'a>(text: &'a str, prefix: &str) -> &'a str {
    let start = text
        .find(prefix)
        .unwrap_or_else(|| panic!("expected `{prefix}` in {text}"))
        + prefix.len();
    text[start..]
        .split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ')' | '('))
        .next()
        .expect("token")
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

fn contains_any_format_character(message: &str) -> bool {
    message
        .chars()
        .any(|ch| matches!(ch, '\u{202e}' | '\u{2066}' | '\u{200b}'))
}

fn batch_prompt_failures(
    label: &str,
    message: &str,
    tool_word: &str,
    expected_more: &[&str],
) -> Vec<String> {
    let mut failures = Vec::new();
    let lower = message.to_ascii_lowercase();
    if !(lower.contains(tool_word)
        || (lower.contains("batch") && lower.contains(tool_word.trim_start_matches("batch_"))))
    {
        failures.push(format!(
            "{label}: prompt must name {tool_word} operation: {message:?}"
        ));
    }
    let says_distinct_count = lower.contains("25 files")
        || lower.contains("25 target files")
        || lower.contains("25 different")
        || lower.contains("25 distinct")
        || lower.contains("25 unique")
        || (lower.contains("25")
            && ["different", "distinct", "unique"]
                .iter()
                .any(|word| lower.contains(word))
            && lower.contains("file"))
        || lower.contains("files: 25")
        || lower.contains("files (25)");
    if !says_distinct_count {
        failures.push(format!(
            "{label}: prompt must report 25 different files: {message:?}"
        ));
    }
    let target_markers = [
        "src/a.rs",
        "hidden_00.rs",
        "hidden_01.rs",
        "hidden_02.rs",
        "hidden_03.rs",
        "hidden_04.rs",
        "hidden_05.rs",
        "hidden_06.rs",
        "hidden_07.rs",
        "hidden_08.rs",
        "hidden_09.rs",
        "hidden_10.rs",
        "hidden_11.rs",
        "hidden_12.rs",
        "hidden_13.rs",
        "hidden_14.rs",
        "hidden_15.rs",
        "hidden_16.rs",
        "hidden_17.rs",
        "hidden_18.rs",
        "hidden_19.rs",
        "hidden_20.rs",
        "hidden_21.rs",
        "hidden_22.rs",
        "hidden_23.rs",
    ];
    let shown: Vec<&str> = target_markers
        .iter()
        .copied()
        .filter(|marker| message.contains(marker))
        .collect();
    if shown.len() < 2 {
        failures.push(format!(
            "{label}: prompt must list at least two distinct target names, got {shown:?}: {message:?}"
        ));
    }
    if !shown.iter().any(|marker| marker.starts_with("hidden_")) {
        failures.push(format!(
            "{label}: prompt must name hidden distinct files, not only src/a.rs: {message:?}"
        ));
    }
    if message.matches("src/a.rs").count() > 1 {
        failures.push(format!(
            "{label}: prompt repeats src/a.rs instead of distinct names: {message:?}"
        ));
    }
    if !expected_more
        .iter()
        .any(|snippet| lower.contains(&snippet.to_ascii_lowercase()))
    {
        failures.push(format!(
            "{label}: prompt must give the remaining distinct file count (e.g. and 23 more): {message:?}"
        ));
    }
    failures
}

async fn run_batch_prompt_distinct_file_names() -> Vec<String> {
    let tmp = TempDir::new().expect("temp batch workspace");
    let workspace = tmp.path().join("Batch Distinct Files Workspace");
    std::fs::create_dir_all(workspace.join("src")).expect("create src");
    std::fs::write(
        workspace.join("src/a.rs"),
        "pub fn alpha() {} pub fn beta() {}\n",
    )
    .expect("write src/a.rs");
    for index in 0..24 {
        std::fs::write(
            workspace.join(format!("src/hidden_{index:02}.rs")),
            "pub fn hidden() {}\n",
        )
        .expect("write hidden file");
    }
    let root = Some(dunce::canonicalize(&workspace).expect("canonical batch workspace"));

    let mut edit_edits: Vec<String> = vec![
        "src/a.rs::alpha => delete".to_owned(),
        "src/a.rs::beta => delete".to_owned(),
    ];
    for index in 0..24 {
        edit_edits.push(format!("src/hidden_{index:02}.rs::hidden => delete"));
    }
    let batch_edit_args = json!({"edits": edit_edits});

    let mut insert_targets = vec![
        json!({"path": "src/a.rs", "name": "alpha"}),
        json!({"path": "src/a.rs", "name": "beta"}),
    ];
    for index in 0..24 {
        insert_targets.push(json!({
            "path": format!("src/hidden_{index:02}.rs"),
            "name": "hidden"
        }));
    }
    let batch_insert_args = json!({
        "content": "fn inserted_batch_item() {}",
        "position": "after",
        "targets": insert_targets
    });

    let mut failures = Vec::new();
    for mode in [Mode::Legacy, Mode::Modern] {
        for (tool, args, tool_word) in [
            ("batch_edit", batch_edit_args.clone(), "batch_edit"),
            ("batch_insert", batch_insert_args.clone(), "batch_insert"),
        ] {
            let server = standalone_server(root.clone());
            let mut client =
                StdioClient::connect(server, mode, form_capabilities(), "decline", None).await;
            let result = client.call_tool(tool, args, None).await;
            let label = format!("{} direct {tool}", mode.label());
            match prompt_message(mode, &client, &result) {
                Some(message) => {
                    failures.extend(batch_prompt_failures(
                        &label,
                        &message,
                        tool_word,
                        &["23 more", "22 more", "+23", "+22"],
                    ));
                    if message.chars().any(char::is_control) {
                        failures.push(format!(
                            "{label}: prompt contains control characters: {message:?}"
                        ));
                    }
                }
                None => failures.push(format!(
                    "{label}: did not issue a prompt: {}",
                    result_text(&result)
                )),
            }
            client.close().await;
        }
    }
    failures
}

async fn run_edit_prompt_resolved_working_directory_checkout() -> Vec<String> {
    let parent = TempDir::new().expect("temp checkout parent");
    let a_root = parent.path().join("Project A Checkout");
    let b_root = parent.path().join("Project B Checkout With Space");
    init_git_repo(&a_root, 1, "a_checkout_marker");
    init_git_repo(&b_root, 1, "b_checkout_marker");
    for (root, marker) in [(&a_root, "a_home"), (&b_root, "b_home")] {
        std::fs::write(
            root.join("src/home.rs"),
            format!("pub fn {marker}() {{}}\n"),
        )
        .expect("write src/home.rs");
    }
    git(&a_root, &["add", "-A"]);
    git(&a_root, &["commit", "-q", "-m", "home fixture"]);
    git(&b_root, &["add", "-A"]);
    git(&b_root, &["commit", "-q", "-m", "home fixture"]);

    let canonical_a = dunce::canonicalize(&a_root).expect("canonical A");
    let canonical_b = dunce::canonicalize(&b_root).expect("canonical B");
    let expected_b = normalize_path(&b_root);
    let large_insert = format!(
        "pub fn inserted() {{\n{}}}\n",
        "    let _ = 1;\n".repeat(201)
    );
    let mut failures = Vec::new();
    for mode in [Mode::Legacy, Mode::Modern] {
        let server = standalone_server(Some(canonical_a.clone()));
        let mut client =
            StdioClient::connect(server, mode, form_capabilities(), "decline", None).await;
        client.server_requests.clear();
        let result_a = client
            .call_tool(
                "insert_symbol",
                json!({
                    "path": "src/home.rs",
                    "name": "target",
                    "content": large_insert.clone(),
                }),
                None,
            )
            .await;
        let message_a = prompt_message(mode, &client, &result_a);
        client.server_requests.clear();
        let result_b = client
            .call_tool(
                "insert_symbol",
                json!({
                    "path": "src/home.rs",
                    "name": "target",
                    "content": large_insert.clone(),
                    "working_directory": canonical_b.display().to_string(),
                }),
                None,
            )
            .await;
        let message_b = prompt_message(mode, &client, &result_b);
        let label = mode.label();
        match (message_a, message_b) {
            (Some(a), Some(b)) => {
                if a == b {
                    failures.push(format!(
                        "{label} insert_symbol working_directory prompt did not change from project A prompt: {b:?}"
                    ));
                }
                if !normalize_text(&b).contains(&expected_b) {
                    failures.push(format!(
                        "{label} insert_symbol working_directory prompt must name resolved checkout B {expected_b:?}: {b:?}"
                    ));
                }
                if !b.to_ascii_lowercase().contains("home.rs") {
                    failures.push(format!(
                        "{label} insert_symbol working_directory prompt must still name target src/home.rs: {b:?}"
                    ));
                }
            }
            (a, b) => failures.push(format!(
                "{label} insert_symbol working_directory prompts missing: A={a:?} B={b:?}"
            )),
        }
        client.close().await;
    }
    failures
}

async fn run_edit_prompt_project_selector_checkout() -> Vec<String> {
    let parent = TempDir::new().expect("temp project selector checkout parent");
    let a_root = parent.path().join("Active Project A Checkout");
    let b_root = parent.path().join("Selected Project B Checkout With Space");
    init_git_repo(&a_root, 1, "a_selector_marker");
    init_git_repo(&b_root, 1, "b_selector_marker");
    let home_source = "pub fn target() {}\n";
    for root in [&a_root, &b_root] {
        std::fs::write(root.join("src/home.rs"), home_source).expect("write src/home.rs");
    }
    git(&a_root, &["add", "-A"]);
    git(&a_root, &["commit", "-q", "-m", "home fixture"]);
    git(&b_root, &["add", "-A"]);
    git(&b_root, &["commit", "-q", "-m", "home fixture"]);

    let canonical_a = dunce::canonicalize(&a_root).expect("canonical A");
    let canonical_b = dunce::canonicalize(&b_root).expect("canonical B");
    let expected_a = normalize_path(&a_root);
    let expected_b = normalize_path(&b_root);
    let working_a = canonical_a.display().to_string();
    let large_insert = format!(
        "pub fn inserted() {{\n{}}}\n",
        "    let _ = 1;\n".repeat(201)
    );

    let daemon_home = TempDir::new().expect("private daemon home");
    let control = ControlStateDir::new(daemon_home.path().to_path_buf());
    let daemon = spawn_daemon_at("127.0.0.1", &control)
        .await
        .expect("spawn private daemon");
    let session = connect_existing_session_at(
        &canonical_a,
        "confirmation-target-project-selector-test",
        Some(std::process::id()),
        &control,
    )
    .await
    .expect("connect daemon session")
    .expect("daemon session available");

    let setup_server =
        SymForgeServer::new_daemon_proxy(session.clone()).with_stdio_transport_lane();
    let mut setup = StdioClient::connect(
        setup_server,
        Mode::Legacy,
        form_capabilities(),
        "accept",
        None,
    )
    .await;
    let index_a = setup
        .call_tool(
            "index_folder",
            json!({"path": canonical_a.display().to_string()}),
            None,
        )
        .await;
    let index_b = setup
        .call_tool(
            "index_folder",
            json!({"path": canonical_b.display().to_string(), "add": true}),
            None,
        )
        .await;
    let index_a_text = result_text(&index_a).to_string();
    let index_b_text = result_text(&index_b).to_string();
    setup.close().await;

    let mut failures = Vec::new();
    let project_a = if !is_error(&index_a) && index_a_text.contains("project_id=") {
        token_after(&index_a_text, "project_id=").to_string()
    } else {
        failures.push(format!(
            "setup: indexing active project A failed: error={} result={index_a_text}",
            is_error(&index_a)
        ));
        String::new()
    };
    let project_b = if !is_error(&index_b) && index_b_text.contains("project_id=") {
        token_after(&index_b_text, "project_id=").to_string()
    } else {
        failures.push(format!(
            "setup: adding project B failed: error={} result={index_b_text}",
            is_error(&index_b)
        ));
        String::new()
    };
    if !project_a.is_empty() && project_a == project_b {
        failures.push(format!("setup: project A and B share selector {project_b}"));
    }
    if !failures.is_empty() {
        let _ = session.close().await;
        let _ = daemon.shutdown_tx.send(());
        return failures;
    }

    for mode in [Mode::Legacy, Mode::Modern] {
        let label = mode.label();
        let server = SymForgeServer::new_daemon_proxy(session.clone()).with_stdio_transport_lane();
        let mut client =
            StdioClient::connect(server, mode, form_capabilities(), "decline", None).await;
        client.server_requests.clear();
        let result_a = client
            .call_tool(
                "insert_symbol",
                json!({
                    "path": "src/home.rs",
                    "name": "target",
                    "content": large_insert.clone(),
                    "working_directory": working_a.clone(),
                }),
                None,
            )
            .await;
        let message_a = prompt_message(mode, &client, &result_a);
        client.server_requests.clear();
        let result_b = client
            .call_tool(
                "insert_symbol",
                json!({
                    "path": "src/home.rs",
                    "name": "target",
                    "content": large_insert.clone(),
                    "project": project_b.clone(),
                }),
                None,
            )
            .await;
        let message_b = prompt_message(mode, &client, &result_b);
        client.close().await;
        match (message_a, message_b) {
            (Some(a), Some(b)) => {
                if !normalize_text(&a).contains(&expected_a) {
                    failures.push(format!(
                        "{label} active project A insert prompt must name resolved checkout A {expected_a:?}: {a:?}"
                    ));
                }
                if !normalize_text(&a).contains("src/home.rs")
                    || !names_operation(&a, "insert_symbol", "insert")
                {
                    failures.push(format!(
                        "{label} active project A insert prompt must name src/home.rs and the insert operation: {a:?}"
                    ));
                }
                if a == b {
                    failures.push(format!(
                        "{label} insert_symbol project selector prompt did not change from active A prompt: {b:?}"
                    ));
                }
                if !normalize_text(&b).contains(&expected_b) {
                    failures.push(format!(
                        "{label} insert_symbol project selector prompt must name resolved checkout B {expected_b:?}: {b:?}"
                    ));
                }
                if !normalize_text(&b).contains("src/home.rs") {
                    failures.push(format!(
                        "{label} insert_symbol project selector prompt must name target src/home.rs: {b:?}"
                    ));
                }
                if !names_operation(&b, "insert_symbol", "insert") {
                    failures.push(format!(
                        "{label} insert_symbol project selector prompt must name the insert operation: {b:?}"
                    ));
                }
                if b.chars().any(char::is_control) {
                    failures.push(format!(
                        "{label} insert_symbol project selector prompt contains controls: {b:?}"
                    ));
                }
            }
            (a, b) => failures.push(format!(
                "{label} insert_symbol project selector prompts missing: A={a:?} B={b:?}"
            )),
        }
    }

    let server = SymForgeServer::new_daemon_proxy(session.clone()).with_stdio_transport_lane();
    let mut client =
        StdioClient::connect(server, Mode::Modern, form_capabilities(), "accept", None).await;
    let first = client
        .call_tool(
            "insert_symbol",
            json!({
                "path": "src/home.rs",
                "name": "target",
                "content": large_insert.clone(),
                "project": project_b.clone(),
            }),
            None,
        )
        .await;
    match input_required_parts(&first) {
        Some((state, message)) => {
            if !normalize_text(&message).contains(&expected_b) {
                failures.push(format!(
                    "modern project selector binding prompt must name resolved checkout B {expected_b:?}: {message:?}"
                ));
            }
            let changed = client
                .call_tool(
                    "insert_symbol",
                    json!({
                        "path": "src/home.rs",
                        "name": "target",
                        "content": large_insert,
                        "project": project_a.clone(),
                    }),
                    Some((&state, json!({"confirm": {"action": "accept"}}))),
                )
                .await;
            if !is_error(&changed) {
                failures.push(format!(
                    "modern project selector changed-target approval must be refused: {}",
                    result_text(&changed)
                ));
            } else {
                let text = result_text(&changed).to_ascii_lowercase();
                if !text.contains("expired or did not match") || !text.contains("did not run") {
                    failures.push(format!(
                        "modern project selector changed-target refusal must be the binding refusal: {text:?}"
                    ));
                }
            }
        }
        None => failures.push(format!(
            "modern project selector binding did not issue input_required: {first}"
        )),
    }
    client.close().await;
    if std::fs::read_to_string(a_root.join("src/home.rs")).expect("read A src/home.rs")
        != home_source
    {
        failures.push("changed project selector approval modified active project A".to_owned());
    }
    if std::fs::read_to_string(b_root.join("src/home.rs")).expect("read B src/home.rs")
        != home_source
    {
        failures.push("changed project selector approval modified selected project B".to_owned());
    }

    let _ = session.close().await;
    let _ = daemon.shutdown_tx.send(());
    failures
}

async fn run_unicode_format_character_prompts() -> Vec<String> {
    let tmp = TempDir::new().expect("temp unicode format fixture");
    let workspace = tmp.path().join("Unicode Format Workspace");
    std::fs::create_dir_all(workspace.join("src")).expect("create src");
    let root = Some(dunce::canonicalize(&workspace).expect("canonical workspace"));
    let large_insert = format!(
        "pub fn inserted() {{\n{}}}\n",
        "    let _ = 1;\n".repeat(201)
    );
    let format_file_path = "src/file\u{202e}name\u{2066}x\u{200b}.rs";
    let mut failures = Vec::new();

    for mode in [Mode::Legacy, Mode::Modern] {
        let server = standalone_server(root.clone());
        let mut client =
            StdioClient::connect(server, mode, form_capabilities(), "decline", None).await;
        client.server_requests.clear();
        let result = client
            .call_tool(
                "insert_symbol",
                json!({
                    "path": format_file_path,
                    "name": "target",
                    "content": large_insert.clone(),
                }),
                None,
            )
            .await;
        let label = format!("{} direct edit unicode-format path", mode.label());
        match prompt_message(mode, &client, &result) {
            Some(message) => {
                if contains_any_format_character(&message) {
                    failures.push(format!(
                        "{label}: prompt retains direction/zero-width format character: {message:?}"
                    ));
                }
                let lower = message.to_ascii_lowercase();
                for fragment in ["src/", "file", "name", ".rs"] {
                    if !lower.contains(fragment) {
                        failures.push(format!(
                            "{label}: prompt no longer names target ({fragment:?}): {message:?}"
                        ));
                    }
                }
            }
            None => failures.push(format!(
                "{label}: did not issue a prompt: {}",
                result_text(&result)
            )),
        }
        client.close().await;
    }

    let (_folder_parent, folder) = large_file_folder("target\u{202e}folder\u{2066}x\u{200b}");
    for mode in [Mode::Legacy, Mode::Modern] {
        let server = standalone_server(None);
        let mut client =
            StdioClient::connect(server, mode, form_capabilities(), "decline", None).await;
        client.server_requests.clear();
        let result = client
            .call_tool(
                "index_folder",
                json!({"path": folder.display().to_string()}),
                None,
            )
            .await;
        let label = format!("{} direct index unicode-format folder", mode.label());
        match prompt_message(mode, &client, &result) {
            Some(message) => {
                if contains_any_format_character(&message) {
                    failures.push(format!(
                        "{label}: prompt retains direction/zero-width format character: {message:?}"
                    ));
                }
                let lower = message.to_ascii_lowercase();
                for fragment in ["target", "folder"] {
                    if !lower.contains(fragment) {
                        failures.push(format!(
                            "{label}: prompt no longer names target folder ({fragment:?}): {message:?}"
                        ));
                    }
                }
            }
            None => failures.push(format!(
                "{label}: did not issue a prompt: {}",
                result_text(&result)
            )),
        }
        if folder.join(".symforge").exists() {
            failures.push(format!("{label}: declined prompt wrote folder .symforge"));
        }
        client.close().await;
    }
    failures
}

#[tokio::test]
async fn batch_insert_and_edit_prompts_report_distinct_target_files() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let failures = run_batch_prompt_distinct_file_names().await;
    assert!(
        failures.is_empty(),
        "batch prompt distinct file failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[tokio::test]
async fn edit_prompts_name_the_resolved_working_directory_checkout() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let failures = run_edit_prompt_resolved_working_directory_checkout().await;
    assert!(
        failures.is_empty(),
        "working_directory prompt target failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[tokio::test]
async fn project_selector_edit_prompts_name_the_selected_checkout_folder() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let failures = run_edit_prompt_project_selector_checkout().await;
    assert!(
        failures.is_empty(),
        "project selector prompt target failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[tokio::test]
async fn prompts_strip_unicode_direction_and_zero_width_format_characters() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let failures = run_unicode_format_character_prompts().await;
    assert!(
        failures.is_empty(),
        "unicode format prompt sanitization failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

// Server-only integration test: `symforge::cli` is compiled under `server`.
#![cfg(feature = "server")]

use std::path::PathBuf;

use serde_json::{Value, json};
use symforge::cli::InitSurface;
use symforge::cli::init::merge_symforge_hooks_for;
use symforge::process_util::hidden_command;
use tempfile::TempDir;

/// A fixture "symforge" program and project directory whose paths both contain
/// spaces. The program records its arguments into `recorded_args.txt` when run.
struct SpaceFixture {
    tmp: TempDir,
    program: String,
    project_dir: PathBuf,
    recorded_args: PathBuf,
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn setup_space_fixture() -> SpaceFixture {
    let tmp = TempDir::new().expect("temp fixture root");
    let program_dir = tmp.path().join("Program Files").join("Sym Forge");
    let project_dir = tmp.path().join("project folder");
    std::fs::create_dir_all(&program_dir).expect("create program dir with space");
    std::fs::create_dir_all(&project_dir).expect("create project dir with space");

    let program_path = program_dir.join("symforge");
    let recorded_args = tmp.path().join("recorded args.txt");
    let recorded_literal =
        shell_single_quote(&recorded_args.display().to_string().replace('\\', "/"));
    let script = format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {recorded_literal}\n");
    std::fs::write(&program_path, script).expect("write fixture symforge script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&program_path)
            .expect("stat fixture program")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&program_path, permissions)
            .expect("make fixture program executable");
    }

    let program = program_path.display().to_string().replace('\\', "/");
    SpaceFixture {
        tmp,
        program,
        project_dir,
        recorded_args,
    }
}

fn hook_command<'a>(settings: &'a Value, event: &str) -> &'a str {
    settings["hooks"][event][0]["hooks"][0]["command"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {event} hook command in {settings}"))
}

fn symforge_commands(entries: &[Value]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| entry["hooks"].as_array())
        .flatten()
        .filter_map(|hook| hook["command"].as_str())
        .filter(|command| command.contains("symforge") && command.contains(" hook"))
        .map(str::to_owned)
        .collect()
}

fn run_written_command(fixture: &SpaceFixture, command: &str) -> Result<Vec<String>, String> {
    let _ = std::fs::remove_file(&fixture.recorded_args);
    let output = hidden_command("sh")
        .args(["-c", command])
        .current_dir(&fixture.project_dir)
        .env("HOME", fixture.tmp.path())
        .env("USERPROFILE", fixture.tmp.path())
        .output()
        .map_err(|error| format!("could not spawn `sh -c` for {command:?}: {error}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!(
            "written hook command failed under `sh -c` from {}:\ncommand: {command}\nstatus: {}\nstderr: {stderr}",
            fixture.project_dir.display(),
            output.status
        ));
    }
    let recorded = std::fs::read_to_string(&fixture.recorded_args).map_err(|error| {
        format!(
            "written hook command did not run the fixture program at {}: {error}\ncommand: {command}\nstderr: {stderr}",
            fixture.program
        )
    })?;
    Ok(recorded.lines().map(str::to_owned).collect())
}

#[test]
fn claude_hook_commands_work_from_a_program_path_with_a_space() {
    let fixture = setup_space_fixture();
    let mut settings = json!({});
    merge_symforge_hooks_for(&mut settings, &fixture.program, InitSurface::Code);

    let mut failures = Vec::new();
    for (event, expected_args) in [
        ("PostToolUse", vec!["hook", "--background"]),
        ("SessionStart", vec!["hook", "session-start"]),
        ("UserPromptSubmit", vec!["hook", "prompt-submit"]),
    ] {
        let command = hook_command(&settings, event);
        match run_written_command(&fixture, command) {
            Ok(recorded) => {
                if recorded != expected_args {
                    failures.push(format!(
                        "{event}: recorded args {recorded:?}, expected {expected_args:?} (command: {command})"
                    ));
                }
            }
            Err(message) => failures.push(format!("{event}: {message}")),
        }
    }

    assert!(
        failures.is_empty(),
        "hook commands broke when the symforge program path contains a space ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

fn old_hook_entry(command: String, timeout: u64) -> Value {
    json!({
        "hooks": [{"type": "command", "command": command, "timeout": timeout}]
    })
}

#[test]
fn merge_replaces_old_quoted_and_unquoted_hooks_and_preserves_user_hooks() {
    let fixture = setup_space_fixture();
    let old_program = "/opt/Old Sym Forge/symforge";
    let user_post = json!({
        "matcher": "Bash",
        "hooks": [{"type": "command", "command": "/some/other/post-guard", "timeout": 3}]
    });
    let user_session = json!({
        "hooks": [{"type": "command", "command": "/some/other/session-start", "timeout": 3}]
    });
    let user_prompt = json!({
        "hooks": [{"type": "command", "command": "/some/other/prompt-submit", "timeout": 3}]
    });
    let user_pre = json!({
        "matcher": "Bash",
        "hooks": [{"type": "command", "command": "/some/other/pre-guard", "timeout": 3}]
    });

    let mut settings = json!({
        "hooks": {
            "PostToolUse": [
                old_hook_entry(format!("{old_program} hook --background"), 10),
                old_hook_entry(format!("\"{old_program}\" hook --background"), 10),
                old_hook_entry(format!("'{old_program}' hook edit"), 5),
                user_post.clone(),
            ],
            "SessionStart": [
                old_hook_entry(format!("{old_program} hook session-start"), 5),
                old_hook_entry(format!("\"{old_program}\" hook session-start"), 5),
                old_hook_entry(format!("'{old_program}' hook session-start"), 5),
                user_session.clone(),
            ],
            "UserPromptSubmit": [
                old_hook_entry(format!("{old_program} hook prompt-submit"), 5),
                old_hook_entry(format!("\"{old_program}\" hook prompt-submit"), 5),
                old_hook_entry(format!("'{old_program}' hook prompt-submit"), 5),
                user_prompt.clone(),
            ],
            "PreToolUse": [user_pre.clone()],
        }
    });

    merge_symforge_hooks_for(&mut settings, &fixture.program, InitSurface::Code);

    let mut failures = Vec::new();
    for (event, expected_suffix) in [
        ("PostToolUse", "hook --background"),
        ("SessionStart", "hook session-start"),
        ("UserPromptSubmit", "hook prompt-submit"),
    ] {
        let entries = settings["hooks"][event]
            .as_array()
            .unwrap_or_else(|| panic!("{event} is not an array"));
        let commands = symforge_commands(entries);
        if commands.len() != 1 {
            failures.push(format!(
                "{event}: expected exactly one symforge hook, found {}: {commands:?}",
                commands.len()
            ));
        } else if !commands[0].ends_with(expected_suffix) {
            failures.push(format!(
                "{event}: fresh hook command {:?} does not end with {expected_suffix:?}",
                commands[0]
            ));
        }
        let old = entries
            .iter()
            .filter_map(|entry| entry["hooks"].as_array())
            .flatten()
            .filter_map(|hook| hook["command"].as_str())
            .filter(|command| command.contains(old_program))
            .collect::<Vec<_>>();
        if !old.is_empty() {
            failures.push(format!(
                "{event}: old symforge hooks survived the merge: {old:?}"
            ));
        }
        let user = match event {
            "PostToolUse" => &user_post,
            "SessionStart" => &user_session,
            _ => &user_prompt,
        };
        let matching_user = entries.iter().filter(|entry| *entry == user).count();
        if matching_user != 1 || entries.len() != 2 {
            failures.push(format!(
                "{event}: expected user hook once plus one fresh hook, got entries={entries:?}"
            ));
        }
    }

    if settings["hooks"]["PreToolUse"] != json!([user_pre]) {
        failures.push(format!(
            "PreToolUse user hook changed: {}",
            settings["hooks"]["PreToolUse"]
        ));
    }

    assert!(
        failures.is_empty(),
        "hook merge replacement failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

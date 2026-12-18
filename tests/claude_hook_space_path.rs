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
    program_path: PathBuf,
    project_dir: PathBuf,
    recorded_args: PathBuf,
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn setup_space_fixture() -> SpaceFixture {
    setup_hook_fixture("Program Files/Sym Forge")
}

fn setup_hook_fixture(program_dir_rel: &str) -> SpaceFixture {
    let tmp = TempDir::new().expect("temp fixture root");
    let program_dir = program_dir_rel
        .split('/')
        .fold(tmp.path().to_path_buf(), |path, part| path.join(part));
    let project_dir = tmp.path().join("project folder");
    std::fs::create_dir_all(&program_dir).expect("create program fixture dir");
    std::fs::create_dir_all(&project_dir).expect("create project dir");

    let program_path = program_dir.join(if cfg!(windows) {
        "symforge.cmd"
    } else {
        "symforge"
    });
    let recorded_args = tmp.path().join("recorded args.txt");
    #[cfg(windows)]
    {
        let script = format!("@echo off\r\necho %* > \"{}\"\r\n", recorded_args.display());
        std::fs::write(&program_path, script).expect("write fixture symforge cmd script");
    }
    #[cfg(not(windows))]
    {
        let recorded_literal =
            shell_single_quote(&recorded_args.display().to_string().replace('\\', "/"));
        let script = format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {recorded_literal}\n");
        std::fs::write(&program_path, script).expect("write fixture symforge script");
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
        program_path,
        project_dir,
        recorded_args,
    }
}

fn hook_entry<'a>(settings: &'a Value, event: &str) -> &'a Value {
    &settings["hooks"][event][0]["hooks"][0]
}

fn is_own_symforge_hook(hook: &Value) -> bool {
    let Some(command) = hook["command"].as_str() else {
        return false;
    };
    if command.contains("symforge") && command.contains(" hook") {
        return true;
    }
    command.contains("symforge")
        && hook["args"]
            .as_array()
            .is_some_and(|args| args.iter().any(|arg| arg.as_str() == Some("hook")))
}

fn symforge_hooks(entries: &[Value]) -> Vec<&Value> {
    entries
        .iter()
        .filter_map(|entry| entry["hooks"].as_array())
        .flatten()
        .filter(|hook| is_own_symforge_hook(hook))
        .collect()
}

fn hook_matches_expected_args(hook: &Value, expected_args: &[&str]) -> bool {
    if let Some(args) = hook["args"].as_array() {
        let actual: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
        return actual == expected_args;
    }
    hook["command"]
        .as_str()
        .is_some_and(|command| command.ends_with(&expected_args.join(" ")))
}

fn hook_command_args(hook: &Value) -> Result<(String, Vec<String>), String> {
    let command = hook["command"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("hook has no string command: {hook}"))?;
    let args = hook["args"]
        .as_array()
        .ok_or_else(|| format!("hook has no direct args array: {hook}"))?
        .iter()
        .map(|arg| {
            arg.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("hook args contains non-string: {hook}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((command, args))
}

fn run_direct_command(
    fixture: &SpaceFixture,
    command: &str,
    args: &[String],
) -> Result<Vec<String>, String> {
    let _ = std::fs::remove_file(&fixture.recorded_args);
    let output = hidden_command(command)
        .args(args)
        .current_dir(&fixture.project_dir)
        .env("HOME", fixture.tmp.path())
        .env("USERPROFILE", fixture.tmp.path())
        .output()
        .map_err(|error| format!("could not spawn direct command {command:?} {args:?}: {error}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!(
            "direct hook command failed from {}:\ncommand: {command:?} args={args:?}\nstatus: {}\nstderr: {stderr}",
            fixture.project_dir.display(),
            output.status
        ));
    }
    let recorded = std::fs::read_to_string(&fixture.recorded_args).map_err(|error| {
        format!(
            "direct hook command did not run fixture program {}: {error}\ncommand: {command:?} args={args:?}\nstderr: {stderr}",
            fixture.program
        )
    })?;
    Ok(recorded.split_whitespace().map(str::to_owned).collect())
}

fn run_legacy_shell_command(fixture: &SpaceFixture, command: &str) -> Result<Vec<String>, String> {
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
            "legacy hook command failed under `sh -c` from {}:\ncommand: {command}\nstatus: {}\nstderr: {stderr}",
            fixture.project_dir.display(),
            output.status
        ));
    }
    let recorded = std::fs::read_to_string(&fixture.recorded_args).map_err(|error| {
        format!(
            "legacy hook command did not run fixture program {}: {error}\ncommand: {command}\nstderr: {stderr}",
            fixture.program
        )
    })?;
    Ok(recorded.split_whitespace().map(str::to_owned).collect())
}

fn run_written_command(fixture: &SpaceFixture, hook: &Value) -> Result<Vec<String>, String> {
    if let Some(args) = hook["args"].as_array() {
        let command = hook["command"]
            .as_str()
            .ok_or_else(|| format!("direct hook has no string command: {hook}"))?;
        let args: Vec<String> = args
            .iter()
            .map(|arg| {
                arg.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("direct hook arg is not a string: {hook}"))
            })
            .collect::<Result<_, _>>()?;
        run_direct_command(fixture, command, &args)
    } else {
        let command = hook["command"]
            .as_str()
            .ok_or_else(|| format!("legacy hook has no string command: {hook}"))?;
        run_legacy_shell_command(fixture, command)
    }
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
        let hook = hook_entry(&settings, event);
        let command = hook["command"].as_str().unwrap_or("<missing command>");
        match run_written_command(&fixture, hook) {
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
        let hooks = symforge_hooks(entries);
        let expected_args: Vec<&str> = expected_suffix.split_whitespace().collect();
        if hooks.len() != 1 {
            failures.push(format!(
                "{event}: expected exactly one symforge hook, found {}: {hooks:?}",
                hooks.len()
            ));
        } else if !hook_matches_expected_args(hooks[0], &expected_args) {
            failures.push(format!(
                "{event}: fresh hook {:?} does not match args {expected_args:?}",
                hooks[0]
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

fn direct_hook_entry(command: &str, args: &[&str], timeout: u64) -> Value {
    json!({
        "hooks": [{"type": "command", "command": command, "args": args, "timeout": timeout}]
    })
}

fn assert_direct_hook_shape(
    fixture: &SpaceFixture,
    hook: &Value,
    label: &str,
    expected_args: &[&str],
    failures: &mut Vec<String>,
) {
    let (command, args) = match hook_command_args(hook) {
        Ok(parts) => parts,
        Err(error) => {
            failures.push(format!("{label}: {error}"));
            (
                hook["command"].as_str().unwrap_or("").to_owned(),
                Vec::new(),
            )
        }
    };
    if command.contains(" hook") {
        failures.push(format!(
            "{label}: direct command must not embed hook arguments in a shell string: {command:?}"
        ));
    }
    let expected_args: Vec<String> = expected_args.iter().map(|arg| (*arg).to_owned()).collect();
    if args != expected_args {
        failures.push(format!(
            "{label}: args {args:?}, expected {expected_args:?} (hook: {hook})"
        ));
    }
    match (
        dunce::canonicalize(&command),
        dunce::canonicalize(&fixture.program_path),
    ) {
        (Ok(actual), Ok(expected)) if actual == expected => {}
        (actual, expected) => failures.push(format!(
            "{label}: command path {command:?} canon={actual:?}, expected fixture program canon={expected:?}"
        )),
    }
}

fn powershell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn git_bash_program() -> String {
    if hidden_command("sh")
        .args(["-c", "exit 0"])
        .output()
        .is_ok_and(|output| output.status.success())
    {
        return "sh".to_owned();
    }
    #[cfg(windows)]
    for candidate in [
        "C:/Program Files/Git/usr/bin/sh.exe",
        "C:/Program Files/Git/bin/sh.exe",
        "C:/Program Files/Git/bin/bash.exe",
    ] {
        if std::path::Path::new(candidate).is_file() {
            return candidate.to_owned();
        }
    }
    "sh".to_owned()
}

fn shell_available(kind: &str) -> bool {
    match kind {
        "git-bash" => hidden_command(git_bash_program())
            .args(["-c", "exit 0"])
            .output()
            .is_ok_and(|output| output.status.success()),
        "windows-powershell" => hidden_command("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", "exit 0"])
            .output()
            .is_ok_and(|output| output.status.success()),
        "powershell-7" => hidden_command("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", "exit 0"])
            .output()
            .is_ok_and(|output| output.status.success()),
        other => panic!("unknown shell context {other}"),
    }
}

fn run_shell_script(
    fixture: &SpaceFixture,
    kind: &str,
    script: &str,
) -> Result<Vec<String>, String> {
    let _ = std::fs::remove_file(&fixture.recorded_args);
    let output = match kind {
        "git-bash" => hidden_command(git_bash_program())
            .args(["-c", script])
            .current_dir(&fixture.project_dir)
            .env("HOME", fixture.tmp.path())
            .env("USERPROFILE", fixture.tmp.path())
            .output(),
        "windows-powershell" => hidden_command("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .current_dir(&fixture.project_dir)
            .env("HOME", fixture.tmp.path())
            .env("USERPROFILE", fixture.tmp.path())
            .output(),
        "powershell-7" => hidden_command("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .current_dir(&fixture.project_dir)
            .env("HOME", fixture.tmp.path())
            .env("USERPROFILE", fixture.tmp.path())
            .output(),
        other => return Err(format!("unknown shell context {other}")),
    }
    .map_err(|error| format!("could not spawn {kind} for {script:?}: {error}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!(
            "{kind} hook invocation failed from {}:\nscript: {script}\nstatus: {}\nstderr: {stderr}",
            fixture.project_dir.display(),
            output.status
        ));
    }
    let recorded = std::fs::read_to_string(&fixture.recorded_args).map_err(|error| {
        format!(
            "{kind} hook invocation did not run fixture program {}: {error}\nscript: {script}\nstderr: {stderr}",
            fixture.program
        )
    })?;
    Ok(recorded.split_whitespace().map(str::to_owned).collect())
}

/// Execute the written hook entry through a shell. New direct-form entries have
/// no shell string; to exercise their exact command path and argv under each
/// shell we quote those exact values with the shell's native quoting. Legacy
/// shell-string entries are executed verbatim as written.
fn run_hook_in_shell(
    fixture: &SpaceFixture,
    hook: &Value,
    kind: &str,
) -> Result<Vec<String>, String> {
    let command = hook["command"]
        .as_str()
        .ok_or_else(|| format!("hook has no string command: {hook}"))?;
    let script = if let Some(args) = hook["args"].as_array() {
        let args: Vec<String> = args
            .iter()
            .map(|arg| {
                arg.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("hook arg is not a string: {hook}"))
            })
            .collect::<Result<_, _>>()?;
        match kind {
            "git-bash" => {
                let mut parts = vec![shell_single_quote(command)];
                parts.extend(args.iter().map(|arg| shell_single_quote(arg)));
                parts.join(" ")
            }
            "windows-powershell" | "powershell-7" => {
                let mut parts = vec![format!("& {}", powershell_single_quote(command))];
                parts.extend(args.iter().map(|arg| powershell_single_quote(arg)));
                parts.join(" ")
            }
            other => return Err(format!("unknown shell context {other}")),
        }
    } else {
        command.to_owned()
    };
    run_shell_script(fixture, kind, &script)
}

#[test]
fn special_hook_paths_use_direct_entry_and_run_in_git_bash_powershell_pwsh_and_direct_start() {
    let cases = [
        (
            "space and brackets",
            "Program Files (x86)/Sym [Forge]",
            "Sym [Forge]",
            true,
        ),
        ("shell metachar dollar", "dollar$only", "dollar$only", false),
    ];
    let mut failures = Vec::new();
    for (label, dir_rel, expected_fragment, expect_space) in cases {
        let fixture = setup_hook_fixture(dir_rel);
        assert!(
            fixture.program.contains(expected_fragment),
            "{label}: fixture program path {:?} missing {expected_fragment:?}",
            fixture.program
        );
        assert_eq!(
            fixture.program.contains(' '),
            expect_space,
            "{label}: fixture program path {:?} space expectation",
            fixture.program
        );
        let check_shell = |shell: &str, failures: &mut Vec<String>| {
            if !shell_available(shell) {
                if shell == "windows-powershell" && cfg!(windows) {
                    failures.push(format!(
                        "{label}: Windows PowerShell is unexpectedly unavailable on Windows"
                    ));
                } else {
                    eprintln!("skipping {shell} hook test: shell not available");
                }
                return false;
            }
            true
        };

        let mut settings = json!({});
        merge_symforge_hooks_for(&mut settings, &fixture.program, InitSurface::Code);
        for (event, expected_args) in [
            ("PostToolUse", ["hook", "--background"]),
            ("SessionStart", ["hook", "session-start"]),
            ("UserPromptSubmit", ["hook", "prompt-submit"]),
        ] {
            let hook = hook_entry(&settings, event);
            let hook_label = format!("{label} {event}");
            assert_direct_hook_shape(&fixture, hook, &hook_label, &expected_args, &mut failures);
            let command = hook["command"].as_str().unwrap_or("");
            let args: Vec<String> = hook["args"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            match run_direct_command(&fixture, command, &args) {
                Ok(recorded) => {
                    if recorded != expected_args {
                        failures.push(format!(
                            "{hook_label} direct start: recorded args {recorded:?}, expected {expected_args:?} (command: {command:?})"
                        ));
                    }
                }
                Err(message) => failures.push(format!("{hook_label} direct start: {message}")),
            }
            for shell in ["git-bash", "windows-powershell", "powershell-7"] {
                if !check_shell(shell, &mut failures) {
                    continue;
                }
                match run_hook_in_shell(&fixture, hook, shell) {
                    Ok(recorded) => {
                        if recorded != expected_args {
                            failures.push(format!(
                                "{hook_label} {shell}: recorded args {recorded:?}, expected {expected_args:?} (hook: {hook})"
                            ));
                        }
                    }
                    Err(message) => failures.push(format!("{hook_label} {shell}: {message}")),
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "special hook path execution failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

fn is_legacy_shell_safe_path(path: &str) -> bool {
    path.chars()
        .all(|ch| ch.is_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | ':'))
}

fn check_plain_hook_path_case(label: &str, fixture: &SpaceFixture, failures: &mut Vec<String>) {
    let old_plain = "/opt/old/bin/symforge";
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
    let mut settings = json!({
        "hooks": {
            "PostToolUse": [
                old_hook_entry(format!("{old_plain} hook --background"), 10),
                old_hook_entry(format!("\"{old_plain}\" hook --background"), 10),
                user_post.clone(),
            ],
            "SessionStart": [
                old_hook_entry(format!("{old_plain} hook session-start"), 5),
                user_session.clone(),
            ],
            "UserPromptSubmit": [
                old_hook_entry(format!("'{old_plain}' hook prompt-submit"), 5),
                user_prompt.clone(),
            ],
        }
    });
    let expected = [
        ("PostToolUse", ["hook", "--background"], &user_post),
        ("SessionStart", ["hook", "session-start"], &user_session),
        ("UserPromptSubmit", ["hook", "prompt-submit"], &user_prompt),
    ];
    let mut after_first = None;
    for init_round in 1..=3 {
        merge_symforge_hooks_for(&mut settings, &fixture.program, InitSurface::Code);
        for (event, expected_args, user) in expected {
            let entries = settings["hooks"][event]
                .as_array()
                .unwrap_or_else(|| panic!("{event} is not an array"));
            let hooks = symforge_hooks(entries);
            let expected_command = format!("{} {}", fixture.program, expected_args.join(" "));
            if hooks.len() != 1 {
                failures.push(format!(
                    "{label} init {init_round} {event}: expected one own hook, found {}: {hooks:?}",
                    hooks.len()
                ));
            } else {
                let hook = hooks[0];
                if hook.as_object().is_some_and(|obj| obj.contains_key("args")) {
                    failures.push(format!(
                        "{label} init {init_round} {event}: unquoted legacy path must have no args: {hook}"
                    ));
                }
                if hook["command"].as_str() != Some(expected_command.as_str()) {
                    failures.push(format!(
                        "{label} init {init_round} {event}: command {:?}, expected exact 13.1.7 unquoted shell command {expected_command:?}",
                        hook["command"]
                    ));
                }
                let command = hook["command"].as_str().unwrap_or("");
                for shell in ["git-bash", "windows-powershell", "powershell-7"] {
                    if !shell_available(shell) {
                        if shell == "windows-powershell" && cfg!(windows) {
                            failures.push(format!(
                                "{label} {event}: Windows PowerShell is unexpectedly unavailable on Windows"
                            ));
                        } else {
                            eprintln!("skipping {shell} {label} hook test: shell not available");
                        }
                        continue;
                    }
                    match run_hook_in_shell(fixture, hook, shell) {
                        Ok(recorded) if recorded == expected_args => {}
                        Ok(recorded) => failures.push(format!(
                            "{label} init {init_round} {event} {shell}: recorded args {recorded:?}, expected {expected_args:?} (command: {command:?})"
                        )),
                        Err(message) => failures.push(format!(
                            "{label} init {init_round} {event} {shell}: {message}"
                        )),
                    }
                }
                if let Some((program, arg_tail)) = command.split_once(' ') {
                    let args: Vec<String> =
                        arg_tail.split_whitespace().map(str::to_owned).collect();
                    match run_direct_command(fixture, program, &args) {
                        Ok(recorded) if recorded == expected_args => {}
                        Ok(recorded) => failures.push(format!(
                            "{label} init {init_round} {event} direct start: recorded args {recorded:?}, expected {expected_args:?}"
                        )),
                        Err(message) => failures.push(format!(
                            "{label} init {init_round} {event} direct start: {message}"
                        )),
                    }
                } else {
                    failures.push(format!(
                        "{label} init {init_round} {event}: cannot split legacy shell command {command:?} for direct start"
                    ));
                }
            }
            let stale = entries
                .iter()
                .filter_map(|entry| entry["hooks"].as_array())
                .flatten()
                .filter_map(|hook| hook["command"].as_str())
                .filter(|command| {
                    command
                        .to_ascii_lowercase()
                        .contains("/opt/old/bin/symforge")
                })
                .collect::<Vec<_>>();
            if !stale.is_empty() {
                failures.push(format!(
                    "{label} init {init_round} {event}: old plain/quoted hooks survived: {stale:?}"
                ));
            }
            if entries.iter().filter(|entry| **entry == *user).count() != 1 || entries.len() != 2 {
                failures.push(format!(
                    "{label} init {init_round} {event}: expected user hook once plus one plain hook, got {entries:?}"
                ));
            }
        }
        if init_round == 1 {
            after_first = Some(settings.clone());
        }
    }
    if let Some(first) = after_first
        && settings != first
    {
        failures.push(format!(
            "{label}: repeated init must be idempotent:\nafter first={first}\nafter later={settings}"
        ));
    }
}

#[test]
fn plain_hook_paths_keep_legacy_shell_command_shape_and_run_everywhere() {
    let mut failures = Vec::new();
    for (label, dir_rel) in [
        ("plain safe ascii", "plain-tools/version_1"),
        ("unicode e-acute no space", "café"),
    ] {
        let fixture = setup_hook_fixture(dir_rel);
        if !is_legacy_shell_safe_path(&fixture.program) {
            eprintln!(
                "skipping {label} fixture: temp path {:?} contains shell-special characters",
                fixture.program
            );
            continue;
        }
        check_plain_hook_path_case(label, &fixture, &mut failures);
    }
    assert!(
        failures.is_empty(),
        "plain/legacy hook path execution/shape failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn direct_hook_merge_replaces_legacy_quoted_and_direct_entries_and_is_idempotent() {
    let cases = [
        ("special", "Program Files (x86)/Sym [Forge]", true),
        ("special-metachar", "dollar$only", true),
        ("plain", "plain-tools/version_1", false),
        ("plain-unicode", "café", false),
    ];
    let old_program = "/opt/Old Sym Forge/symforge";
    let old_direct_program = "/old/direct/SymForge/bin/symforge";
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
    let initial_settings = json!({
        "hooks": {
            "PostToolUse": [
                old_hook_entry(format!("{old_program} hook --background"), 10),
                old_hook_entry(format!("\"{old_program}\" hook --background"), 10),
                old_hook_entry(format!("'{old_program}' hook edit"), 5),
                direct_hook_entry(old_direct_program, &["hook", "--background"], 10),
                user_post.clone(),
            ],
            "SessionStart": [
                old_hook_entry(format!("{old_program} hook session-start"), 5),
                old_hook_entry(format!("\"{old_program}\" hook session-start"), 5),
                direct_hook_entry(old_direct_program, &["hook", "session-start"], 5),
                user_session.clone(),
            ],
            "UserPromptSubmit": [
                old_hook_entry(format!("{old_program} hook prompt-submit"), 5),
                old_hook_entry(format!("'{old_program}' hook prompt-submit"), 5),
                direct_hook_entry(old_direct_program, &["hook", "prompt-submit"], 5),
                user_prompt.clone(),
            ],
            "PreToolUse": [user_pre.clone()],
        }
    });
    let expected = [
        ("PostToolUse", ["hook", "--background"], &user_post),
        ("SessionStart", ["hook", "session-start"], &user_session),
        ("UserPromptSubmit", ["hook", "prompt-submit"], &user_prompt),
    ];
    let mut failures = Vec::new();
    for (label, dir_rel, expect_direct) in cases {
        let fixture = setup_hook_fixture(dir_rel);
        if !expect_direct && !is_legacy_shell_safe_path(&fixture.program) {
            eprintln!(
                "skipping plain cleanup case: temp path {:?} contains non-plain characters",
                fixture.program
            );
            continue;
        }
        let mut settings = initial_settings.clone();
        let mut after_first = None;
        for init_round in 1..=3 {
            merge_symforge_hooks_for(&mut settings, &fixture.program, InitSurface::Code);
            for (event, expected_args, user) in expected {
                let entries = settings["hooks"][event]
                    .as_array()
                    .unwrap_or_else(|| panic!("{event} is not an array"));
                let hooks = symforge_hooks(entries);
                if hooks.len() != 1 {
                    failures.push(format!(
                        "{label} init {init_round} {event}: expected exactly one own hook, found {}: {hooks:?}",
                        hooks.len()
                    ));
                } else if expect_direct {
                    assert_direct_hook_shape(
                        &fixture,
                        hooks[0],
                        &format!("{label} init {init_round} {event}"),
                        &expected_args,
                        &mut failures,
                    );
                } else {
                    let expected_command =
                        format!("{} {}", fixture.program, expected_args.join(" "));
                    if hooks[0]
                        .as_object()
                        .is_some_and(|obj| obj.contains_key("args"))
                    {
                        failures.push(format!(
                            "{label} init {init_round} {event}: plain current path must have no args: {}",
                            hooks[0]
                        ));
                    }
                    if hooks[0]["command"].as_str() != Some(expected_command.as_str()) {
                        failures.push(format!(
                            "{label} init {init_round} {event}: command {:?}, expected unchanged legacy shell string {expected_command:?}",
                            hooks[0]["command"]
                        ));
                    }
                }
                let stale = entries
                    .iter()
                    .filter_map(|entry| entry["hooks"].as_array())
                    .flatten()
                    .filter_map(|hook| hook["command"].as_str())
                    .filter(|command| {
                        let lower = command.to_ascii_lowercase();
                        lower.contains("old sym forge") || lower.contains("old/direct/symforge")
                    })
                    .collect::<Vec<_>>();
                if !stale.is_empty() {
                    failures.push(format!(
                        "{label} init {init_round} {event}: legacy/quoted/direct old hooks survived: {stale:?}"
                    ));
                }
                if entries.iter().filter(|entry| **entry == *user).count() != 1
                    || entries.len() != 2
                {
                    failures.push(format!(
                        "{label} init {init_round} {event}: expected user hook once plus one fresh hook, got {entries:?}"
                    ));
                }
            }
            if settings["hooks"]["PreToolUse"] != json!([user_pre]) {
                failures.push(format!(
                    "{label} init {init_round}: PreToolUse user hook changed: {}",
                    settings["hooks"]["PreToolUse"]
                ));
            }
            if init_round == 1 {
                after_first = Some(settings.clone());
            }
        }
        if let Some(first) = after_first
            && settings != first
        {
            failures.push(format!(
                "{label}: repeated init must be idempotent:\nafter first={first}\nafter later={settings}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "hook cleanup/idempotence failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

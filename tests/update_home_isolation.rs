// Server-only integration test: `symforge::cli` is compiled under `server`.
#![cfg(feature = "server")]

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::json;
use symforge::cli::InitClient;
use symforge::cli::init::{
    resolve_user_home_dir, resolve_user_home_dir_from, run_init_user_scope_with_context,
};
use symforge::cli::update::reregister_harness_for_test;
use tempfile::TempDir;

fn write_fixture_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture parent directory");
    }
    std::fs::write(path, content).expect("write fixture file");
}

fn seed_stale_profile(home: &Path, label: &str) {
    let stale = format!("/stale/{label}/symforge");
    write_fixture_file(
        &home.join(".codex").join("config.toml"),
        &format!(
            "model = \"{label}-keep\"\n\n[mcp_servers.symforge]\ncommand = \"{stale}\"\nargs = []\n"
        ),
    );
    write_fixture_file(
        &home.join(".gemini").join("settings.json"),
        &serde_json::to_string_pretty(&json!({
            "theme": format!("{label}-keep"),
            "mcpServers": {
                "symforge": {"command": stale.clone(), "args": []}
            }
        }))
        .expect("serialize stale gemini settings"),
    );
    write_fixture_file(
        &home.join(".cursor").join("mcp.json"),
        &serde_json::to_string_pretty(&json!({
            "label": format!("{label}-keep"),
            "mcpServers": {
                "symforge": {"command": stale.clone(), "args": []}
            }
        }))
        .expect("serialize stale cursor config"),
    );
    write_fixture_file(
        &home.join(".grok").join("config.toml"),
        &format!(
            "model = \"{label}-keep\"\n\n[mcp_servers.symforge]\ncommand = \"{stale}\"\nargs = []\n"
        ),
    );
}

/// Snapshot every file and directory under `root`, keyed by slash-normalized
/// relative path. Directories carry `None`; files carry their bytes.
fn snapshot_tree(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut snapshot = BTreeMap::new();
    if !root.exists() {
        return snapshot;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).expect("read fixture directory");
        for entry in entries {
            let entry = entry.expect("read fixture entry");
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .expect("entry under fixture root")
                .to_string_lossy()
                .replace('\\', "/");
            let file_type = entry.file_type().expect("fixture entry file type");
            if file_type.is_dir() {
                snapshot.insert(relative, None);
                stack.push(path);
            } else {
                let bytes = std::fs::read(&path).expect("read fixture file bytes");
                snapshot.insert(relative, Some(bytes));
            }
        }
    }
    snapshot
}

fn normalize_text(text: &str) -> String {
    text.replace('\\', "/").to_ascii_lowercase()
}

fn contains_path_text(haystack: &str, path: &Path) -> bool {
    normalize_text(haystack).contains(&normalize_text(&path.display().to_string()))
}

fn stable_binary_path() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from("C:/Tools/SymForge/bin/symforge.exe")
    } else {
        PathBuf::from("/opt/symforge/bin/symforge")
    }
}

/// Read `mcpServers.symforge.command` / `mcp_servers.symforge.command` as a
/// parsed string so JSON/TOML escaping cannot hide a path mismatch.
fn config_command(path: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|error| format!("parse JSON {}: {error}", path.display()))?;
        value
            .pointer("/mcpServers/symforge/command")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("missing mcpServers.symforge.command in {}", path.display()))
    } else {
        let doc: toml_edit::DocumentMut = text
            .parse()
            .map_err(|error| format!("parse TOML {}: {error}", path.display()))?;
        doc.get("mcp_servers")
            .and_then(toml_edit::Item::as_table_like)
            .and_then(|table| table.get("symforge"))
            .and_then(toml_edit::Item::as_table_like)
            .and_then(|table| table.get("command"))
            .and_then(toml_edit::Item::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("missing mcp_servers.symforge.command in {}", path.display()))
    }
}

fn config_args(path: &Path) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|error| format!("parse JSON {}: {error}", path.display()))?;
        value
            .pointer("/mcpServers/symforge/args")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| format!("missing mcpServers.symforge.args in {}", path.display()))?
            .iter()
            .map(|arg| {
                arg.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("non-string arg in {}", path.display()))
            })
            .collect()
    } else {
        let doc: toml_edit::DocumentMut = text
            .parse()
            .map_err(|error| format!("parse TOML {}: {error}", path.display()))?;
        let array = doc
            .get("mcp_servers")
            .and_then(toml_edit::Item::as_table_like)
            .and_then(|table| table.get("symforge"))
            .and_then(toml_edit::Item::as_table_like)
            .and_then(|table| table.get("args"))
            .and_then(toml_edit::Item::as_array)
            .ok_or_else(|| format!("missing mcp_servers.symforge.args in {}", path.display()))?;
        array
            .iter()
            .map(|arg| {
                arg.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("non-string arg in {}", path.display()))
            })
            .collect()
    }
}

fn json_string_field(path: &Path, key: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("parse JSON {}: {error}", path.display()))?;
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing string field {key} in {}", path.display()))
}

fn toml_string_field(path: &Path, key: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    let doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|error| format!("parse TOML {}: {error}", path.display()))?;
    doc.get(key)
        .and_then(toml_edit::Item::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing string field {key} in {}", path.display()))
}

fn profile_settings_files(home: &Path) -> Vec<PathBuf> {
    [
        ".claude.json",
        ".claude/settings.json",
        ".claude/CLAUDE.md",
        ".codex/config.toml",
        ".codex/AGENTS.md",
        ".gemini/settings.json",
        ".gemini/GEMINI.md",
        ".gemini/trustedFolders.json",
        ".gemini/antigravity/mcp_config.json",
        ".gemini/antigravity/AGENTS.md",
        ".cursor/mcp.json",
        ".cursor/rules/symforge.mdc",
        ".grok/config.toml",
        ".grok/AGENTS.md",
        ".cline/mcp.json",
        ".copilot/mcp-config.json",
        ".copilot/copilot-instructions.md",
        ".omp/agent/mcp.json",
        ".omp/agent/AGENTS.md",
        ".config/opencode/opencode.json",
        ".config/opencode/AGENTS.md",
        ".config/kilo/kilo.jsonc",
        ".config/kilo/kilo.json",
        ".kilocode/mcp.json",
    ]
    .into_iter()
    .map(|relative| home.join(relative))
    .collect()
}

fn snapshot_profile_settings(home: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    profile_settings_files(home)
        .into_iter()
        .map(|path| {
            let bytes = std::fs::read(&path).ok();
            (path, bytes)
        })
        .collect()
}

fn changed_or_new_files(
    before: &BTreeMap<String, Option<Vec<u8>>>,
    after: &BTreeMap<String, Option<Vec<u8>>>,
    root: &Path,
) -> Vec<PathBuf> {
    after
        .iter()
        .filter_map(|(relative, after_entry)| {
            let Some(bytes) = after_entry else {
                return None; // directory entry
            };
            if let Some(Some(before_bytes)) = before.get(relative)
                && before_bytes == bytes
            {
                return None;
            }
            Some(root.join(relative))
        })
        .collect()
}

#[test]
fn resolve_user_home_dir_precedence_prefers_home_then_userprofile_then_system() {
    let home = PathBuf::from("/fixture/home");
    let userprofile = PathBuf::from("/fixture/userprofile");
    let system_home = PathBuf::from("/fixture/system");

    assert_eq!(
        resolve_user_home_dir_from(
            Some(home.as_os_str().to_os_string()),
            Some(userprofile.as_os_str().to_os_string()),
            Some(system_home.clone()),
        ),
        Some(home),
        "non-empty HOME must win over USERPROFILE and the platform home"
    );
    assert_eq!(
        resolve_user_home_dir_from(
            Some(OsString::new()),
            Some(userprofile.as_os_str().to_os_string()),
            Some(system_home.clone()),
        ),
        Some(userprofile),
        "empty HOME must fall back to USERPROFILE"
    );
    assert_eq!(
        resolve_user_home_dir_from(None, None, Some(system_home.clone())),
        Some(system_home.clone()),
        "both HOME and USERPROFILE absent must fall back to the platform home"
    );
    assert_eq!(
        resolve_user_home_dir_from(
            Some(OsString::new()),
            Some(OsString::new()),
            Some(system_home.clone()),
        ),
        Some(system_home),
        "empty HOME and USERPROFILE must fall back to the platform home"
    );
    assert_eq!(resolve_user_home_dir_from(None, None, None), None);
}

#[test]
fn user_scope_init_updates_redirected_home_and_leaves_fake_profile_untouched() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.blocking_lock();
    let tmp = TempDir::new().expect("temp root");
    let redirected_home = tmp.path().join("redirected-home");
    let fake_profile = tmp.path().join("fake-real-profile");
    let empty_bin = tmp.path().join("empty-bin");
    std::fs::create_dir_all(&empty_bin).expect("empty bin dir");
    seed_stale_profile(&redirected_home, "redirected-home");
    seed_stale_profile(&fake_profile, "fake-real-profile");

    let _path = stel_surface_env::EnvVarGuard::set(
        "PATH",
        empty_bin.to_str().expect("utf8 empty bin path"),
    );
    let _claude_config_dir = stel_surface_env::EnvVarGuard::unset("CLAUDE_CONFIG_DIR");

    let binary = stable_binary_path();
    let binary_text = binary.display().to_string();
    let profile_before = snapshot_tree(&fake_profile);
    let mut failures = Vec::new();

    // One explicit installed-tool slug updates only that user config in H1.
    if let Err(error) = run_init_user_scope_with_context(
        InitClient::Codex,
        &redirected_home,
        &fake_profile,
        &binary,
    ) {
        failures.push(format!("explicit Codex user-scope init failed: {error:#}"));
    }
    if snapshot_tree(&fake_profile) != profile_before {
        failures.push(format!(
            "explicit Codex user-scope init changed the fake real profile at {}",
            fake_profile.display()
        ));
    }
    let codex_config_path = redirected_home.join(".codex/config.toml");
    match config_command(&codex_config_path) {
        Ok(command) if normalize_text(&command) == normalize_text(&binary_text) => {}
        Ok(command) => failures.push(format!(
            "Codex user-scope init wrote command {command:?}, expected {binary_text:?} in {}",
            codex_config_path.display()
        )),
        Err(error) => failures.push(format!("Codex user-scope init: {error}")),
    }
    match toml_string_field(&codex_config_path, "model") {
        Ok(model) if model == "redirected-home-keep" => {}
        Ok(model) => failures.push(format!(
            "Codex user-scope init changed model marker to {model:?}"
        )),
        Err(error) => failures.push(format!("Codex user-scope init marker: {error}")),
    }

    // InitClient::All repairs every installed user-scope harness in H1 and
    // still must not touch the working directory H2.
    if let Err(error) =
        run_init_user_scope_with_context(InitClient::All, &redirected_home, &fake_profile, &binary)
    {
        failures.push(format!("All user-scope init failed: {error:#}"));
    }
    if snapshot_tree(&fake_profile) != profile_before {
        failures.push(format!(
            "All user-scope init changed the fake real profile at {}",
            fake_profile.display()
        ));
    }
    for (relative, marker_field) in [
        (".codex/config.toml", "model"),
        (".gemini/settings.json", "theme"),
        (".cursor/mcp.json", "label"),
        (".grok/config.toml", "model"),
    ] {
        let path = redirected_home.join(relative);
        match config_command(&path) {
            Ok(command) => {
                if normalize_text(&command) != normalize_text(&binary_text) {
                    failures.push(format!(
                        "All user-scope init wrote command {command:?}, expected {binary_text:?} in H1 {}",
                        path.display()
                    ));
                }
                if normalize_text(&command).contains(&normalize_text("/stale/redirected-home/")) {
                    failures.push(format!(
                        "All user-scope init left the stale command {command:?} in H1 {}",
                        path.display()
                    ));
                }
            }
            Err(error) => failures.push(format!("All user-scope init: {error}")),
        }
        match config_args(&path) {
            Ok(args) if args.is_empty() => {}
            Ok(args) => failures.push(format!(
                "All user-scope init changed args to {args:?} in H1 {}",
                path.display()
            )),
            Err(error) => failures.push(format!("All user-scope init args: {error}")),
        }
        let marker = if relative.ends_with(".json") {
            json_string_field(&path, marker_field)
        } else {
            toml_string_field(&path, marker_field)
        };
        match marker {
            Ok(value) if value == "redirected-home-keep" => {}
            Ok(value) => failures.push(format!(
                "All user-scope init changed {marker_field} marker to {value:?} in H1 {}",
                path.display()
            )),
            Err(error) => failures.push(format!("All user-scope init marker: {error}")),
        }
    }
    for forbidden in [
        ".mcp.json",
        ".kilo",
        ".kilocode",
        ".roo",
        ".vscode",
        ".continue",
        ".symforge",
        ".gitignore",
    ] {
        if fake_profile.join(forbidden).exists() {
            failures.push(format!(
                "user-scope init created project path {} under H2",
                fake_profile.join(forbidden).display()
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "user-scope init home isolation failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn update_reregister_child_uses_redirected_home_and_names_every_written_h1_file() {
    // Resolve the real profile before any HOME/USERPROFILE guard is installed
    // so the snapshot is read from the host profile, never a fixture.
    let real_home = dirs::home_dir();
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.blocking_lock();

    let tmp = TempDir::new().expect("temp root");
    let redirected_home = tmp.path().join("redirected-home");
    let fake_profile = tmp.path().join("fake-real-profile");
    let control_state = tmp.path().join("control-state");
    let appdata = redirected_home.join("AppData/Roaming");
    let localappdata = redirected_home.join("AppData/Local");
    let xdg_config = redirected_home.join(".config");
    let empty_bin = tmp.path().join("empty-bin");
    for dir in [
        &redirected_home,
        &fake_profile,
        &control_state,
        &appdata,
        &localappdata,
        &xdg_config,
        &empty_bin,
    ] {
        std::fs::create_dir_all(dir).expect("create fixture directory");
    }
    seed_stale_profile(&redirected_home, "redirected-home");
    seed_stale_profile(&fake_profile, "fake-real-profile");

    let real_profile_before = real_home
        .as_deref()
        .filter(|home| *home != redirected_home && *home != fake_profile)
        .map(snapshot_profile_settings);

    let home_str = redirected_home.to_str().expect("utf8 redirected home");
    let empty_bin_str = empty_bin.to_str().expect("utf8 empty bin");
    let _home = stel_surface_env::EnvVarGuard::set("HOME", home_str);
    let _userprofile = stel_surface_env::EnvVarGuard::set("USERPROFILE", home_str);
    let _appdata =
        stel_surface_env::EnvVarGuard::set("APPDATA", appdata.to_str().expect("utf8 appdata path"));
    let _localappdata = stel_surface_env::EnvVarGuard::set(
        "LOCALAPPDATA",
        localappdata.to_str().expect("utf8 localappdata path"),
    );
    let _xdg = stel_surface_env::EnvVarGuard::set(
        "XDG_CONFIG_HOME",
        xdg_config.to_str().expect("utf8 xdg config path"),
    );
    let _symforge_home = stel_surface_env::EnvVarGuard::set(
        "SYMFORGE_HOME",
        control_state.to_str().expect("utf8 control state path"),
    );
    let _claude_config_dir = stel_surface_env::EnvVarGuard::unset("CLAUDE_CONFIG_DIR");
    let _path = stel_surface_env::EnvVarGuard::set("PATH", empty_bin_str);

    // Prove the guarded environment resolves the child's home to H1.
    assert_eq!(std::env::var("HOME").expect("guarded HOME"), home_str);
    assert_eq!(
        std::env::var("USERPROFILE").expect("guarded USERPROFILE"),
        home_str
    );
    assert_eq!(
        std::env::var("APPDATA").expect("guarded APPDATA"),
        appdata.to_str().expect("utf8 appdata path")
    );
    assert_eq!(
        std::env::var("LOCALAPPDATA").expect("guarded LOCALAPPDATA"),
        localappdata.to_str().expect("utf8 localappdata path")
    );
    assert_eq!(
        std::env::var("XDG_CONFIG_HOME").expect("guarded XDG_CONFIG_HOME"),
        xdg_config.to_str().expect("utf8 xdg config path")
    );
    assert_eq!(
        std::env::var("SYMFORGE_HOME").expect("guarded SYMFORGE_HOME"),
        control_state.to_str().expect("utf8 control state path")
    );
    assert_eq!(
        resolve_user_home_dir().expect("resolve guarded user home"),
        redirected_home,
        "HOME guard must resolve init/update's one user home rule to H1"
    );

    let h1_before = snapshot_tree(&redirected_home);
    let h2_before = snapshot_tree(&fake_profile);
    let live_binary = Path::new(env!("CARGO_BIN_EXE_symforge"));
    let output = reregister_harness_for_test(live_binary, &fake_profile, "codex", None)
        .expect("re-register child with guarded redirected home must succeed");

    let h1_after = snapshot_tree(&redirected_home);
    let h2_after = snapshot_tree(&fake_profile);
    let written_h1 = changed_or_new_files(&h1_before, &h1_after, &redirected_home);
    let mut failures = Vec::new();

    if written_h1.is_empty() {
        failures.push("re-register child wrote no H1 user files".to_owned());
    }
    let codex_config_path = redirected_home.join(".codex/config.toml");
    let live_text = live_binary.display().to_string();
    match config_command(&codex_config_path) {
        Ok(command) if normalize_text(&command) == normalize_text(&live_text) => {}
        Ok(command) => failures.push(format!(
            "H1 Codex config command is {command:?}, expected live binary {live_text:?}: {}",
            codex_config_path.display()
        )),
        Err(error) => failures.push(format!("H1 Codex config: {error}")),
    }
    if let Ok(command) = config_command(&codex_config_path)
        && normalize_text(&command).contains(&normalize_text("/stale/redirected-home/"))
    {
        failures.push(format!(
            "H1 Codex config still contains the stale command {command:?}"
        ));
    }
    match toml_string_field(&codex_config_path, "model") {
        Ok(model) if model == "redirected-home-keep" => {}
        Ok(model) => failures.push(format!("H1 Codex config user marker changed to {model:?}")),
        Err(error) => failures.push(format!("H1 Codex config marker: {error}")),
    }
    if !contains_path_text(&output, &codex_config_path) {
        failures.push(format!(
            "combined output did not name H1 config path {}",
            codex_config_path.display()
        ));
    }
    for path in &written_h1 {
        if !contains_path_text(&output, path) {
            failures.push(format!(
                "combined output did not name written H1 file {}",
                path.display()
            ));
        }
    }
    if normalize_text(&output).contains(&normalize_text(&fake_profile.display().to_string())) {
        failures.push(format!(
            "combined output mentioned fake profile path H2 {}",
            fake_profile.display()
        ));
    }
    if h2_after != h2_before {
        failures.push(format!(
            "re-register child changed the fake real profile at {}: before={} after={}",
            fake_profile.display(),
            h2_before.len(),
            h2_after.len()
        ));
    }
    if let (Some(real_home), Some(before)) = (real_home.as_deref(), real_profile_before)
        && snapshot_profile_settings(real_home) != before
    {
        failures.push(format!(
            "real profile settings under {} changed during the guarded child run",
            real_home.display()
        ));
    }

    assert!(
        failures.is_empty(),
        "update re-register home isolation failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

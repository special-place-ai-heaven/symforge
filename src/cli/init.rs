//! `symforge init` command — client-aware Claude/Claude Desktop/Codex/Gemini/Kilo Code/OMP configuration.
//!
//! Strategy:
//! 1. Discover the absolute path of the running symforge binary.
//! 2. Configure Claude, Claude Desktop, Codex, Gemini, Kilo Code, or all based on the selected client target.
//! 3. For Claude (Code), merge symforge hook entries into `~/.claude/settings.json`
//!    and register the MCP server in `~/.claude.json`.
//! 4. For Claude Desktop, register the MCP server in `claude_desktop_config.json`.
//!    On Windows, a `.cmd` wrapper is generated to fix the System32 CWD issue.
//! 5. For Codex, register the MCP server in `~/.codex/config.toml`.
//! 6. For Kilo Code, register the MCP server in `.kilo/kilo.jsonc` (`mcp` + command array).
//! 7. Ensure runtime `.symforge/` state exists (global home when cwd is unsafe).
//!
//! Identification: a hook entry is symforge-owned when its hook command is a legacy shell
//! string containing `"symforge"` and `" hook"`, or a direct `{command, args}` entry whose
//! command contains `"symforge"` and whose args begin with `"hook"`. Owned entries are replaced.

use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use serde_json::{Value, json};
use toml_edit::{Array, DocumentMut, Item, Table, value};

use crate::paths;

use crate::cli::harness::{self, HarnessId};
use crate::cli::{InitClient, InitSurface};

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Outcome of checking and synchronizing one harness artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSync {
    /// Proper configuration already existed on disk; file was left untouched byte-for-byte.
    Unchanged,
    /// Configuration file or SymForge entry did not exist and was created.
    Created,
    /// Configuration existed with missing or wrong SymForge fields and was corrected.
    Corrected,
}

impl ConfigSync {
    fn mcp_verb(self) -> &'static str {
        match self {
            Self::Unchanged => "already properly configured in",
            Self::Created => "registered in",
            Self::Corrected => "repaired in",
        }
    }

    fn hooks_verb(self) -> &'static str {
        match self {
            Self::Unchanged => "already current in",
            Self::Created => "installed in",
            Self::Corrected => "repaired in",
        }
    }

    fn guidance_verb(self) -> &'static str {
        match self {
            Self::Unchanged => "already current in",
            Self::Created => "written to",
            Self::Corrected => "updated in",
        }
    }
}

thread_local! {
    static ANNOUNCE_INIT_WRITES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct AnnounceInitWritesGuard(bool);

impl AnnounceInitWritesGuard {
    fn set(enabled: bool) -> Self {
        Self(ANNOUNCE_INIT_WRITES.with(|cell| cell.replace(enabled)))
    }
}

impl Drop for AnnounceInitWritesGuard {
    fn drop(&mut self) {
        ANNOUNCE_INIT_WRITES.with(|cell| cell.set(self.0));
    }
}

fn init_atomic_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    crate::cli::harness_apply::atomic_write(path, bytes)?;
    if ANNOUNCE_INIT_WRITES.with(std::cell::Cell::get) {
        eprintln!("wrote {}", path.display());
    }
    Ok(())
}

#[derive(Debug)]
struct InitPaths {
    claude_settings: PathBuf,
    claude_config: PathBuf,
    claude_memory: PathBuf,
    claude_desktop_config: PathBuf,
    codex_config: PathBuf,
    codex_agents: PathBuf,
    grok_config: PathBuf,
    grok_agents: PathBuf,
    gemini_settings: PathBuf,
    gemini_memory: PathBuf,
    gemini_trusted_folders: PathBuf,
    antigravity_config: PathBuf,
    antigravity_agents: PathBuf,
    kilo_project_config: PathBuf,
    kilo_user_config: PathBuf,
    kilo_rules_guidance: PathBuf,
    opencode_config: PathBuf,
    opencode_agents: PathBuf,
    cline_config: PathBuf,
    roo_project_config: PathBuf,
    vscode_project_config: PathBuf,
    copilot_portable_config: PathBuf,
    copilot_instructions: PathBuf,
    continue_drop: PathBuf,
    cursor_config: PathBuf,
    cursor_rules_mdc: PathBuf,
    omp_config: PathBuf,
    omp_agents: PathBuf,
}

impl InitPaths {
    fn from_current_environment(home: &std::path::Path, working_dir: &std::path::Path) -> Self {
        let windows_appdata = desktop_windows_appdata(home);
        let mut paths = Self::from_home_working_dir_and_desktop_config(
            home,
            working_dir,
            claude_desktop_config_path(home, windows_appdata),
        );
        let claude_dir = claude_config_dir(home);
        paths.claude_settings = claude_dir.join("settings.json");
        paths.claude_memory = claude_dir.join("CLAUDE.md");
        paths
    }

    fn from_home_working_dir_and_desktop_config(
        home: &std::path::Path,
        working_dir: &std::path::Path,
        claude_desktop_config: PathBuf,
    ) -> Self {
        Self {
            claude_settings: home.join(".claude").join("settings.json"),
            claude_config: home.join(".claude.json"),
            claude_memory: home.join(".claude").join("CLAUDE.md"),
            claude_desktop_config,
            codex_config: home.join(".codex").join("config.toml"),
            codex_agents: home.join(".codex").join("AGENTS.md"),
            grok_config: home.join(".grok").join("config.toml"),
            grok_agents: home.join(".grok").join("AGENTS.md"),
            gemini_settings: home.join(".gemini").join("settings.json"),
            gemini_memory: home.join(".gemini").join("GEMINI.md"),
            gemini_trusted_folders: home.join(".gemini").join("trustedFolders.json"),
            antigravity_config: home
                .join(".gemini")
                .join("antigravity")
                .join("mcp_config.json"),
            antigravity_agents: home.join(".gemini").join("antigravity").join("AGENTS.md"),
            kilo_project_config: kilo_project_config_path(working_dir),
            kilo_user_config: kilo_user_config_path(home),
            kilo_rules_guidance: working_dir
                .join(".kilocode")
                .join("rules")
                .join("symforge.md"),
            opencode_config: opencode_user_config_path(home),
            opencode_agents: home.join(".config").join("opencode").join("AGENTS.md"),
            cline_config: home.join(".cline").join("mcp.json"),
            roo_project_config: working_dir.join(".roo").join("mcp.json"),
            vscode_project_config: working_dir.join(".vscode").join("mcp.json"),
            copilot_portable_config: home.join(".copilot").join("mcp-config.json"),
            copilot_instructions: home.join(".copilot").join("copilot-instructions.md"),
            continue_drop: working_dir
                .join(".continue")
                .join("mcpServers")
                .join("symforge.json"),
            cursor_config: home.join(".cursor").join("mcp.json"),
            cursor_rules_mdc: home.join(".cursor").join("rules").join("symforge.mdc"),
            omp_config: home.join(".omp").join("agent").join("mcp.json"),
            omp_agents: home.join(".omp").join("agent").join("AGENTS.md"),
        }
    }
}

/// OMP is installed when its config exists or `~/.omp` does. The config's
/// parent is `~/.omp/agent`, which is absent until the first user-scope write,
/// so the generic parent-dir check would miss a fresh `~/.omp`.
fn omp_installed(home: &std::path::Path, omp_config: &std::path::Path) -> bool {
    omp_config.exists() || home.join(".omp").is_dir()
}

/// Project Kilo file. `.kilo/` wins over a root `kilo.jsonc` when that directory
/// exists. A named init that finds neither creates `.kilo/kilo.jsonc`.
fn kilo_project_config_path(working_dir: &std::path::Path) -> PathBuf {
    let dot = working_dir.join(".kilo");
    if dot.is_dir() || dot.join("kilo.jsonc").is_file() || dot.join("kilo.json").is_file() {
        return kilo_config_file(&dot);
    }
    let root_jsonc = working_dir.join("kilo.jsonc");
    if root_jsonc.is_file() {
        return root_jsonc;
    }
    let root_json = working_dir.join("kilo.json");
    if root_json.is_file() {
        return root_json;
    }
    dot.join("kilo.jsonc")
}

pub(crate) fn kilo_user_config_path(home: &std::path::Path) -> PathBuf {
    kilo_config_file(&home.join(".config").join("kilo"))
}

fn kilo_config_file(dir: &std::path::Path) -> PathBuf {
    let jsonc = dir.join("kilo.jsonc");
    let json = dir.join("kilo.json");
    if json.is_file() && !jsonc.is_file() {
        json
    } else {
        jsonc
    }
}

fn kilo_user_installed(home: &std::path::Path) -> bool {
    let dir = home.join(".config").join("kilo");
    dir.is_dir() || dir.join("kilo.jsonc").is_file() || dir.join("kilo.json").is_file()
}

pub(crate) fn opencode_user_config_path(home: &std::path::Path) -> PathBuf {
    opencode_config_file(&home.join(".config").join("opencode"))
}

fn opencode_project_config_path(working_dir: &std::path::Path) -> PathBuf {
    opencode_config_file(working_dir)
}

fn opencode_config_file(dir: &std::path::Path) -> PathBuf {
    let json = dir.join("opencode.json");
    let jsonc = dir.join("opencode.jsonc");
    if jsonc.is_file() && !json.is_file() {
        jsonc
    } else {
        json
    }
}

fn opencode_installed(home: &std::path::Path, opencode_config: &std::path::Path) -> bool {
    opencode_config.exists() || home.join(".config").join("opencode").is_dir()
}

fn antigravity_installed(home: &std::path::Path, antigravity_config: &std::path::Path) -> bool {
    antigravity_config.exists() || home.join(".gemini").join("antigravity").is_dir()
}

pub(crate) fn claude_desktop_config_path(
    home: &std::path::Path,
    windows_appdata: Option<PathBuf>,
) -> PathBuf {
    // Claude Desktop config path varies by platform:
    // - Windows: %APPDATA%\Claude\claude_desktop_config.json
    // - macOS:   ~/Library/Application Support/Claude/claude_desktop_config.json
    // - Linux:   ~/.config/Claude/claude_desktop_config.json
    if cfg!(windows) {
        windows_appdata
            .unwrap_or_else(|| home.join("AppData").join("Roaming"))
            .join("Claude")
            .join("claude_desktop_config.json")
    } else if cfg!(target_os = "macos") {
        home.join("Library")
            .join("Application Support")
            .join("Claude")
            .join("claude_desktop_config.json")
    } else {
        // Linux path is NOT in the MCP.org Desktop tutorial (macOS and Windows
        // only). `~/.config/Claude/…` matches VS Code's discovery table and the
        // Python MCP SDK, not an Anthropic-authored MCP path. UNVERIFIED as
        // the Desktop app's real Linux file. Do not invent a second path.
        home.join(".config")
            .join("Claude")
            .join("claude_desktop_config.json")
    }
}

/// The Codex `tool_timeout_sec` earlier inits seeded, below Codex's 300 s default.
const LEGACY_SEEDED_CODEX_TOOL_TIMEOUT_SEC: i64 = 120;
/// The Gemini `timeout` (ms) earlier inits seeded, below Gemini's 600000 ms default.
const LEGACY_SEEDED_GEMINI_TIMEOUT_MS: u64 = 120_000;
const SYMFORGE_GUIDANCE_START: &str = "<!-- SYMFORGE START -->";
const SYMFORGE_GUIDANCE_END: &str = "<!-- SYMFORGE END -->";
const SYMFORGE_GUIDANCE_VERSION: &str = "<!-- symforge-version: ";

/// The ONE user-profile home rule shared by `init` and `update`: a non-empty
/// `HOME`, then `USERPROFILE`, then the platform home directory. `SYMFORGE_HOME`
/// is deliberately not consulted here; it names control state, not the profile.
pub fn resolve_user_home_dir() -> anyhow::Result<PathBuf> {
    resolve_user_home_dir_from(
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
        dirs::home_dir(),
    )
    .context("cannot determine home directory")
}

/// Pure core of [`resolve_user_home_dir`] so tests can prove the precedence
/// without mutating the process environment or touching a real profile.
pub fn resolve_user_home_dir_from(
    home_env: Option<std::ffi::OsString>,
    userprofile_env: Option<std::ffi::OsString>,
    system_home: Option<PathBuf>,
) -> Option<PathBuf> {
    for candidate in [home_env, userprofile_env].into_iter().flatten() {
        if !candidate.is_empty() {
            return Some(PathBuf::from(candidate));
        }
    }
    system_home
}

/// Under a redirected profile, Claude Desktop's config belongs under that
/// redirected home too; only an unredirected profile may honor `APPDATA`.
fn desktop_windows_appdata(home: &std::path::Path) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let appdata = std::env::var_os("APPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)?;
    match dirs::home_dir() {
        Some(system_home) if !same_home_path(home, &system_home) => None,
        _ => Some(appdata),
    }
}

fn same_home_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    fn normalized(path: &std::path::Path) -> String {
        let mut text = path
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase();
        let bytes = text.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b'/'
        {
            text = format!("{}:/{}", &text[1..2], &text[3..]);
        }
        text
    }
    if normalized(a) == normalized(b) {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => normalized(&ca) == normalized(&cb),
        _ => false,
    }
}

const SURFACE_ENV: &str = "SYMFORGE_SURFACE";
/// Internal env switch set by `update` on its `init` child (the new binary's
/// init also accepts `--user-scope`). User-scope writes only user-profile files
/// and never treats the working folder as a project.
pub(crate) const USER_SCOPE_ENV: &str = "SYMFORGE_INIT_USER_SCOPE";

fn user_scope_from_env() -> bool {
    std::env::var_os(USER_SCOPE_ENV)
        .is_some_and(|value| !value.is_empty() && value.as_os_str() != std::ffi::OsStr::new("0"))
}

thread_local! {
    // ponytail: thread-local pick keeps every `register_*` signature stable; pass it
    // explicitly if init ever runs harness writers on worker threads.
    static SURFACE_PICK: std::cell::Cell<Option<InitSurface>> = const { std::cell::Cell::new(None) };
}

/// The surface the user explicitly picked for this init run, if any.
fn surface_pick() -> Option<InitSurface> {
    SURFACE_PICK.with(std::cell::Cell::get)
}

/// Restores the previous pick on drop, so a pick never outlives its run.
struct SurfacePickGuard(Option<InitSurface>);

impl SurfacePickGuard {
    fn set(pick: Option<InitSurface>) -> Self {
        Self(SURFACE_PICK.with(|cell| cell.replace(pick)))
    }
}

impl Drop for SurfacePickGuard {
    fn drop(&mut self) {
        SURFACE_PICK.with(|cell| cell.set(self.0));
    }
}

/// Read the menu answer. Enter (or EOF) selects Code Mode; unknown input re-asks.
fn read_surface_choice(
    input: &mut impl std::io::BufRead,
    out: &mut impl std::io::Write,
) -> InitSurface {
    loop {
        let _ = writeln!(
            out,
            "Choose the SymForge surface:\n  1) Code mode (default)  2) Legacy direct-call compatibility  3) MCP compact\n[1-3, Enter = 1]: "
        );
        let mut line = String::new();
        if input.read_line(&mut line).unwrap_or(0) == 0 {
            return InitSurface::Code;
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "" | "1" | "code" => return InitSurface::Code,
            "2" | "full" => return InitSurface::Full,
            "3" | "compact" => return InitSurface::Compact,
            _ => {
                let _ = writeln!(out, "Unrecognised choice; enter 1, 2 or 3.");
            }
        }
    }
}

/// `--surface` wins; otherwise ask when both stdin and stdout are terminals;
/// otherwise `None` (keep what each harness entry already has, else Code).
pub fn resolve_surface_pick(flag: Option<InitSurface>) -> Option<InitSurface> {
    use std::io::IsTerminal;
    if flag.is_some() {
        return flag;
    }
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return None;
    }
    Some(read_surface_choice(
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    ))
}

/// First `symforge` entry under `value` (any nesting) that records a surface.
fn find_json_surface(value: &Value) -> Option<InitSurface> {
    match value {
        Value::Object(map) => {
            let own = map
                .get("symforge")
                .and_then(Value::as_object)
                .and_then(|entry| {
                    ["env", "environment"].iter().find_map(|key| {
                        entry
                            .get(*key)?
                            .get(SURFACE_ENV)?
                            .as_str()
                            .and_then(InitSurface::from_env_value)
                    })
                });
            own.or_else(|| map.values().find_map(find_json_surface))
        }
        Value::Array(items) => items.iter().find_map(find_json_surface),
        _ => None,
    }
}

/// The surface recorded in a harness config's `symforge` entry, if any.
fn configured_surface(path: &std::path::Path) -> Option<InitSurface> {
    let text = read_config_text(path).ok()?;
    if path.extension().is_some_and(|ext| ext == "toml") {
        let doc = text.parse::<DocumentMut>().ok()?;
        let raw = doc
            .get("mcp_servers")?
            .get("symforge")?
            .get("env")?
            .get(SURFACE_ENV)?
            .as_str()?;
        return InitSurface::from_env_value(raw);
    }
    find_json_surface(&serde_json::from_str::<Value>(&text).ok()?)
}

/// Surface to render guidance and hooks for: the explicit pick, else what the
/// harness entry holds after registration, else Code.
fn effective_surface(config_path: &std::path::Path) -> InitSurface {
    surface_pick()
        .or_else(|| configured_surface(config_path))
        .unwrap_or_default()
}

/// `mcp__symforge__*` names a surface exposes.
fn exposed_symforge_tools(surface: InitSurface) -> Vec<&'static str> {
    match surface {
        InitSurface::Code => vec![
            "mcp__symforge__code_search",
            "mcp__symforge__code_execute",
            "mcp__symforge__symforge_edit",
            "mcp__symforge__status",
        ],
        InitSurface::Compact => vec![
            "mcp__symforge__symforge",
            "mcp__symforge__symforge_edit",
            "mcp__symforge__status",
        ],
        InitSurface::Full => SYMFORGE_TOOL_NAMES.to_vec(),
    }
}

/// One warning per agent file whose frontmatter `tools:` line lists a
/// `mcp__symforge__*` tool the active surface does not expose.
fn unexposed_agent_tool_warnings(
    agents_dir: &std::path::Path,
    surface: InitSurface,
) -> Vec<String> {
    let exposed = exposed_symforge_tools(surface);
    let Ok(read_dir) = std::fs::read_dir(agents_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = read_dir
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    files.sort();
    let mut warnings = Vec::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let mut lines = text.lines();
        if lines.next().map(str::trim) != Some("---") {
            continue;
        }
        let mut missing: Vec<String> = Vec::new();
        for line in lines.take_while(|line| line.trim() != "---") {
            let Some(list) = line.trim_start().strip_prefix("tools:") else {
                continue;
            };
            for raw in list.split([',', ' ', '\t']) {
                let name = raw.trim_matches(['"', '\'', '[', ']']);
                if name.starts_with("mcp__symforge__")
                    && !exposed.contains(&name)
                    && !missing.iter().any(|m| m == name)
                {
                    missing.push(name.to_string());
                }
            }
        }
        if !missing.is_empty() {
            warnings.push(format!(
                "warning: agent {} lists {}, not exposed by the {} surface (exposed: {})",
                file.display(),
                missing.join(", "),
                surface.as_str(),
                exposed
                    .iter()
                    .filter_map(|name| name.strip_prefix("mcp__symforge__"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    warnings
}

/// Single-underscore `mcp__symforge_*` tool names exposed inside Oh My Pi (`omp`).
/// OMP strips a leading `<server>_` prefix from tool names (`symforge_edit` -> `mcp__symforge_edit`).
fn exposed_omp_symforge_tools(surface: InitSurface) -> Vec<String> {
    match surface {
        InitSurface::Code => vec![
            "mcp__symforge_code_search".to_string(),
            "mcp__symforge_code_execute".to_string(),
            "mcp__symforge_edit".to_string(),
            "mcp__symforge_status".to_string(),
        ],
        InitSurface::Compact => vec![
            "mcp__symforge_symforge".to_string(),
            "mcp__symforge_edit".to_string(),
            "mcp__symforge_status".to_string(),
        ],
        InitSurface::Full => SYMFORGE_TOOL_NAMES
            .iter()
            .filter_map(|name| name.strip_prefix("mcp__symforge__"))
            .map(|tool| {
                let stripped = tool.strip_prefix("symforge_").unwrap_or(tool);
                format!("mcp__symforge_{stripped}")
            })
            .collect(),
    }
}

fn unexposed_omp_agent_tool_warnings(
    agents_dir: &std::path::Path,
    surface: InitSurface,
) -> Vec<String> {
    let exposed = exposed_omp_symforge_tools(surface);
    let Ok(read_dir) = std::fs::read_dir(agents_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = read_dir
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    files.sort();
    let mut warnings = Vec::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let mut lines = text.lines();
        if lines.next().map(str::trim) != Some("---") {
            continue;
        }
        let mut missing: Vec<String> = Vec::new();
        for line in lines.take_while(|line| line.trim() != "---") {
            let Some(list) = line.trim_start().strip_prefix("tools:") else {
                continue;
            };
            for raw in list.split([',', ' ', '\t']) {
                let name = raw.trim_matches(['"', '\'', '[', ']']);
                if name.starts_with("mcp__symforge_")
                    && !exposed.iter().any(|allowed| allowed == name)
                    && !missing.iter().any(|m| m == name)
                {
                    missing.push(name.to_string());
                }
            }
        }
        if !missing.is_empty() {
            warnings.push(format!(
                "warning: OMP agent {} lists {}, not exposed by the {} surface (exposed: {})",
                file.display(),
                missing.join(", "),
                surface.as_str(),
                exposed.join(", ")
            ));
        }
    }
    warnings
}

fn omp_config_yml_enables_eval_namespaces(text: &str) -> bool {
    let Ok(val) = serde_saphyr::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return false;
    };
    val["mcp.evalNamespaces"].as_bool() == Some(true)
        || val["mcp"]["evalNamespaces"].as_bool() == Some(true)
}

fn omp_environment_warnings(
    home_dir: &std::path::Path,
    agent_dir: &std::path::Path,
    include_plugin_lock: bool,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if include_plugin_lock {
        let lock_path = home_dir
            .join(".omp")
            .join("plugins")
            .join("omp-plugins.lock.json");
        if lock_path.is_file()
            && let Ok(text) = read_config_text(&lock_path)
            && let Ok(val) = serde_json::from_str::<Value>(&text)
            && val["plugins"]["context-mode"]["enabled"].as_bool() == Some(true)
        {
            warnings.push(format!(
                "warning: OMP plugin context-mode is enabled in {}; it intercepts >4 KB Code Mode outputs into ctx_search and adds duplicate ctx_* schemas. Run `omp plugin disable context-mode`.",
                lock_path.display()
            ));
        }
    }

    let cfg_path = agent_dir.join("config.yml");
    if cfg_path.is_file()
        && let Ok(text) = read_config_text(&cfg_path)
        && omp_config_yml_enables_eval_namespaces(&text)
    {
        warnings.push(format!(
            "warning: OMP setting mcp.evalNamespaces is true in {}; this hides mcp__symforge_* bash commands required by OMP subagents.",
            cfg_path.display()
        ));
    }

    let mcp_path = agent_dir.join("mcp.json");
    if mcp_path.is_file()
        && let Ok(text) = read_config_text(&mcp_path)
        && let Ok(val) = serde_json::from_str::<Value>(&text)
        && val["disabledServers"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("symforge")))
    {
        warnings.push(format!(
            "warning: SymForge is listed in disabledServers in {}; run `/mcp enable symforge` in OMP when ready.",
            mcp_path.display()
        ));
    }

    warnings
}

fn sync_single_omp_profile(
    home_dir: &std::path::Path,
    prof_agent: &std::path::Path,
    prof_mcp: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    let sync = sync_omp_mcp_server(prof_mcp, binary_path)?;
    if sync != ConfigSync::Unchanged {
        eprintln!(
            "Oh My Pi profile MCP server {} {}",
            sync.mcp_verb(),
            prof_mcp.display()
        );
    }
    repair_if_symforge_present(&prof_agent.join(".mcp.json"), json_has_symforge, |path| {
        register_omp_mcp_server(path, binary_path)
    })?;
    let prof_surface = effective_surface(prof_mcp);
    let prof_agents_md = prof_agent.join("AGENTS.md");
    install_workflow_skills(&prof_agents_md, prof_surface)?;
    let guidance_sync = sync_guidance_markdown(&prof_agents_md, &guidance_block(prof_surface))?;
    if guidance_sync != ConfigSync::Unchanged {
        eprintln!(
            "Oh My Pi profile guidance {} {}",
            guidance_sync.guidance_verb(),
            prof_agents_md.display()
        );
    }
    let prof_agents_dir = prof_agent.join("agents");
    let repaired = reconcile_agent_symforge_tools(&prof_agents_dir, true, prof_surface)?;
    if repaired > 0 {
        eprintln!(
            "Oh My Pi profile subagents repaired ({repaired} file(s)) in {}",
            prof_agents_dir.display()
        );
    }
    for warning in unexposed_omp_agent_tool_warnings(&prof_agents_dir, prof_surface) {
        eprintln!("{warning}");
    }
    for warning in omp_environment_warnings(home_dir, prof_agent, false) {
        eprintln!("{warning}");
    }
    Ok(())
}

fn sync_omp_named_profiles(home_dir: &std::path::Path, binary_path: &str) {
    let profiles_dir = home_dir.join(".omp").join("profiles");
    let Ok(entries) = std::fs::read_dir(&profiles_dir) else {
        return;
    };
    let mut profile_dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    profile_dirs.sort();

    for profile_dir in profile_dirs {
        let prof_agent = profile_dir.join("agent");
        let prof_mcp = prof_agent.join("mcp.json");
        if !prof_mcp.is_file() {
            continue;
        }
        if let Err(err) = sync_single_omp_profile(home_dir, &prof_agent, &prof_mcp, binary_path) {
            eprintln!(
                "warning: skipping malformed Oh My Pi profile {}: {err}",
                prof_mcp.display()
            );
        }
    }
}

fn is_mutating_symforge_tool_token(raw: &str) -> bool {
    let suffix = raw
        .strip_prefix("mcp__symforge__")
        .or_else(|| raw.strip_prefix("mcp__symforge_"))
        .unwrap_or("");
    matches!(
        suffix,
        "replace_symbol_body"
            | "edit_within_symbol"
            | "insert_symbol"
            | "delete_symbol"
            | "batch_edit"
            | "batch_insert"
            | "batch_rename"
            | "symforge_edit"
            | "edit"
            | "curate_knowledge"
    )
}

fn canonical_agent_symforge_tools(
    omp_single_underscore: bool,
    surface: InitSurface,
    wants_edit: bool,
) -> Vec<String> {
    if omp_single_underscore {
        match surface {
            InitSurface::Code => {
                let mut out = vec![
                    "mcp__symforge_code_search".to_string(),
                    "mcp__symforge_code_execute".to_string(),
                    "mcp__symforge_status".to_string(),
                ];
                if wants_edit {
                    out.push("mcp__symforge_edit".to_string());
                }
                out
            }
            InitSurface::Compact => {
                let mut out = vec![
                    "mcp__symforge_symforge".to_string(),
                    "mcp__symforge_status".to_string(),
                ];
                if wants_edit {
                    out.push("mcp__symforge_edit".to_string());
                }
                out
            }
            InitSurface::Full => exposed_omp_symforge_tools(InitSurface::Full),
        }
    } else {
        match surface {
            InitSurface::Code => {
                let mut out = vec![
                    "mcp__symforge__code_search".to_string(),
                    "mcp__symforge__code_execute".to_string(),
                    "mcp__symforge__status".to_string(),
                ];
                if wants_edit {
                    out.push("mcp__symforge__symforge_edit".to_string());
                }
                out
            }
            InitSurface::Compact => {
                let mut out = vec![
                    "mcp__symforge__symforge".to_string(),
                    "mcp__symforge__status".to_string(),
                ];
                if wants_edit {
                    out.push("mcp__symforge__symforge_edit".to_string());
                }
                out
            }
            InitSurface::Full => SYMFORGE_TOOL_NAMES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }
}

/// Check subagent `.md` files in `agents_dir` and repair frontmatter `tools:` lines
/// that reference unexposed or wrong-prefix `mcp__symforge*` tools for `surface`.
/// Files that already list valid tools (or list no SymForge tools) are left untouched.
fn reconcile_agent_symforge_tools(
    agents_dir: &std::path::Path,
    omp_single_underscore: bool,
    surface: InitSurface,
) -> anyhow::Result<usize> {
    let Ok(read_dir) = std::fs::read_dir(agents_dir) else {
        return Ok(0);
    };
    let allowed: Vec<String> = if omp_single_underscore {
        exposed_omp_symforge_tools(surface)
    } else {
        exposed_symforge_tools(surface)
            .into_iter()
            .map(str::to_string)
            .collect()
    };
    let mut files: Vec<PathBuf> = read_dir
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    files.sort();

    let mut repaired = 0usize;
    for file in files {
        let Ok(existing) = std::fs::read_to_string(&file) else {
            continue;
        };
        let nl = if uses_crlf(&existing) { "\r\n" } else { "\n" };
        let trailing_nl = existing.ends_with('\n');
        let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
        if lines.first().map(|s| s.trim()) != Some("---") {
            continue;
        }
        let Some(end_fm) = lines.iter().skip(1).position(|l| l.trim() == "---") else {
            continue;
        };
        let end_fm = end_fm + 1;
        let mut changed = false;
        for line in &mut lines[1..end_fm] {
            let trimmed_start = line.trim_start();
            let indent_len = line.len() - trimmed_start.len();
            let indent = line[..indent_len].to_string();
            let Some(rest) = trimmed_start.strip_prefix("tools:") else {
                continue;
            };
            let bracketed = rest.trim().starts_with('[') && rest.trim().ends_with(']');
            let inner = rest.trim().trim_start_matches('[').trim_end_matches(']');
            let tokens: Vec<&str> = inner
                .split(',')
                .flat_map(|part| {
                    let t = part.trim();
                    if t.contains(' ') && !inner.contains(',') {
                        t.split_whitespace().collect::<Vec<_>>()
                    } else if t.is_empty() {
                        Vec::new()
                    } else {
                        vec![t]
                    }
                })
                .collect();
            let sf_tokens: Vec<&str> = tokens
                .iter()
                .copied()
                .filter(|tok| tok.trim_matches(['"', '\'']).starts_with("mcp__symforge_"))
                .collect();
            if sf_tokens.is_empty() {
                continue;
            }
            let all_valid = sf_tokens.iter().all(|tok| {
                let clean = tok.trim_matches(['"', '\'']);
                allowed.iter().any(|a| a == clean)
            });
            if all_valid {
                continue;
            }
            let wants_edit = sf_tokens
                .iter()
                .any(|tok| is_mutating_symforge_tool_token(tok.trim_matches(['"', '\''])));
            let replacement =
                canonical_agent_symforge_tools(omp_single_underscore, surface, wants_edit);
            let mut rebuilt: Vec<String> = Vec::new();
            let mut inserted = false;
            for tok in tokens {
                let clean = tok.trim_matches(['"', '\'']);
                if clean.starts_with("mcp__symforge_") {
                    if !inserted {
                        rebuilt.extend(replacement.iter().cloned());
                        inserted = true;
                    }
                } else {
                    rebuilt.push(tok.to_string());
                }
            }
            let joined = rebuilt.join(", ");
            *line = if bracketed {
                format!("{indent}tools: [{joined}]")
            } else {
                format!("{indent}tools: {joined}")
            };
            changed = true;
        }
        if changed {
            let mut out = lines.join(nl);
            if trailing_nl {
                out.push_str(nl);
            }
            init_atomic_write(&file, out.as_bytes())
                .with_context(|| format!("writing {}", file.display()))?;
            repaired += 1;
        }
    }
    Ok(repaired)
}

/// A CLAUDE.md that `@`-imports an AGENTS.md already carries its content.
fn imports_agents_md(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        line.starts_with('@') && line.ends_with("AGENTS.md")
    })
}

/// Drop the managed START..END block and the blank line it leaves behind.
fn remove_markdown_block(existing: &str) -> String {
    let Some(start) = existing.find(SYMFORGE_GUIDANCE_START) else {
        return existing.to_string();
    };
    let Some(end_offset) = existing[start..].find(SYMFORGE_GUIDANCE_END) else {
        return existing.to_string();
    };
    let end = start + end_offset + SYMFORGE_GUIDANCE_END.len();
    let nl = if uses_crlf(existing) { "\r\n" } else { "\n" };
    let before = existing[..start].trim_end_matches(['\r', '\n']);
    let after = existing[end..].trim_start_matches(['\r', '\n']);
    match (before.is_empty(), after.is_empty()) {
        (true, _) => after.to_string(),
        (false, true) => format!("{before}{nl}"),
        (false, false) => format!("{before}{nl}{nl}{after}"),
    }
}

fn remove_guidance_markdown(path: &std::path::Path) -> anyhow::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let existing =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let merged = remove_markdown_block(&existing);
    if merged == existing {
        return Ok(false);
    }
    init_atomic_write(path, merged.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

/// Write the Claude guidance, keeping one copy: when CLAUDE.md imports
/// AGENTS.md the block lives in `agents_md` only.
fn write_claude_guidance(
    claude_md: &std::path::Path,
    agents_md: &std::path::Path,
    surface: InitSurface,
) -> anyhow::Result<(std::path::PathBuf, ConfigSync)> {
    let imports = std::fs::read_to_string(claude_md)
        .map(|text| imports_agents_md(&text))
        .unwrap_or(false);
    if !imports {
        let sync = sync_guidance_markdown(claude_md, &guidance_block(surface))?;
        return Ok((claude_md.to_path_buf(), sync));
    }
    let removed_dup = remove_guidance_markdown(claude_md)?;
    let mut sync = sync_guidance_markdown(agents_md, &guidance_block(surface))?;
    if removed_dup && sync == ConfigSync::Unchanged {
        sync = ConfigSync::Corrected;
    }
    Ok((agents_md.to_path_buf(), sync))
}

/// Entry point called by main.rs for `symforge init`.
pub fn run_init(client: InitClient) -> anyhow::Result<()> {
    run_init_with_options(client, false, false, None)
}

/// Entry point for `symforge init` with opt-in `--code-skill` / `--skill-only` installation.
pub fn run_init_with_options(
    client: InitClient,
    code_skill: bool,
    skill_only: bool,
    surface: Option<InitSurface>,
) -> anyhow::Result<()> {
    run_init_with_options_scoped(client, code_skill, skill_only, surface, false)
}

/// [`run_init_with_options`] with the internal user-scope switch (`--user-scope`
/// or [`USER_SCOPE_ENV`]): user-scope writes only user-profile harness files and
/// never treats the working directory as a project.
pub(crate) fn run_init_with_options_scoped(
    client: InitClient,
    code_skill: bool,
    skill_only: bool,
    surface: Option<InitSurface>,
    user_scope: bool,
) -> anyhow::Result<()> {
    let user_scope = user_scope || user_scope_from_env();
    let home = resolve_user_home_dir()?;
    let binary_path = discover_binary_path();

    if skill_only {
        let written = install_code_skill_for_client(client, &home, &binary_path)?;
        if written.is_empty() {
            anyhow::bail!(
                "`--skill-only` wrote no SKILL.md for client {client:?} (supported skill targets: claude, codex, omp, or installed targets under `all`)"
            );
        }
        for skill_path in written {
            eprintln!("symforge-code skill written to {}", skill_path.display());
        }
        return Ok(());
    }

    let working_dir =
        std::env::current_dir().context("cannot determine current working directory")?;
    let paths = InitPaths::from_current_environment(&home, &working_dir);

    let _pick = SurfacePickGuard::set(resolve_surface_pick(surface));
    let configured =
        run_init_with_paths(client, paths, &home, &working_dir, &binary_path, user_scope);
    if code_skill && (configured.is_ok() || client == InitClient::All) {
        let written = install_code_skill_for_client(client, &home, &binary_path)?;
        for skill_path in written {
            eprintln!("symforge-code skill written to {}", skill_path.display());
        }
    }
    configured
}

/// Writes the opt-in `symforge-code/SKILL.md` for targeted shell-capable harnesses.
pub fn install_code_skill_for_client(
    client: InitClient,
    home_dir: &std::path::Path,
    binary_path: &std::path::Path,
) -> anyhow::Result<Vec<PathBuf>> {
    let bin_display = binary_path.display().to_string().replace('\\', "/");
    let body = render_symforge_code_skill_markdown(&bin_display);
    let mut targets: Vec<PathBuf> = Vec::new();

    let claude_config_dir = claude_config_dir(home_dir);
    let claude_installed = claude_config_dir.is_dir() || home_dir.join(".claude.json").exists();
    if client == InitClient::Claude || (client == InitClient::All && claude_installed) {
        targets.push(
            claude_config_dir
                .join("skills")
                .join("symforge-code")
                .join("SKILL.md"),
        );
    }

    let codex_installed = home_dir.join(".codex").is_dir();
    if client == InitClient::Codex || (client == InitClient::All && codex_installed) {
        targets.push(
            home_dir
                .join(".codex")
                .join("skills")
                .join("symforge-code")
                .join("SKILL.md"),
        );
    }

    let omp_present = home_dir.join(".omp").is_dir();
    if client == InitClient::Omp || (client == InitClient::All && omp_present) {
        targets.push(
            home_dir
                .join(".omp")
                .join("agent")
                .join("skills")
                .join("symforge-code")
                .join("SKILL.md"),
        );
    }

    let opencode_present = home_dir.join(".config").join("opencode").is_dir();
    if client == InitClient::OpenCode || (client == InitClient::All && opencode_present) {
        targets.push(
            home_dir
                .join(".config")
                .join("opencode")
                .join("skills")
                .join("symforge-code")
                .join("SKILL.md"),
        );
    }

    for skill_file in &targets {
        if let Some(parent) = skill_file.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        init_atomic_write(skill_file, body.as_bytes())
            .with_context(|| format!("writing {}", skill_file.display()))?;
    }
    Ok(targets)
}

fn claude_config_dir(home: &std::path::Path) -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"))
}

fn usable_skill_directory(path: &std::path::Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn managed_skill_file_writable(path: &std::path::Path) -> std::io::Result<bool> {
    const MARKER: &[u8] = b"<!-- SYMFORGE MANAGED SKILL -->";
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            let contents = std::fs::read(path)?;
            let mut lines = contents
                .split(|byte| *byte == b'\n')
                .map(|line| line.strip_suffix(b"\r").unwrap_or(line));
            match lines.next() {
                Some(b"---") => Ok(lines
                    .skip_while(|line| *line != b"---")
                    .skip(1)
                    .find(|line| !line.is_empty())
                    == Some(MARKER)),
                first => Ok(first == Some(MARKER)),
            }
        }
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn install_workflow_skills(guidance: &std::path::Path, surface: InitSurface) -> anyhow::Result<()> {
    let Some(config_dir) = guidance.parent().filter(|_| surface == InitSurface::Code) else {
        return Ok(());
    };
    let root = config_dir.join("skills");
    if !usable_skill_directory(&root)? {
        return Ok(());
    }
    for spec in crate::protocol::skills::EMBEDDED_SPECS {
        let dir = root.join(spec.name);
        let skill = dir.join("SKILL.md");
        if !usable_skill_directory(&dir)? || !managed_skill_file_writable(&skill)? {
            continue;
        }
        std::fs::create_dir_all(&dir)?;
        init_atomic_write(&skill, spec.skill_md.as_bytes())
            .with_context(|| format!("writing {}", skill.display()))?;
        let references = dir.join("references");
        if !spec.references.is_empty() && usable_skill_directory(&references)? {
            std::fs::create_dir_all(&references)?;
            for &(name, body) in spec.references {
                let path = references.join(name);
                if managed_skill_file_writable(&path)? {
                    init_atomic_write(&path, body.as_bytes())
                        .with_context(|| format!("writing {}", path.display()))?;
                }
            }
        }
    }
    Ok(())
}

fn sanitize_double_quoted_shell_cmd(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\r' | '\n' => {}
            '"' | '$' | '`' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn render_symforge_code_skill_markdown(binary_cmd: &str) -> String {
    let safe_cmd = sanitize_double_quoted_shell_cmd(binary_cmd);
    format!(
        "---\n\
name: symforge-code\n\
description: Zero-egress Python Code Mode and structured JSON CLI queries over SymForge's repository index (`symforge code` and `symforge q`). Use to chain multi-step symbol/reference/impact queries in one turn.\n\
---\n\n\
# SymForge Code Mode (`symforge code` & `symforge q`)\n\n\
Binary: `{safe_cmd}`\n\n\
## 1. Quick Single Query (`symforge q`)\n\
Quote-free across PowerShell, `cmd.exe`, and bash using `-a` / `--arg KEY=VALUE` (parses JSON numbers/bools/arrays or falls back to string):\n\
```bash\n\
\"{safe_cmd}\" q search_symbols -a query=target_fn -a kind=fn -a limit=5\n\
\"{safe_cmd}\" q get_symbol -a path=src/lib.rs -a name=target_fn\n\
# Or raw JSON / --args-file:\n\
\"{safe_cmd}\" q search_symbols '{{\"query\":\"target_fn\",\"kind\":\"fn\"}}'\n\
```\n\n\
## 2. Multi-Step Chained Script (`symforge code run`)\n\
Chain discovery -> callers -> bodies/filtering in one turn inside a keyword-only Python 3.14-subset sandbox (pure JSON on stdout, zero disk/network egress).\n\
Bash / POSIX:\n\
```bash\n\
\"{safe_cmd}\" code run -c '\n\
hits = search_symbols(query=\"target_fn\", kind=\"fn\")\n\
refs = find_references(name=\"target_fn\", kind=\"call\")\n\
targets = [{{\"path\": r[\"path\"], \"name\": r[\"enclosing_symbol\"]}} for r in refs[:3] if r[\"enclosing_symbol\"]]\n\
{{\"defined_in\": hits[0][\"path\"], \"callers\": get_symbol(targets=targets)}}\n\
'\n\
```\n\
PowerShell (stdin here-string or script file — zero quote escaping):\n\
```powershell\n\
@'\n\
hits = search_symbols(query=\"target_fn\", kind=\"fn\")\n\
refs = find_references(name=\"target_fn\", kind=\"call\")\n\
{{\"count\": len(hits), \"refs\": len(refs)}}\n\
'@ | & \"{safe_cmd}\" code run -\n\
```\n\n\
## 3. Discover Stubs & Idioms\n\
- Compact 1-line index of all 16 read functions: `\"{safe_cmd}\" code stubs`\n\
- Full `TypedDict` return schemas for a topic: `\"{safe_cmd}\" code stubs references`\n\
- Full Monty subset rules & examples: `\"{safe_cmd}\" code idioms`\n"
    )
}

/// Entry point for `symforge init --scan [--apply --serve-url <url> [--serve-key <key>]]`.
///
/// Default (`--scan` alone) is non-destructive: it scans the known MCP harness
/// configs and reports each client's SymForge attach status (and, when a serve
/// URL is supplied, the dry-run plan). With `--apply` it backs up and writes the
/// HTTP attach entry into each config. Reuses the client-path knowledge in this
/// module via [`crate::cli::harness::HarnessRegistry`].
pub fn run_scan(
    apply: bool,
    serve_url: Option<String>,
    serve_key: Option<String>,
) -> anyhow::Result<()> {
    use crate::cli::harness::{AttachEntry, HarnessRegistry, HarnessState};
    use crate::cli::harness_apply::{self, ApplyOutcome, PlannedAction};

    let registry = HarnessRegistry::known()?;

    // The attach entry is only meaningful when a serve URL is supplied. For a
    // bare `--scan` with no URL, report installed-status only (the comparison
    // target is an empty URL, which simply distinguishes present-vs-absent).
    let entry = AttachEntry::new(serve_url.clone().unwrap_or_default(), serve_key.clone());

    if apply {
        let url = serve_url.as_deref().filter(|u| !u.is_empty());
        if url.is_none() {
            anyhow::bail!(
                "`init --scan --apply` requires `--serve-url <url>` (the running `symforge serve` attach URL)"
            );
        }

        let plan = harness_apply::plan(&registry, &entry);
        eprintln!("Applying SymForge attach entry to discovered harnesses:");
        let outcomes = harness_apply::apply(&plan);
        for outcome in &outcomes {
            match outcome {
                ApplyOutcome::Wrote {
                    id,
                    config_path,
                    backup,
                } => {
                    let where_backup = backup
                        .as_ref()
                        .map(|b| format!(" (backup: {})", b.backup.display()))
                        .unwrap_or_default();
                    eprintln!(
                        "  [written] {} -> {}{}",
                        id.display_name(),
                        config_path.display(),
                        where_backup
                    );
                }
                ApplyOutcome::Skipped { id, reason } => {
                    eprintln!("  [skipped] {} ({reason})", id.display_name());
                }
                ApplyOutcome::Failed { id, reason } => {
                    eprintln!("  [error]   {} ({reason})", id.display_name());
                }
            }
        }
        return Ok(());
    }

    // Report-only (scan / dry-run preview).
    if serve_url.is_some() {
        let plan = harness_apply::plan(&registry, &entry);
        eprintln!("Dry-run plan (no files modified). Re-run with --apply to write:");
        for change in &plan.changes {
            let action = match &change.action {
                PlannedAction::Add => "would add".to_string(),
                PlannedAction::Refresh => "would refresh".to_string(),
                PlannedAction::Skip(reason) => format!("skip ({reason})"),
                PlannedAction::Error(reason) => format!("error ({reason})"),
            };
            eprintln!(
                "  {} - {action} - {}",
                change.id.display_name(),
                change.config_path.display()
            );
        }
    } else {
        eprintln!("SymForge harness scan (report only):");
        for status in registry.scan(&entry) {
            let label = match &status.state {
                HarnessState::NotInstalled => "not installed".to_string(),
                HarnessState::Absent => "no SymForge entry".to_string(),
                HarnessState::PresentCurrent => "SymForge entry present".to_string(),
                HarnessState::PresentStale(fields) => {
                    format!("SymForge entry present ({})", fields.description())
                }
                HarnessState::Malformed(why) => format!("config does not parse: {why}"),
            };
            eprintln!(
                "  {} - {label} - {}",
                status.id.display_name(),
                status.config_path.display()
            );
        }
        eprintln!(
            "Pass --serve-url <url> [--serve-key <key>] to preview, then add --apply to write."
        );
    }

    Ok(())
}

/// Testable core for `symforge init` with injected paths.
pub fn run_init_with_context(
    client: InitClient,
    home_dir: &std::path::Path,
    working_dir: &std::path::Path,
    binary_path: &std::path::Path,
) -> anyhow::Result<()> {
    // Injected-path construction (tests + non-prod callers): use the home-relative
    // Claude Desktop config path, never the host's real APPDATA, so paths stay
    // deterministic. Production wiring uses `from_current_environment`.
    let paths = InitPaths::from_home_working_dir_and_desktop_config(
        home_dir,
        working_dir,
        claude_desktop_config_path(home_dir, None),
    );

    run_init_with_paths(client, paths, home_dir, working_dir, binary_path, false)
}

/// Test seam: run the same user-scope mode `update` re-registration uses,
/// against explicit home and working directories. The working directory is
/// never treated as a project, so no project-scope file under it is touched.
#[cfg(any(test, feature = "__test-internals"))]
pub fn run_init_user_scope_with_context(
    client: InitClient,
    home_dir: &std::path::Path,
    working_dir: &std::path::Path,
    binary_path: &std::path::Path,
) -> anyhow::Result<()> {
    let paths = InitPaths::from_home_working_dir_and_desktop_config(
        home_dir,
        working_dir,
        claude_desktop_config_path(home_dir, None),
    );

    run_init_with_paths(client, paths, home_dir, working_dir, binary_path, true)
}

/// Whether `init` should write the `this` harness for a request of `client`.
/// An explicit `--client` always wins (and may create the config directory).
/// `all` reaches only harnesses that are already installed, using the same
/// installed test as `init --scan`, so it never litters the home directory with
/// config roots for tools the user does not have. Every harness `all` passes
/// over is reported on stderr, never skipped silently.
fn targeted(
    client: InitClient,
    this: InitClient,
    name: &str,
    slug: &str,
    config_path: &std::path::Path,
    installed: bool,
) -> bool {
    if client == this {
        return true;
    }
    if client == InitClient::All && !installed {
        eprintln!(
            "{}",
            skipped_line(name, slug, config_path.parent().unwrap_or(config_path))
        );
    }
    client == InitClient::All && installed
}

/// The stderr line for a harness `all` passed over, naming the command that
/// registers it explicitly.
fn skipped_line(name: &str, slug: &str, missing_dir: &std::path::Path) -> String {
    format!(
        "skipped: {name} (no {}; run symforge init --client {slug})",
        missing_dir.display()
    )
}

const KILO_SKIPPED_LINE: &str = "skipped: Kilo Code (project-local config is written only when named; run symforge init --client kilo-code)";

/// Run one step of init. Under `--client all` a failure is reported and the
/// remaining steps still run; a client named explicitly fails directly.
fn attempt(
    client: InitClient,
    failures: &mut Vec<String>,
    label: &str,
    configure: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    match configure() {
        Err(error) if client == InitClient::All => {
            eprintln!("Error: {label} was not configured: {error:#}");
            failures.push(label.to_string());
            Ok(())
        }
        result => result,
    }
}

// V11 write classification (Feature 020 Slice 4, T064): this censused
// writer's disk writes are USER-SCOPE client registrations (Claude/Codex/
// Gemini/Cursor/... settings, config, and guidance files under the home
// directory) — outside any repository root, so permit-free by
// classification. RECORDED RESIDUAL (T038 round-1 finding, not silently
// dropped): the Kilo Code lane is the one exception — `kilo_project_config`
// and `kilo_rules_guidance` write `.kilo/kilo.jsonc` and
// `.kilocode/rules/symforge.md` under `working_dir`, i.e. INSIDE the
// repository root, permit-free, same as every write here. `init` runs
// standalone before any project index/admission exists, so routing it
// through the mutation-permit path is a real design change, not a
// mechanical fix; it is intentionally left open rather than silently
// reclassified. The remaining repository-source writing this function
// delegates to is the gitignore hygiene lane below, which IS
// source-authorized and acquires the SourceMutationPermit inside
// `gitignore_hygiene.rs`.
fn run_init_with_paths(
    client: InitClient,
    paths: InitPaths,
    home_dir: &std::path::Path,
    working_dir: &std::path::Path,
    binary_path: &std::path::Path,
    user_scope: bool,
) -> anyhow::Result<()> {
    let _announce_writes = AnnounceInitWritesGuard::set(user_scope);
    let registration_binary_path = binary_path_for_registration(binary_path, home_dir)?;
    let binary_path_str = registration_binary_path.display().to_string();
    let mut failures = Vec::new();
    if targeted(
        client,
        InitClient::Claude,
        "Claude Code",
        "claude",
        &paths.claude_settings,
        harness::harness_installed(HarnessId::ClaudeCode, &paths.claude_config)
            || paths
                .claude_settings
                .parent()
                .is_some_and(std::path::Path::is_dir),
    ) {
        attempt(client, &mut failures, "Claude Code", || {
            let mcp_sync = sync_claude_mcp_server(&paths.claude_config, &binary_path_str)?;
            eprintln!(
                "Claude MCP server {} {}",
                mcp_sync.mcp_verb(),
                paths.claude_config.display()
            );
            let surface = effective_surface(&paths.claude_config);
            install_workflow_skills(&paths.claude_memory, surface)?;

            let hooks_sync = sync_hooks_into_settings_for(
                &paths.claude_settings,
                &registration_binary_path,
                surface,
            )?;
            eprintln!(
                "Claude hooks {} {}",
                hooks_sync.hooks_verb(),
                paths.claude_settings.display()
            );

            let (guidance_path, guidance_sync) =
                write_claude_guidance(&paths.claude_memory, &paths.codex_agents, surface)?;
            eprintln!(
                "Claude guidance {} {}",
                guidance_sync.guidance_verb(),
                guidance_path.display()
            );

            if let Some(config_dir) = paths.claude_settings.parent() {
                let agents_dir = config_dir.join("agents");
                let repaired = reconcile_agent_symforge_tools(&agents_dir, false, surface)?;
                if repaired > 0 {
                    eprintln!(
                        "Claude subagents repaired ({repaired} file(s)) in {}",
                        agents_dir.display()
                    );
                }
                for warning in unexposed_agent_tool_warnings(&agents_dir, surface) {
                    eprintln!("{warning}");
                }
            }
            Ok(())
        })?;
    }

    if targeted(
        client,
        InitClient::ClaudeDesktop,
        "Claude Desktop",
        "claude-desktop",
        &paths.claude_desktop_config,
        harness::harness_installed(HarnessId::ClaudeDesktop, &paths.claude_desktop_config),
    ) {
        attempt(client, &mut failures, "Claude Desktop", || {
            let sync = sync_claude_desktop_mcp_server_with_home(
                &paths.claude_desktop_config,
                &binary_path_str,
                home_dir,
            )?;
            eprintln!(
                "Claude Desktop MCP server {} {}",
                sync.mcp_verb(),
                paths.claude_desktop_config.display()
            );
            Ok(())
        })?;
    }

    if targeted(
        client,
        InitClient::Codex,
        "Codex",
        "codex",
        &paths.codex_config,
        harness::harness_installed(HarnessId::Codex, &paths.codex_config),
    ) {
        attempt(client, &mut failures, "Codex", || {
            let mcp_sync = sync_codex_mcp_server(&paths.codex_config, &binary_path_str)?;
            eprintln!(
                "Codex MCP server {} {}",
                mcp_sync.mcp_verb(),
                paths.codex_config.display()
            );

            let surface = effective_surface(&paths.codex_config);
            install_workflow_skills(&paths.codex_agents, surface)?;
            let guidance_sync =
                sync_guidance_markdown(&paths.codex_agents, &guidance_block(surface))?;
            eprintln!(
                "Codex guidance {} {}",
                guidance_sync.guidance_verb(),
                paths.codex_agents.display()
            );
            eprintln!(
                "note: Codex gets MCP tools only. Codex CLI does ship SessionStart and pre-tool hooks, but symforge does not register them yet, so transparent enrichment remains Claude-only for now."
            );
            Ok(())
        })?;
    }

    if targeted(
        client,
        InitClient::Grok,
        "Grok",
        "grok",
        &paths.grok_config,
        harness::config_installed(&paths.grok_config),
    ) {
        attempt(client, &mut failures, "Grok", || {
            let mcp_sync = sync_grok_mcp_server(&paths.grok_config, &binary_path_str)?;
            eprintln!(
                "Grok MCP server {} {}",
                mcp_sync.mcp_verb(),
                paths.grok_config.display()
            );
            let guidance_sync = sync_guidance_markdown(
                &paths.grok_agents,
                &guidance_block(effective_surface(&paths.grok_config)),
            )?;
            eprintln!(
                "Grok guidance {} {}",
                guidance_sync.guidance_verb(),
                paths.grok_agents.display()
            );
            Ok(())
        })?;
    }
    if targeted(
        client,
        InitClient::Gemini,
        "Gemini CLI",
        "gemini",
        &paths.gemini_settings,
        harness::harness_installed(HarnessId::Gemini, &paths.gemini_settings),
    ) {
        attempt(client, &mut failures, "Gemini CLI", || {
            let mcp_sync = sync_gemini_mcp_server(&paths.gemini_settings, &binary_path_str)?;
            eprintln!(
                "Gemini MCP server {} {}",
                mcp_sync.mcp_verb(),
                paths.gemini_settings.display()
            );

            let guidance_sync = sync_guidance_markdown(
                &paths.gemini_memory,
                &guidance_block(effective_surface(&paths.gemini_settings)),
            )?;
            eprintln!(
                "Gemini guidance {} {}",
                guidance_sync.guidance_verb(),
                paths.gemini_memory.display()
            );

            if !user_scope {
                match gemini_workspace_trust_warning(
                    &paths.gemini_settings,
                    &paths.gemini_trusted_folders,
                    working_dir,
                ) {
                    Ok(Some(warning)) => eprintln!("{warning}"),
                    Ok(None) => {}
                    Err(error) => eprintln!(
                        "warning: could not evaluate Gemini folder trust from {}: {error}",
                        paths.gemini_trusted_folders.display()
                    ),
                }
            }
            Ok(())
        })?;
    }

    if targeted(
        client,
        InitClient::Antigravity,
        "Antigravity",
        "antigravity",
        &paths.antigravity_config,
        antigravity_installed(home_dir, &paths.antigravity_config),
    ) {
        attempt(client, &mut failures, "Antigravity", || {
            let mcp_sync = sync_classic_mcp_servers(&paths.antigravity_config, &binary_path_str)?;
            eprintln!(
                "Antigravity MCP server {} {}",
                mcp_sync.mcp_verb(),
                paths.antigravity_config.display()
            );
            let guidance_sync = sync_guidance_markdown(
                &paths.antigravity_agents,
                &guidance_block(effective_surface(&paths.antigravity_config)),
            )?;
            eprintln!(
                "Antigravity guidance {} {}",
                guidance_sync.guidance_verb(),
                paths.antigravity_agents.display()
            );
            Ok(())
        })?;
    }
    // Kilo config is project-local (written under the CWD), so `all` never
    // implies it: it runs only when named.
    if client == InitClient::All {
        eprintln!("{KILO_SKIPPED_LINE}");
    }
    if client == InitClient::KiloCode && !user_scope {
        let proj_sync = sync_kilo_mcp_server(&paths.kilo_project_config, &binary_path_str)?;
        eprintln!(
            "Kilo Code MCP server {} {}",
            proj_sync.mcp_verb(),
            paths.kilo_project_config.display()
        );
        let user_sync = sync_kilo_mcp_server(&paths.kilo_user_config, &binary_path_str)?;
        eprintln!(
            "Kilo Code MCP server {} {}",
            user_sync.mcp_verb(),
            paths.kilo_user_config.display()
        );

        let guidance_sync = sync_guidance_markdown(
            &paths.kilo_rules_guidance,
            &guidance_block(effective_surface(&paths.kilo_project_config)),
        )?;
        eprintln!(
            "Kilo Code guidance {} {}",
            guidance_sync.guidance_verb(),
            paths.kilo_rules_guidance.display()
        );
    } else if client == InitClient::KiloUser
        || (client == InitClient::KiloCode && user_scope)
        || (client == InitClient::All && kilo_user_installed(home_dir))
    {
        attempt(client, &mut failures, "Kilo Code", || {
            if kilo_user_installed(home_dir)
                || client == InitClient::KiloUser
                || (client == InitClient::KiloCode && user_scope)
            {
                let user_sync = sync_kilo_mcp_server(&paths.kilo_user_config, &binary_path_str)?;
                eprintln!(
                    "Kilo Code MCP server {} {}",
                    user_sync.mcp_verb(),
                    paths.kilo_user_config.display()
                );
            }
            let home_kilocode_mcp = home_dir.join(".kilocode").join("mcp.json");
            repair_if_symforge_present(&home_kilocode_mcp, json_has_symforge, |path| {
                register_classic_mcp_servers(path, &binary_path_str)
            })?;
            let home_kilocode_rules = home_dir.join(".kilocode").join("rules").join("symforge.md");
            if home_kilocode_rules.is_file() {
                let surface = if home_kilocode_mcp.is_file() {
                    effective_surface(&home_kilocode_mcp)
                } else {
                    effective_surface(&paths.kilo_user_config)
                };
                sync_guidance_markdown(&home_kilocode_rules, &guidance_block(surface))?;
            }
            Ok(())
        })?;
    }

    if targeted(
        client,
        InitClient::OpenCode,
        "OpenCode",
        "opencode",
        &paths.opencode_config,
        opencode_installed(home_dir, &paths.opencode_config),
    ) {
        attempt(client, &mut failures, "OpenCode", || {
            let mcp_sync = sync_kilo_mcp_server(&paths.opencode_config, &binary_path_str)?;
            eprintln!(
                "OpenCode MCP server {} {}",
                mcp_sync.mcp_verb(),
                paths.opencode_config.display()
            );
            let surface = effective_surface(&paths.opencode_config);
            install_workflow_skills(&paths.opencode_agents, surface)?;
            // OpenCode v2 falls back to `~/.claude/CLAUDE.md` when `~/.config/opencode/AGENTS.md`
            // is absent; creating a stub file would shadow the user's shared rules.
            let inherits_shared_rules = !paths.opencode_agents.exists()
                && (paths.claude_memory.exists() || paths.codex_agents.exists());
            if !inherits_shared_rules {
                let guidance_sync =
                    sync_guidance_markdown(&paths.opencode_agents, &guidance_block(surface))?;
                eprintln!(
                    "OpenCode guidance {} {}",
                    guidance_sync.guidance_verb(),
                    paths.opencode_agents.display()
                );
            }
            Ok(())
        })?;
    }
    if targeted(
        client,
        InitClient::Cline,
        "Cline",
        "cline",
        &paths.cline_config,
        paths.cline_config.exists() || home_dir.join(".cline").is_dir(),
    ) {
        attempt(client, &mut failures, "Cline", || {
            let sync = sync_classic_mcp_servers(&paths.cline_config, &binary_path_str)?;
            eprintln!(
                "Cline MCP server {} {}",
                sync.mcp_verb(),
                paths.cline_config.display()
            );
            Ok(())
        })?;
    }

    if client == InitClient::Roo && !user_scope {
        let sync = sync_classic_mcp_servers(&paths.roo_project_config, &binary_path_str)?;
        eprintln!(
            "Roo Code MCP server {} {}",
            sync.mcp_verb(),
            paths.roo_project_config.display()
        );
    }

    if client == InitClient::VsCode && !user_scope {
        let sync = sync_vscode_mcp_server(&paths.vscode_project_config, &binary_path_str)?;
        eprintln!(
            "VS Code MCP server {} {}",
            sync.mcp_verb(),
            paths.vscode_project_config.display()
        );
    }

    if targeted(
        client,
        InitClient::Copilot,
        "VS Code portable",
        "copilot",
        &paths.copilot_portable_config,
        paths.copilot_portable_config.exists() || home_dir.join(".copilot").is_dir(),
    ) {
        attempt(client, &mut failures, "VS Code portable", || {
            let mcp_sync =
                sync_classic_mcp_servers(&paths.copilot_portable_config, &binary_path_str)?;
            eprintln!(
                "VS Code portable MCP server {} {}",
                mcp_sync.mcp_verb(),
                paths.copilot_portable_config.display()
            );
            let guidance_sync = sync_guidance_markdown(
                &paths.copilot_instructions,
                &guidance_block(effective_surface(&paths.copilot_portable_config)),
            )?;
            eprintln!(
                "Copilot guidance {} {}",
                guidance_sync.guidance_verb(),
                paths.copilot_instructions.display()
            );
            Ok(())
        })?;
    }

    if client == InitClient::Continue && !user_scope {
        let sync = sync_classic_mcp_servers(&paths.continue_drop, &binary_path_str)?;
        eprintln!(
            "Continue MCP drop {} {}",
            sync.guidance_verb(),
            paths.continue_drop.display()
        );
    }

    if targeted(
        client,
        InitClient::Cursor,
        "Cursor",
        "cursor",
        &paths.cursor_config,
        harness::harness_installed(HarnessId::Cursor, &paths.cursor_config),
    ) {
        attempt(client, &mut failures, "Cursor", || {
            let mcp_sync = sync_cursor_mcp_server(&paths.cursor_config, &binary_path_str)?;
            eprintln!(
                "Cursor MCP server {} {}",
                mcp_sync.mcp_verb(),
                paths.cursor_config.display()
            );
            let guidance_sync = sync_cursor_rule_mdc(
                &paths.cursor_rules_mdc,
                &guidance_block(effective_surface(&paths.cursor_config)),
            )?;
            eprintln!(
                "Cursor guidance {} {}",
                guidance_sync.guidance_verb(),
                paths.cursor_rules_mdc.display()
            );
            Ok(())
        })?;
    }

    if targeted(
        client,
        InitClient::Omp,
        "Oh My Pi",
        "omp",
        &paths.omp_config,
        omp_installed(home_dir, &paths.omp_config),
    ) {
        attempt(client, &mut failures, "Oh My Pi", || {
            let mcp_sync = sync_omp_mcp_server(&paths.omp_config, &binary_path_str)?;
            eprintln!(
                "Oh My Pi MCP server {} {}",
                mcp_sync.mcp_verb(),
                paths.omp_config.display()
            );
            let surface = effective_surface(&paths.omp_config);
            install_workflow_skills(&paths.omp_agents, surface)?;
            let guidance_sync =
                sync_guidance_markdown(&paths.omp_agents, &guidance_block(surface))?;
            eprintln!(
                "Oh My Pi guidance {} {}",
                guidance_sync.guidance_verb(),
                paths.omp_agents.display()
            );
            if let Some(agent_dir) = paths.omp_config.parent() {
                repair_if_symforge_present(
                    &agent_dir.join(".mcp.json"),
                    json_has_symforge,
                    |path| register_omp_mcp_server(path, &binary_path_str),
                )?;
                let agents_dir = agent_dir.join("agents");
                let repaired = reconcile_agent_symforge_tools(&agents_dir, true, surface)?;
                if repaired > 0 {
                    eprintln!(
                        "Oh My Pi subagents repaired ({repaired} file(s)) in {}",
                        agents_dir.display()
                    );
                }
                for warning in unexposed_omp_agent_tool_warnings(&agents_dir, surface) {
                    eprintln!("{warning}");
                }
                for warning in omp_environment_warnings(home_dir, agent_dir, true) {
                    eprintln!("{warning}");
                }
            }
            sync_omp_named_profiles(home_dir, &binary_path_str);
            Ok(())
        })?;
    }

    // Project scope wins over the user file for Codex, Grok, Cursor, Gemini,
    // Claude Code (`.mcp.json`), and OMP. Repair an entry that is already
    // there. Do not create a project file: that would shadow the user server
    // for a repo that never asked for one. Kilo stays named-only; its project
    // file is the registration above. User-scope init (update's re-registration
    // child) never touches project scope, not even when cwd happens to be home.
    if !user_scope {
        attempt(client, &mut failures, "project config", || {
            repair_project_launch_pairs(client, working_dir, &binary_path_str)
        })?;

        let gitignore_hygiene = match crate::discovery::resolve_root_candidate(
            working_dir,
            crate::domain::RootCandidateSource::InitCwd,
            crate::domain::RootRequestMode::Init,
        ) {
            crate::domain::RootResolution::Bound(binding) => {
                let authority =
                    if binding.access_mode == crate::domain::SourceAccessMode::NormalProject {
                        crate::gitignore_hygiene::GitignoreHygieneAuthority::ProjectAwareInit
                    } else {
                        crate::gitignore_hygiene::GitignoreHygieneAuthority::ExplicitProtected
                    };
                crate::gitignore_hygiene::reconcile_project_gitignore(
                    &binding.canonical_root,
                    authority,
                )
            }
            crate::domain::RootResolution::Unbound { .. } => {
                crate::gitignore_hygiene::reconcile_project_gitignore(
                    working_dir,
                    crate::gitignore_hygiene::GitignoreHygieneAuthority::ExplicitProtected,
                )
            }
        };
        eprintln!("{}", gitignore_hygiene.receipt());

        paths::ensure_runtime_symforge_dir(Some(working_dir))
            .context("ensuring symforge runtime data directory")?;
    }

    // Registration writes ABSOLUTE binary paths, so the MCP clients we just wired
    // always launch this exact binary. But the user's own bare `symforge` CLI
    // invocations resolve through `$PATH` and may hit a DIFFERENT (stale) install
    // that shadows the one being registered. Warn loudly with the exact fix; the
    // detector never executes anything.
    if let Some(report) = crate::path_shadow::detect_shadow(&registration_binary_path) {
        eprintln!("{}", crate::path_shadow::format_shadow_warning(&report));
    }

    if !failures.is_empty() {
        anyhow::bail!(
            "{} not configured (see above); everything else is done",
            failures.join(", ")
        );
    }
    eprintln!("symforge init complete");

    Ok(())
}

/// Read a client config file as UTF-8 text, stripping a leading byte-order mark.
///
/// Windows tools (Notepad, PowerShell `Set-Content -Encoding UTF8`) prepend a
/// UTF-8 BOM; `serde_json` and `toml_edit` reject it with "expected value at
/// line 1 column 1", which aborts `symforge init --client all` against real
/// user configs. Stripping at the read boundary keeps every parser working;
/// the merged file is rewritten without the BOM.
pub(crate) fn read_config_text(path: &std::path::Path) -> anyhow::Result<String> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(match text.strip_prefix('\u{feff}') {
        Some(stripped) => stripped.to_owned(),
        None => text,
    })
}

/// Merge symforge hook entries into `settings_path`, creating it if necessary.
///
/// This is the testable core of `run_init`. Integration tests can pass a temp-dir path
/// instead of the real `~/.claude/settings.json`.
///
/// `binary_path` is the absolute path of the symforge binary.
pub fn merge_hooks_into_settings(
    settings_path: &std::path::Path,
    binary_path: &std::path::Path,
) -> anyhow::Result<()> {
    merge_hooks_into_settings_for(settings_path, binary_path, InitSurface::Code)
}

pub fn merge_hooks_into_settings_for(
    settings_path: &std::path::Path,
    binary_path: &std::path::Path,
    surface: InitSurface,
) -> anyhow::Result<()> {
    sync_hooks_into_settings_for(settings_path, binary_path, surface).map(|_| ())
}

fn sync_hooks_into_settings_for(
    settings_path: &std::path::Path,
    binary_path: &std::path::Path,
    surface: InitSurface,
) -> anyhow::Result<ConfigSync> {
    let original: Option<Value> = if settings_path.exists() {
        let settings_json = read_config_text(settings_path)?;
        Some(
            serde_json::from_str(&settings_json)
                .with_context(|| format!("parsing {}", settings_path.display()))?,
        )
    } else {
        None
    };
    let existed_hooks = original.as_ref().is_some_and(|v| {
        v.get("hooks")
            .and_then(Value::as_object)
            .is_some_and(|hooks| {
                hooks.values().any(|arr| {
                    arr.as_array()
                        .is_some_and(|entries| entries.iter().any(is_symforge_entry))
                })
            })
    });
    let mut settings = original.clone().unwrap_or_else(|| json!({}));
    let binary_str = binary_path.display().to_string().replace('\\', "/");
    merge_symforge_hooks_for(&mut settings, &binary_str, surface);
    write_json_if_changed(settings_path, original.as_ref(), existed_hooks, &settings)
}

// ---------------------------------------------------------------------------
// Tool name constants
// ---------------------------------------------------------------------------

pub(crate) const SYMFORGE_TOOL_NAMES: &[&str] = &[
    "mcp__symforge__health",
    "mcp__symforge__health_compact",
    "mcp__symforge__checkpoint_now",
    "mcp__symforge__index_folder",
    "mcp__symforge__validate_file_syntax",
    "mcp__symforge__get_file_content",
    "mcp__symforge__get_symbol",
    "mcp__symforge__get_repo_map",
    "mcp__symforge__get_file_context",
    "mcp__symforge__get_symbol_context",
    "mcp__symforge__search_symbols",
    "mcp__symforge__search_text",
    "mcp__symforge__search_knowledge",
    "mcp__symforge__review_knowledge",
    "mcp__symforge__curate_knowledge",
    "mcp__symforge__search_files",
    "mcp__symforge__find_references",
    "mcp__symforge__find_dependents",
    "mcp__symforge__inspect_match",
    "mcp__symforge__analyze_file_impact",
    "mcp__symforge__what_changed",
    "mcp__symforge__diff_symbols",
    "mcp__symforge__detect_impact",
    "mcp__symforge__explore",
    "mcp__symforge__replace_symbol_body",
    "mcp__symforge__edit_within_symbol",
    "mcp__symforge__insert_symbol",
    "mcp__symforge__delete_symbol",
    "mcp__symforge__batch_edit",
    "mcp__symforge__batch_insert",
    "mcp__symforge__batch_rename",
    "mcp__symforge__ask",
    "mcp__symforge__conventions",
    "mcp__symforge__edit_plan",
    "mcp__symforge__context_inventory",
    "mcp__symforge__investigation_suggest",
    "mcp__symforge__symforge_retrieve",
    "mcp__symforge__status",
    "mcp__symforge__symforge",
    "mcp__symforge__symforge_edit",
    "mcp__symforge__secret_remediate",
    "mcp__symforge__secret_findings",
    "mcp__symforge__code_search",
    "mcp__symforge__code_execute",
];

const CLAUDE_ALWAYS_ALLOW: &[&str] = &[
    "health",
    "health_compact",
    "checkpoint_now",
    "get_repo_map",
    "explore",
    "validate_file_syntax",
    "get_file_content",
    "get_file_context",
    "get_symbol",
    "get_symbol_context",
    "search_symbols",
    "search_text",
    "search_knowledge",
    "review_knowledge",
    "curate_knowledge",
    "search_files",
    "find_references",
    "find_dependents",
    "inspect_match",
    "what_changed",
    "analyze_file_impact",
    "diff_symbols",
    "detect_impact",
    "index_folder",
    "replace_symbol_body",
    "edit_within_symbol",
    "insert_symbol",
    "delete_symbol",
    "batch_edit",
    "batch_rename",
    "batch_insert",
    "secret_remediate",
    "secret_findings",
    "ask",
    "conventions",
    "edit_plan",
    "context_inventory",
    "investigation_suggest",
    "symforge_retrieve",
    "status",
    "symforge",
    "symforge_edit",
    "code_search",
    "code_execute",
];

fn merge_allowed_tools(settings: &mut Value) {
    if !settings["allowedTools"].is_array() {
        settings["allowedTools"] = json!([]);
    }
    let allowed = settings["allowedTools"].as_array_mut().expect("is array");
    for tool_name in SYMFORGE_TOOL_NAMES {
        let val = Value::String(tool_name.to_string());
        if !allowed.contains(&val) {
            allowed.push(val);
        }
    }
}

// ---------------------------------------------------------------------------
// Core merge logic (pub for unit testing)
// ---------------------------------------------------------------------------

/// Merge symforge hook entries into an existing `settings` Value in-place.
///
/// `binary_path` is the absolute path of the symforge binary (already
/// normalised to forward-slash on Windows).
pub fn merge_symforge_hooks(settings: &mut Value, binary_path: &str) {
    merge_symforge_hooks_for(settings, binary_path, InitSurface::Code);
}

pub fn merge_symforge_hooks_for(settings: &mut Value, binary_path: &str, _surface: InitSurface) {
    // Ensure `hooks` key is an object.
    if !settings["hooks"].is_object() {
        settings["hooks"] = json!({});
    }

    // Build fresh symforge entries.
    let post_tool_use_entries = build_post_tool_use_entries(binary_path);
    let session_start_entries = build_session_start_entries(binary_path);
    let user_prompt_submit_entries = build_user_prompt_submit_entries(binary_path);

    {
        let hooks = settings["hooks"]
            .as_object_mut()
            .expect("hooks is an object");
        merge_event_entries(hooks, "PostToolUse", post_tool_use_entries);
        remove_symforge_entries(hooks, "PreToolUse");
        merge_event_entries(hooks, "SessionStart", session_start_entries);
        merge_event_entries(hooks, "UserPromptSubmit", user_prompt_submit_entries);
    }

    merge_allowed_tools(settings);
}

// ---------------------------------------------------------------------------
// Entry builders
// ---------------------------------------------------------------------------

/// Unicode alphanumeric paths (plus `/ . _ - :`) keep the legacy shell
/// command string. Paths containing whitespace, shell metacharacters, or other
/// punctuation use Claude's direct hook `command` + `args` form instead of
/// shell quoting.
fn hook_binary_path_is_plain(binary_path: &str) -> bool {
    binary_path
        .chars()
        .all(|ch| ch.is_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | ':'))
}

fn build_post_tool_use_entries(binary_path: &str) -> Vec<Value> {
    let hook = if hook_binary_path_is_plain(binary_path) {
        json!({
            "type": "command",
            "command": format!("{binary_path} hook --background"),
            "timeout": 10,
            "async": true
        })
    } else {
        json!({
            "type": "command",
            "command": binary_path,
            "args": ["hook", "--background"],
            "timeout": 10,
            "async": true
        })
    };
    vec![json!({
        "matcher": "Read|Edit|Write|Grep",
        "hooks": [hook]
    })]
}

fn build_session_start_entries(binary_path: &str) -> Vec<Value> {
    let hook = if hook_binary_path_is_plain(binary_path) {
        json!({
            "type": "command",
            "command": format!("{binary_path} hook session-start"),
            "timeout": 5
        })
    } else {
        json!({
            "type": "command",
            "command": binary_path,
            "args": ["hook", "session-start"],
            "timeout": 5
        })
    };
    vec![json!({
        "matcher": "startup|resume",
        "hooks": [hook]
    })]
}

fn build_user_prompt_submit_entries(binary_path: &str) -> Vec<Value> {
    let hook = if hook_binary_path_is_plain(binary_path) {
        json!({
            "type": "command",
            "command": format!("{binary_path} hook prompt-submit"),
            "timeout": 5
        })
    } else {
        json!({
            "type": "command",
            "command": binary_path,
            "args": ["hook", "prompt-submit"],
            "timeout": 5
        })
    };
    vec![json!({
        "hooks": [hook]
    })]
}

// ---------------------------------------------------------------------------
// Merge helpers
// ---------------------------------------------------------------------------

fn is_symforge_hook(hook: &Value) -> bool {
    let Some(command) = hook["command"].as_str() else {
        return false;
    };
    if !command.contains("symforge") {
        return false;
    }
    command.contains(" hook")
        || hook["args"]
            .as_array()
            .is_some_and(|args| args.first().and_then(Value::as_str) == Some("hook"))
}

/// Returns `true` if a hook entry array contains a symforge hook command.
fn is_symforge_entry(entry: &Value) -> bool {
    entry["hooks"]
        .as_array()
        .is_some_and(|hooks| hooks.iter().any(is_symforge_hook))
}

/// Merge `new_entries` into the `event_key` array of the hooks object.
///
/// Existing symforge hooks are removed from their entries (an entry left with
/// no hooks is dropped) before appending the fresh entries, which achieves
/// idempotency without losing a user hook that shared an entry.
fn merge_event_entries(
    hooks: &mut serde_json::Map<String, Value>,
    event_key: &str,
    mut new_entries: Vec<Value>,
) {
    let existing: Vec<Value> = hooks
        .get(event_key)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let raised = existing
        .iter()
        .filter_map(|entry| entry["hooks"].as_array())
        .flatten()
        .filter(|hook| is_symforge_hook(hook))
        .filter_map(|hook| hook["timeout"].as_u64())
        .max();
    let mut retained = without_symforge_hooks(existing);
    if let Some(raised) = raised {
        for hook in new_entries
            .iter_mut()
            .filter_map(|entry| entry["hooks"].as_array_mut())
            .flatten()
        {
            if hook["timeout"]
                .as_u64()
                .is_some_and(|default| raised > default)
            {
                hook["timeout"] = raised.into();
            }
        }
    }

    retained.extend(new_entries);
    hooks.insert(event_key.to_string(), Value::Array(retained));
}

fn remove_symforge_entries(hooks: &mut serde_json::Map<String, Value>, event_key: &str) {
    let Some(entries) = hooks.get_mut(event_key).and_then(Value::as_array_mut) else {
        return;
    };
    let before = entries.len();
    *entries = without_symforge_hooks(std::mem::take(entries));
    if entries.is_empty() && before > 0 {
        hooks.remove(event_key);
    }
}

fn without_symforge_hooks(entries: Vec<Value>) -> Vec<Value> {
    entries
        .into_iter()
        .filter_map(|mut entry| {
            if !is_symforge_entry(&entry) {
                return Some(entry);
            }
            let hooks = entry["hooks"].as_array_mut()?;
            hooks.retain(|hook| !is_symforge_hook(hook));
            (!hooks.is_empty()).then_some(entry)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Shared JSON MCP-entry merge helpers (G-036 init/update coherence)
// ---------------------------------------------------------------------------
//
// Every JSON harness (Claude Code, Claude Desktop, Cursor, Gemini, Kilo, OMP) writes
// its `mcpServers.symforge` entry through these. Invariant: re-registration
// (e.g. `symforge update` -> `symforge init --client all`) REFRESHES the managed
// launcher path but never clobbers a user-set env value, allowlist entry, or
// unknown field. The 8.10.1 update wiped `SYMFORGE_SURFACE=full`; merging into
// the existing object in place instead of replacing it kills that defect class.

/// Get (or create) `config[key].symforge` as a mutable object.
fn json_server_entry_mut<'a>(
    config: &'a mut Value,
    key: &str,
) -> &'a mut serde_json::Map<String, Value> {
    if !config[key].is_object() {
        config[key] = json!({});
    }
    let servers = config[key]
        .as_object_mut()
        .expect("server map is an object");
    let slot = servers.entry("symforge").or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    slot.as_object_mut().expect("symforge entry is an object")
}

/// Get (or create) the `mcpServers.symforge` entry as a mutable object so
/// callers merge INTO the existing entry rather than replacing it wholesale.
fn symforge_json_entry_mut(config: &mut Value) -> &mut serde_json::Map<String, Value> {
    json_server_entry_mut(config, "mcpServers")
}

/// Launch-argument ownership for a native stdio MCP server.
///
/// `command` and `args` are one pair. The stdio server is `symforge` with no
/// subcommand (`Cli.command == None`), so the only supported arg list today is
/// empty — that fact comes from `Cli::try_parse_from`, not from a handwritten
/// allow-list. On every native registration the initializer:
///
/// - drops args that are only a wrapper's executable path (a path separator,
///   an executable suffix, or the native binary's own path or file name);
/// - keeps whatever remains when that list still parses as a no-subcommand
///   launch;
/// - refuses to write when anything else remains (`serve`, unknown flags,
///   non-path words), so an intentional non-stdio invocation is neither
///   deleted nor left as a broken pair.
///
/// An entry that already has a remote URL (`url`, `httpUrl`, `serverUrl`) or
/// a remote `type` (`http`, `sse`, `ws`, `streamable-http`, `streamableHttp`,
/// `remote`) is not a stdio launch. Callers leave its `command` and `args`
/// alone; stdio init does not add a command to an HTTP server.
fn stdio_launch_args_are_supported(args: &[String]) -> bool {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(std::ffi::OsString::from("symforge"));
    argv.extend(args.iter().map(std::ffi::OsString::from));
    super::Cli::try_parse_from(argv).is_ok_and(|cli| cli.command.is_none())
}

fn launch_file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn names_the_native_binary(arg: &str, native_command: &str) -> bool {
    let arg_native = native_command_path(arg);
    let command_native = native_command_path(native_command);
    if arg_native == command_native {
        return true;
    }
    let arg_name = launch_file_name(&arg_native);
    let command_name = launch_file_name(&command_native);
    if matches!(
        arg_name.to_ascii_lowercase().as_str(),
        "symforge" | "symforge.exe" | "symforge.cmd" | "symforge.js"
    ) {
        return true;
    }
    if cfg!(windows) {
        arg_name.eq_ignore_ascii_case(command_name)
    } else {
        arg_name == command_name
    }
}
fn looks_like_executable_path(arg: &str) -> bool {
    if arg.contains('/') || arg.contains('\\') {
        return true;
    }
    let lower = arg.to_ascii_lowercase();
    [".exe", ".cmd", ".bat", ".com", ".ps1"]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

/// True when `arg` belongs to a wrapper launch (the executable path the wrapper
/// forwarded) rather than to the native stdio server.
fn is_stale_wrapper_arg(arg: &str, native_command: &str) -> bool {
    if arg.starts_with('-') {
        return false;
    }
    names_the_native_binary(arg, native_command) || looks_like_executable_path(arg)
}

fn reconcile_native_stdio_args(
    existing: &[String],
    native_command: &str,
) -> anyhow::Result<Vec<String>> {
    let kept: Vec<String> = existing
        .iter()
        .filter(|arg| !is_stale_wrapper_arg(arg, native_command))
        .cloned()
        .collect();
    if stdio_launch_args_are_supported(&kept) {
        return Ok(kept);
    }
    let command = native_command_path(native_command);
    anyhow::bail!(
        "refusing to rewrite the SymForge MCP launch pair for `{command}`: args {existing:?} are not a coherent stdio launch. Wrapper executable paths are removed automatically; remaining args {kept:?} are not accepted by `symforge` with no subcommand. Remove them, or leave an HTTP server on `url` without `command`."
    )
}

fn json_launch_is_remote(entry: &serde_json::Map<String, Value>) -> bool {
    // Remote type names are the ones the harness docs actually use. A local
    // stdio entry (`stdio`, `local`, or no type) is not remote.
    matches!(
        entry.get("type").and_then(Value::as_str),
        Some("http")
            | Some("sse")
            | Some("ws")
            | Some("streamable-http")
            | Some("streamableHttp")
            | Some("remote")
    ) || entry.get("url").and_then(Value::as_str).is_some()
        || entry.get("httpUrl").and_then(Value::as_str).is_some()
        || entry.get("serverUrl").and_then(Value::as_str).is_some()
}

fn is_package_runner(executable: &str) -> bool {
    matches!(
        launch_file_name(executable).to_ascii_lowercase().as_str(),
        "npx"
            | "npx.cmd"
            | "npm"
            | "npm.cmd"
            | "pnpm"
            | "pnpm.cmd"
            | "bunx"
            | "bunx.exe"
            | "node"
            | "node.exe"
            | "cmd"
            | "cmd.exe"
    )
}

fn args_contain_symforge_subcommand(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "serve"
                | "daemon"
                | "admin"
                | "setup"
                | "update"
                | "trust"
                | "analytics"
                | "code"
                | "q"
                | "query"
                | "hook"
                | "init"
        )
    })
}

fn json_arg_strings(entry: &serde_json::Map<String, Value>) -> anyhow::Result<Vec<String>> {
    match entry.get("args") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => {
            let mut args = Vec::with_capacity(values.len());
            for value in values {
                let Some(text) = value.as_str() else {
                    anyhow::bail!("SymForge MCP `args` must be an array of strings");
                };
                args.push(text.to_string());
            }
            Ok(args)
        }
        Some(_) => anyhow::bail!("SymForge MCP `args` must be an array of strings"),
    }
}

fn refresh_json_stdio_launch_with_command(
    entry: &mut serde_json::Map<String, Value>,
    command_path: &str,
    native_binary: &str,
) -> anyhow::Result<()> {
    if json_launch_is_remote(entry) {
        return Ok(());
    }
    let existing_cmd = entry
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let existing = json_arg_strings(entry)?;
    let args = if is_package_runner(existing_cmd) && !args_contain_symforge_subcommand(&existing) {
        Vec::new()
    } else {
        reconcile_native_stdio_args(&existing, native_binary)?
    };
    entry.insert(
        "command".to_string(),
        Value::String(command_path.to_string()),
    );
    entry.insert(
        "args".to_string(),
        Value::Array(args.into_iter().map(Value::String).collect()),
    );
    Ok(())
}

fn refresh_json_stdio_launch(
    entry: &mut serde_json::Map<String, Value>,
    binary_path: &str,
) -> anyhow::Result<()> {
    let command = native_command_path(binary_path);
    refresh_json_stdio_launch_with_command(entry, &command, &command)
}

fn toml_launch_is_remote(server: &dyn toml_edit::TableLike) -> bool {
    server.get("url").and_then(Item::as_str).is_some()
}

fn toml_arg_strings(item: Option<&Item>) -> anyhow::Result<Vec<String>> {
    let Some(item) = item else {
        return Ok(Vec::new());
    };
    let Some(array) = item.as_array() else {
        anyhow::bail!("SymForge MCP `args` must be an array of strings");
    };
    let mut args = Vec::with_capacity(array.len());
    for value in array {
        let Some(text) = value.as_str() else {
            anyhow::bail!("SymForge MCP `args` must be an array of strings");
        };
        args.push(text.to_string());
    }
    Ok(args)
}

fn refresh_toml_stdio_launch(
    server: &mut dyn toml_edit::TableLike,
    binary_path: &str,
) -> anyhow::Result<()> {
    if toml_launch_is_remote(server) {
        return Ok(());
    }
    let existing_cmd = server
        .get("command")
        .and_then(Item::as_str)
        .unwrap_or_default();
    let existing = toml_arg_strings(server.get("args"))?;
    let command = native_command_path(binary_path);
    let args = if is_package_runner(existing_cmd) && !args_contain_symforge_subcommand(&existing) {
        Vec::new()
    } else {
        reconcile_native_stdio_args(&existing, &command)?
    };
    if server.get("command").and_then(Item::as_str) != Some(command.as_str()) {
        set_toml_item_preserving_decor(server, "command", value(command));
    }
    let existing_matches = server
        .get("args")
        .and_then(Item::as_array)
        .is_some_and(|arr| {
            arr.len() == args.len()
                && arr
                    .iter()
                    .zip(&args)
                    .all(|(item, want)| item.as_str() == Some(want.as_str()))
        });
    if !existing_matches {
        let mut array = Array::new();
        for arg in &args {
            array.push(arg.as_str());
        }
        set_toml_item_preserving_decor(server, "args", value(array));
    }
    Ok(())
}

fn toml_has_symforge(text: &str) -> bool {
    text.parse::<DocumentMut>().ok().is_some_and(|doc| {
        doc.get("mcp_servers")
            .and_then(Item::as_table_like)
            .is_some_and(|table| table.get("symforge").is_some())
    })
}

/// What a client config holds for SymForge, by the rule the writers use to
/// decide whether there is a launch command to repoint (`*_launch_is_remote`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Absent,
    Stdio,
    Remote,
}

pub(crate) fn toml_symforge_entry(text: &str) -> EntryKind {
    let Ok(doc) = text.parse::<DocumentMut>() else {
        return EntryKind::Absent;
    };
    let Some(entry) = doc
        .get("mcp_servers")
        .and_then(Item::as_table_like)
        .and_then(|table| table.get("symforge"))
    else {
        return EntryKind::Absent;
    };
    match entry.as_table_like() {
        Some(server) if toml_launch_is_remote(server) => EntryKind::Remote,
        _ => EntryKind::Stdio,
    }
}

pub(crate) fn json_symforge_entry(text: &str) -> EntryKind {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return EntryKind::Absent;
    };
    match value
        .get("mcpServers")
        .and_then(|servers| servers.get("symforge"))
    {
        None => EntryKind::Absent,
        Some(entry) if entry.as_object().is_some_and(json_launch_is_remote) => EntryKind::Remote,
        Some(_) => EntryKind::Stdio,
    }
}

fn json_has_symforge(text: &str) -> bool {
    serde_json::from_str::<Value>(text)
        .ok()
        .is_some_and(|value| {
            value
                .get("mcpServers")
                .and_then(|servers| servers.get("symforge"))
                .is_some()
        })
}

/// Inspect a Kilo Code / OpenCode JSON document whose server map lives under
/// top-level `mcp` (with fallback to legacy `mcpServers`).
pub(crate) fn mcp_map_symforge_entry(text: &str) -> EntryKind {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return EntryKind::Absent;
    };
    let entry = value
        .get("mcp")
        .and_then(|servers| servers.get("symforge"))
        .or_else(|| {
            value
                .get("mcpServers")
                .and_then(|servers| servers.get("symforge"))
        });
    match entry {
        None => EntryKind::Absent,
        Some(entry) if entry.as_object().is_some_and(json_launch_is_remote) => EntryKind::Remote,
        Some(_) => EntryKind::Stdio,
    }
}

fn mcp_map_has_symforge(text: &str) -> bool {
    mcp_map_symforge_entry(text) != EntryKind::Absent
}

/// Re-register a project-scoped file only when it already has a SymForge entry.
/// Creating a missing project file would shadow the user-level server.
fn repair_if_symforge_present(
    path: &std::path::Path,
    present: fn(&str) -> bool,
    register: impl FnOnce(&std::path::Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let Ok(text) = read_config_text(path) else {
        return Ok(());
    };
    if present(&text) {
        register(path)?;
    }
    Ok(())
}

fn repair_project_launch_pairs(
    client: InitClient,
    working_dir: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    let selected = |this: InitClient| client == this || client == InitClient::All;
    if selected(InitClient::Claude) {
        repair_if_symforge_present(&working_dir.join(".mcp.json"), json_has_symforge, |path| {
            register_mcp_server(path, binary_path)
        })?;
    }
    if selected(InitClient::Codex) {
        repair_if_symforge_present(
            &working_dir.join(".codex").join("config.toml"),
            toml_has_symforge,
            |path| register_codex_mcp_server(path, binary_path),
        )?;
    }
    if selected(InitClient::Grok) {
        repair_if_symforge_present(
            &working_dir.join(".grok").join("config.toml"),
            toml_has_symforge,
            |path| register_grok_mcp_server(path, binary_path),
        )?;
    }
    if selected(InitClient::Gemini) {
        repair_if_symforge_present(
            &working_dir.join(".gemini").join("settings.json"),
            json_has_symforge,
            |path| register_gemini_mcp_server(path, binary_path),
        )?;
    }
    if selected(InitClient::Cursor) {
        repair_if_symforge_present(
            &working_dir.join(".cursor").join("mcp.json"),
            json_has_symforge,
            |path| register_cursor_mcp_server(path, binary_path),
        )?;
    }
    if selected(InitClient::Omp) {
        repair_if_symforge_present(
            &working_dir.join(".omp").join("mcp.json"),
            json_has_symforge,
            |path| register_omp_mcp_server(path, binary_path),
        )?;
        repair_if_symforge_present(
            &working_dir.join(".omp").join(".mcp.json"),
            json_has_symforge,
            |path| register_omp_mcp_server(path, binary_path),
        )?;
    }
    if selected(InitClient::KiloCode) {
        repair_if_symforge_present(
            &kilo_project_config_path(working_dir),
            mcp_map_has_symforge,
            |path| register_kilo_mcp_server(path, binary_path),
        )?;
        // Legacy `.kilocode/mcp.json` is still the HTTP-attach registry path.
        // Repair its launch pair in place. Do not convert it to `mcp` and do
        // not create it: residual `mcpServers` acceptance is UNVERIFIED.
        repair_if_symforge_present(
            &working_dir.join(".kilocode").join("mcp.json"),
            json_has_symforge,
            |path| register_classic_mcp_servers(path, binary_path),
        )?;
    }
    if selected(InitClient::OpenCode) {
        repair_if_symforge_present(
            &opencode_project_config_path(working_dir),
            mcp_map_has_symforge,
            |path| register_kilo_mcp_server(path, binary_path),
        )?;
    }
    if selected(InitClient::Roo) {
        repair_if_symforge_present(
            &working_dir.join(".roo").join("mcp.json"),
            json_has_symforge,
            |path| register_classic_mcp_servers(path, binary_path),
        )?;
    }
    if selected(InitClient::VsCode) {
        repair_if_symforge_present(
            &working_dir.join(".vscode").join("mcp.json"),
            json_has_symforge,
            |path| register_vscode_mcp_server(path, binary_path),
        )?;
    }
    if selected(InitClient::Continue) {
        repair_if_symforge_present(
            &working_dir
                .join(".continue")
                .join("mcpServers")
                .join("symforge.json"),
            json_has_symforge,
            |path| register_classic_mcp_servers(path, binary_path),
        )?;
    }
    Ok(())
}

/// Read and parse an optional JSON config file, returning `(original_value, symforge_entry_existed)`.
fn load_json_config_with_entry(
    path: &std::path::Path,
    server_map_key: &str,
) -> anyhow::Result<(Option<Value>, bool)> {
    if !path.exists() {
        return Ok((None, false));
    }
    let text = read_config_text(path)?;
    // Not treated as `{}`: the harness may be half way through saving it.
    if text.trim().is_empty() {
        anyhow::bail!(
            "{} is empty; if it stays empty, delete it and run `symforge init` again",
            path.display()
        );
    }
    let val: Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    if !val.is_object() {
        anyhow::bail!("expected a JSON object at top level in {}", path.display());
    }
    let existed = val
        .get(server_map_key)
        .and_then(|m| m.get("symforge"))
        .is_some()
        || (server_map_key == "mcp"
            && val
                .get("mcpServers")
                .and_then(|m| m.get("symforge"))
                .is_some());
    Ok((Some(val), existed))
}

/// Write `updated` to `path` ONLY when it semantically differs from `original`.
/// When `original == Some(updated)`, the file on disk is left untouched byte-for-byte
/// (preserving user indentation, key ordering, trailing newline, and mtime).
fn write_json_if_changed(
    path: &std::path::Path,
    original: Option<&Value>,
    existed_entry: bool,
    updated: &Value,
) -> anyhow::Result<ConfigSync> {
    if let Some(orig) = original
        && orig == updated
    {
        return Ok(ConfigSync::Unchanged);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let pretty = serde_json::to_string_pretty(updated)?;
    init_atomic_write(path, pretty.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(if existed_entry {
        ConfigSync::Corrected
    } else {
        ConfigSync::Created
    })
}

/// Insert each `(key, value)` into `entry[field]`:
/// - For `SYMFORGE_SURFACE`: an explicit `--surface` pick overwrites; an existing valid
///   surface (`code` / `full` / `compact`) is preserved (normalized to lowercase);
///   a missing, non-string, or unrecognized surface value is corrected to `val` (`"code"`).
/// - For other keys: missing or non-string values are initialized to `val`.
fn insert_string_map_defaults(
    entry: &mut serde_json::Map<String, Value>,
    field: &str,
    defaults: &[(&str, &str)],
) {
    if defaults.is_empty() {
        return;
    }
    if !entry.get(field).map(Value::is_object).unwrap_or(false) {
        entry.insert(field.to_string(), json!({}));
    }
    let map = entry
        .get_mut(field)
        .and_then(Value::as_object_mut)
        .expect("string map is an object");
    let pick = surface_pick();
    for (key, val) in defaults {
        if *key == SURFACE_ENV {
            let resolved = match pick {
                Some(surface) => surface.as_str(),
                None => map
                    .get(*key)
                    .and_then(Value::as_str)
                    .and_then(InitSurface::from_env_value)
                    .map(InitSurface::as_str)
                    .unwrap_or(*val),
            };
            if map.get(*key).and_then(Value::as_str) != Some(resolved) {
                map.insert((*key).to_string(), Value::String(resolved.to_string()));
            }
        } else {
            let valid_existing = map
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !valid_existing {
                map.insert((*key).to_string(), Value::String((*val).to_string()));
            }
        }
    }
}

/// Insert and validate env defaults in `entry["env"]`.
fn insert_env_defaults(entry: &mut serde_json::Map<String, Value>, defaults: &[(&str, &str)]) {
    insert_string_map_defaults(entry, "env", defaults);
}

/// Union `names` into the entry's `key` array (e.g. `alwaysAllow`), preserving
/// order and every user-added entry — names already present are not duplicated.
fn union_allow_names(entry: &mut serde_json::Map<String, Value>, key: &str, names: &[&str]) {
    if !entry.get(key).map(Value::is_array).unwrap_or(false) {
        entry.insert(key.to_string(), json!([]));
    }
    let arr = entry
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .expect("allow list is an array");
    for name in names {
        let val = Value::String((*name).to_string());
        if !arr.contains(&val) {
            arr.push(val);
        }
    }
}

/// Register symforge as an MCP server in `~/.claude.json` using the absolute binary path.
///
/// Checks whether a proper configuration already exists first; if so, leaves the file untouched.
pub fn register_mcp_server(
    claude_json_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    sync_claude_mcp_server(claude_json_path, binary_path).map(|_| ())
}

fn sync_claude_mcp_server(
    claude_json_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<ConfigSync> {
    let (original, existed) = load_json_config_with_entry(claude_json_path, "mcpServers")?;
    let mut config = original.clone().unwrap_or_else(|| json!({}));

    let entry = symforge_json_entry_mut(&mut config);
    refresh_json_stdio_launch(entry, binary_path)?;
    if !entry.get("disabled").is_some_and(Value::is_boolean) {
        entry.insert("disabled".to_string(), Value::Bool(false));
    }
    insert_env_defaults(entry, &[("SYMFORGE_SURFACE", "code")]);
    union_allow_names(entry, "alwaysAllow", CLAUDE_ALWAYS_ALLOW);

    write_json_if_changed(claude_json_path, original.as_ref(), existed, &config)
}

/// Register symforge as an MCP server in Claude Desktop's `claude_desktop_config.json`.
///
/// The entry is GLOBAL: the desktop app passes it to every Code session, and an
/// env root outranks the session's own folder. So it carries no workspace, and a
/// root pinned by an earlier init is removed, see
/// [`remove_legacy_desktop_workspace_pin`].
pub fn register_claude_desktop_mcp_server(
    desktop_config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    let home = resolve_user_home_dir()?;
    register_claude_desktop_mcp_server_with_home(desktop_config_path, binary_path, &home)
}

fn register_claude_desktop_mcp_server_with_home(
    desktop_config_path: &std::path::Path,
    binary_path: &str,
    home_dir: &std::path::Path,
) -> anyhow::Result<()> {
    sync_claude_desktop_mcp_server_with_home(desktop_config_path, binary_path, home_dir).map(|_| ())
}

fn sync_claude_desktop_mcp_server_with_home(
    desktop_config_path: &std::path::Path,
    binary_path: &str,
    home_dir: &std::path::Path,
) -> anyhow::Result<ConfigSync> {
    let (original, existed) = load_json_config_with_entry(desktop_config_path, "mcpServers")?;
    let mut config = original.clone().unwrap_or_else(|| json!({}));

    let desktop_binary_path =
        desktop_binary_for_registration(std::path::Path::new(binary_path), home_dir)?;
    let desktop_binary_path_str = desktop_binary_path.display().to_string();

    let entry = symforge_json_entry_mut(&mut config);
    let mut removed_root = None;
    let mut kept_root = None;
    let mut wrapper_path = None;
    if !json_launch_is_remote(entry) {
        removed_root = remove_legacy_desktop_workspace_pin(entry);
        kept_root = entry
            .get("env")
            .and_then(|env| env.get(crate::discovery::WORKSPACE_ROOT_ENV))
            .and_then(Value::as_str)
            .filter(|root| !root.trim().is_empty())
            .map(str::to_string);
        let stdio_command = if cfg!(windows) {
            let path = desktop_config_path
                .parent()
                .context("cannot determine Claude Desktop config directory")?
                .join("symforge-desktop.cmd");
            let command = native_command_path(&path.display().to_string());
            wrapper_path = Some(path);
            command
        } else {
            native_command_path(&desktop_binary_path_str)
        };
        refresh_json_stdio_launch_with_command(
            entry,
            &stdio_command,
            &native_command_path(&desktop_binary_path_str),
        )?;
    }
    insert_env_defaults(entry, &[("SYMFORGE_SURFACE", "code")]);

    // The wrapper goes first so the config never names a missing one. It is put
    // back if the config cannot be saved: it is what identifies a plain pin.
    let mut wrapper_changed = false;
    let mut old_wrapper = None;
    if let Some(path) = &wrapper_path {
        old_wrapper = std::fs::read(path).ok();
        wrapper_changed = create_desktop_wrapper_windows(&desktop_binary_path_str, path)?;
    }
    let mut sync =
        match write_json_if_changed(desktop_config_path, original.as_ref(), existed, &config) {
            Ok(sync) => sync,
            Err(error) => {
                if let (Some(path), Some(bytes)) = (&wrapper_path, old_wrapper)
                    && let Err(restore) = init_atomic_write(path, &bytes)
                {
                    return Err(error.context(format!("restoring {}: {restore}", path.display())));
                }
                return Err(error);
            }
        };
    if wrapper_changed && sync == ConfigSync::Unchanged {
        sync = ConfigSync::Corrected;
    }
    if let Some(root) = removed_root {
        eprintln!(
            "Claude Desktop: removed the fixed project folder {root}, so Code sessions use their \
             own folder. To set it again, add SYMFORGE_WORKSPACE_ROOT to that config."
        );
    } else if let Some(root) = kept_root {
        eprintln!(
            "Claude Desktop: kept the fixed project folder {root}. Code sessions can open on it \
             instead of their own folder. To stop that, remove SYMFORGE_WORKSPACE_ROOT from that \
             config."
        );
    }
    Ok(sync)
}

fn binary_path_for_registration(
    binary_path: &std::path::Path,
    _home_dir: &std::path::Path,
) -> anyhow::Result<PathBuf> {
    // `symforge-smoke-*` checkouts are disposable worktrees. Registering one
    // writes that path into Cursor's global mcp.json, which Grok Bot also
    // reads, and the entry dies when the tree is deleted.
    if binary_path
        .display()
        .to_string()
        .contains("symforge-smoke-")
    {
        anyhow::bail!(
            "refusing to register MCP harnesses with disposable smoke-tree binary {}; \
             run `npm install -g symforge` and then `symforge init` from that install",
            binary_path.display()
        );
    }
    if !path_is_inside(&std::env::temp_dir(), binary_path) {
        return Ok(binary_path.to_path_buf());
    }

    anyhow::bail!(
        "refusing to register MCP harnesses with temporary SymForge binary {}; \
         run `npm install -g symforge` first, then run `symforge init --client all` from the global install",
        binary_path.display()
    )
}

fn desktop_binary_for_registration(
    binary_path: &std::path::Path,
    home_dir: &std::path::Path,
) -> anyhow::Result<PathBuf> {
    binary_path_for_registration(binary_path, home_dir)
}

fn path_is_inside(parent: &std::path::Path, child: &std::path::Path) -> bool {
    let parent = comparable_path(parent);
    let child = comparable_path(child);
    let parent = parent.trim_end_matches(['\\', '/']);

    child == parent || child.starts_with(&format!("{parent}\\"))
}

fn comparable_path(path: &std::path::Path) -> String {
    let absolute = std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(path)
        }
    });
    let normalized = absolute.to_string_lossy().replace('/', "\\");
    if cfg!(windows) {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

/// Create the `.cmd` wrapper at `wrapper_path` (in the Claude Desktop config dir)
/// that sets CWD before launching the symforge binary by ABSOLUTE path.
///
/// The wrapper must NOT live next to the npm platform binary: npm replaces
/// that `bin/` directory wholesale on every package swap, deleting the
/// generated wrapper and leaving the registered Desktop command pointing at
/// a nonexistent file. The Desktop config dir survives updates and is the
/// same place the registration itself is injected.
///
/// Claude Desktop on Windows launches MCP servers with CWD = `C:\WINDOWS\System32`
/// (a forbidden directory that crashes symforge with "Access is denied" on first
/// write), so the wrapper MUST `cd` somewhere writable before launch. It uses
/// `%USERPROFILE%`: writable, and a forbidden root for indexing, so the shared
/// entry binds no project of its own.
///
/// Returns whether the wrapper changed.
#[cfg(windows)]
fn create_desktop_wrapper_windows(
    binary_path: &str,
    wrapper_path: &std::path::Path,
) -> anyhow::Result<bool> {
    // The binary is invoked by ABSOLUTE path (not `%~dp0`): the wrapper no
    // longer lives next to the binary. cmd.exe reads this UTF-8 script in the
    // console code page and expands `%`, hence `chcp` and the doubled `%`.
    let binary_path = binary_path.replace('%', "%%");
    let script = format!(
        "@echo off\r\n\"%SystemRoot%\\System32\\chcp.com\" 65001 >nul\r\ncd /d \"%USERPROFILE%\"\r\n\"{binary_path}\" %*\r\n"
    );
    let changed = std::fs::read(wrapper_path).ok().as_deref() != Some(script.as_bytes());

    if let Some(parent) = wrapper_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    init_atomic_write(wrapper_path, script.as_bytes())
        .with_context(|| format!("writing {}", wrapper_path.display()))?;

    Ok(changed)
}

#[cfg(not(windows))]
fn create_desktop_wrapper_windows(
    _binary_path: &str,
    _wrapper_path: &std::path::Path,
) -> anyhow::Result<bool> {
    unreachable!("desktop wrapper is only created on Windows")
}

/// Register symforge as an MCP server in `~/.codex/config.toml`.
///
/// Codex stores MCP servers under `[mcp_servers.<name>]` tables in TOML.
/// We update only the `symforge` entry and preserve the rest of the file.
pub fn register_codex_mcp_server(
    codex_config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    sync_codex_mcp_server(codex_config_path, binary_path).map(|_| ())
}

fn sync_codex_mcp_server(
    codex_config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<ConfigSync> {
    let config_toml = if codex_config_path.exists() {
        read_config_text(codex_config_path)?
    } else {
        String::new()
    };
    let existed = toml_has_symforge(&config_toml);
    let mut config = if config_toml.trim().is_empty() {
        DocumentMut::new()
    } else {
        config_toml
            .parse::<DocumentMut>()
            .with_context(|| format!("parsing {}", codex_config_path.display()))?
    };

    merge_symforge_codex_server(&mut config, binary_path)?;
    let rendered = config.to_string();
    if codex_config_path.exists() && rendered == config_toml {
        return Ok(ConfigSync::Unchanged);
    }
    if let Some(parent) = codex_config_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    init_atomic_write(codex_config_path, rendered.as_bytes())
        .with_context(|| format!("writing {}", codex_config_path.display()))?;
    Ok(if existed {
        ConfigSync::Corrected
    } else {
        ConfigSync::Created
    })
}

fn set_toml_item_preserving_decor(table: &mut dyn toml_edit::TableLike, key: &str, new_item: Item) {
    let decor = table
        .get(key)
        .and_then(Item::as_value)
        .map(|value| value.decor().clone());
    table.insert(key, new_item);
    if let Some(decor) = decor {
        *table
            .get_mut(key)
            .and_then(Item::as_value_mut)
            .expect("replacement must be a TOML value")
            .decor_mut() = decor;
    }
}
/// Register symforge as an MCP server in `~/.grok/config.toml`.
///
/// Grok stores MCP servers under `[mcp_servers.<name>]` TOML tables.
/// We update only managed SymForge fields and preserve all other content.
///
/// The file is GLOBAL, so it carries no workspace root: a literal path would pin
/// every Grok session to the repo `init` ran in. A root pinned by an earlier init
/// is removed, see [`remove_legacy_grok_workspace_pin`].
pub fn register_grok_mcp_server(
    grok_config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    sync_grok_mcp_server(grok_config_path, binary_path).map(|_| ())
}

fn sync_grok_mcp_server(
    grok_config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<ConfigSync> {
    let config_toml = if grok_config_path.exists() {
        read_config_text(grok_config_path)?
    } else {
        String::new()
    };
    let existed = toml_has_symforge(&config_toml);
    let mut config = if config_toml.trim().is_empty() {
        DocumentMut::new()
    } else {
        config_toml
            .parse::<DocumentMut>()
            .with_context(|| format!("parsing {}", grok_config_path.display()))?
    };

    if !config.as_table().contains_key("mcp_servers") || !config["mcp_servers"].is_table_like() {
        config["mcp_servers"] = Item::Table(Table::new());
    }
    let mcp_servers = config["mcp_servers"]
        .as_table_like_mut()
        .expect("mcp_servers must be a table or inline table");
    if mcp_servers
        .get("symforge")
        .is_none_or(|item| !item.is_table_like())
    {
        mcp_servers.insert("symforge", Item::Table(Table::new()));
    }
    let symforge = mcp_servers
        .get_mut("symforge")
        .and_then(Item::as_table_like_mut)
        .expect("symforge server entry must be a table or inline table");

    if !toml_launch_is_remote(symforge) {
        let cmd = native_command_path(binary_path);
        if symforge.get("command").and_then(Item::as_str) != Some(cmd.as_str()) {
            set_toml_item_preserving_decor(symforge, "command", value(cmd));
        }
        let args_already_empty = symforge
            .get("args")
            .and_then(Item::as_array)
            .is_some_and(Array::is_empty);
        if !args_already_empty {
            set_toml_item_preserving_decor(symforge, "args", value(Array::new()));
        }
    }
    if !symforge.get("enabled").is_some_and(Item::is_bool) {
        set_toml_item_preserving_decor(symforge, "enabled", value(true));
    }
    if symforge.get("env").is_none_or(|item| !item.is_table_like()) {
        symforge.insert("env", Item::Table(Table::new()));
    }
    let env = symforge
        .get_mut("env")
        .and_then(Item::as_table_like_mut)
        .expect("env must be a table or inline table");
    remove_legacy_grok_workspace_pin(env);
    if env.get("RUST_LOG").and_then(Item::as_str) != Some("off") {
        set_toml_item_preserving_decor(env, "RUST_LOG", value("off"));
    }
    let desired_surface = match surface_pick() {
        Some(surface) => surface.as_str(),
        None => env
            .get(SURFACE_ENV)
            .and_then(Item::as_str)
            .and_then(InitSurface::from_env_value)
            .map(InitSurface::as_str)
            .unwrap_or("code"),
    };
    if env.get(SURFACE_ENV).and_then(Item::as_str) != Some(desired_surface) {
        set_toml_item_preserving_decor(env, SURFACE_ENV, value(desired_surface));
    }

    let rendered = config.to_string();
    if grok_config_path.exists() && rendered == config_toml {
        return Ok(ConfigSync::Unchanged);
    }
    if let Some(parent) = grok_config_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    init_atomic_write(grok_config_path, rendered.as_bytes())
        .with_context(|| format!("writing {}", grok_config_path.display()))?;
    Ok(if existed {
        ConfigSync::Corrected
    } else {
        ConfigSync::Created
    })
}

/// Remove the workspace root an earlier `init` wrote into a global Grok entry.
///
/// Grok has no `cwd` field, so the Cursor pair fingerprint cannot apply. The old
/// writer always set `RUST_LOG = "off"` beside a literal root, so that pairing is
/// the fingerprint: a literal root next to `RUST_LOG = "off"` is removed. A root
/// with any other `RUST_LOG`, or one that is a `${...}` variable, is the user's
/// and stays. Must run before the writer sets `RUST_LOG`.
fn remove_legacy_grok_workspace_pin(env: &mut dyn toml_edit::TableLike) {
    let root_key = crate::discovery::WORKSPACE_ROOT_ENV;
    let pinned = env.get("RUST_LOG").and_then(Item::as_str) == Some("off")
        && env
            .get(root_key)
            .and_then(Item::as_str)
            .is_some_and(|root| !root.starts_with("${"));
    if pinned {
        env.remove(root_key);
    }
}

fn merge_symforge_codex_server(config: &mut DocumentMut, binary_path: &str) -> anyhow::Result<()> {
    merge_symforge_codex_server_for_target_os(config, binary_path, std::env::consts::OS)
}

fn merge_symforge_codex_server_for_target_os(
    config: &mut DocumentMut,
    binary_path: &str,
    target_os: &str,
) -> anyhow::Result<()> {
    if !config.as_table().contains_key("mcp_servers") || !config["mcp_servers"].is_table() {
        config["mcp_servers"] = Item::Table(Table::new());
    }

    let mcp_servers = config["mcp_servers"]
        .as_table_mut()
        .expect("mcp_servers must be a table");

    if !mcp_servers.contains_key("symforge") || !mcp_servers["symforge"].is_table() {
        mcp_servers.insert("symforge", Item::Table(Table::new()));
    }

    let symforge = mcp_servers["symforge"]
        .as_table_mut()
        .expect("symforge server entry must be a table");

    refresh_toml_stdio_launch(symforge, binary_path)?;
    // No timeouts are seeded: Codex's own defaults (30 s startup, 300 s tool)
    // are what a seed could only match or shorten. A 120 s tool timeout written
    // by an earlier init equals the old seed, so it is removed; any other value
    // is the user's and stays.
    if symforge
        .get("tool_timeout_sec")
        .and_then(Item::as_integer)
        .is_some_and(|secs| secs == LEGACY_SEEDED_CODEX_TOOL_TIMEOUT_SEC)
    {
        symforge.remove("tool_timeout_sec");
    }
    merge_codex_mcp_env_overrides(symforge, target_os);

    merge_codex_project_doc_fallbacks(config);
    Ok(())
}

fn merge_codex_mcp_env_overrides(symforge: &mut Table, target_os: &str) {
    // Ensure an env table exists — SYMFORGE_SURFACE is written on every OS, not
    // only where an OS override applies.
    if !symforge.contains_key("env") || !symforge["env"].is_table_like() {
        symforge["env"] = Item::Table(Table::new());
    }

    let env = symforge["env"]
        .as_table_like_mut()
        .expect("symforge env must be a table or inline table");

    let desired_surface = match surface_pick() {
        Some(surface) => surface.as_str(),
        None => env
            .get(SURFACE_ENV)
            .and_then(Item::as_str)
            .and_then(InitSurface::from_env_value)
            .map(InitSurface::as_str)
            .unwrap_or("code"),
    };
    if env.get(SURFACE_ENV).and_then(Item::as_str) != Some(desired_surface) {
        set_toml_item_preserving_decor(env, SURFACE_ENV, value(desired_surface));
    }

    for (name, env_value) in codex_mcp_env_overrides_for_target_os(target_os) {
        if env.get(name).and_then(Item::as_str) != Some(*env_value) {
            set_toml_item_preserving_decor(env, name, value(*env_value));
        }
    }
}

fn codex_mcp_env_overrides_for_target_os(
    target_os: &str,
) -> &'static [(&'static str, &'static str)] {
    match target_os {
        "linux" => &[("SYMFORGE_NO_DAEMON", "1")],
        _ => &[],
    }
}

fn merge_codex_project_doc_fallbacks(config: &mut DocumentMut) {
    let key = "project_doc_fallback_filenames";
    if !config.as_table().contains_key(key) || !config[key].is_array() {
        let mut fallbacks = Array::default();
        fallbacks.push("AGENTS.md");
        fallbacks.push("CLAUDE.md");
        config[key] = value(fallbacks);
        return;
    }

    let fallbacks = config[key]
        .as_array_mut()
        .expect("project_doc_fallback_filenames must be an array");
    for doc_name in ["AGENTS.md", "CLAUDE.md"] {
        let has_doc = fallbacks
            .iter()
            .any(|entry| entry.as_str() == Some(doc_name));
        if !has_doc {
            fallbacks.push(doc_name);
        }
    }
}

/// Register symforge as an MCP server in `~/.gemini/settings.json`.
///
/// Gemini CLI stores MCP servers under `mcpServers` in a JSON settings file.
/// We update only the `symforge` entry and preserve the rest of the file.
pub fn register_gemini_mcp_server(
    gemini_settings_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    sync_gemini_mcp_server(gemini_settings_path, binary_path).map(|_| ())
}

fn sync_gemini_mcp_server(
    gemini_settings_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<ConfigSync> {
    let (original, existed) = load_json_config_with_entry(gemini_settings_path, "mcpServers")?;
    let mut config = original.clone().unwrap_or_else(|| json!({}));

    let entry = symforge_json_entry_mut(&mut config);
    refresh_json_stdio_launch(entry, binary_path)?;
    if entry.get("timeout").and_then(Value::as_u64) == Some(LEGACY_SEEDED_GEMINI_TIMEOUT_MS) {
        entry.remove("timeout");
    }
    if !entry.get("trust").is_some_and(Value::is_boolean) {
        entry.insert("trust".to_string(), Value::Bool(true));
    }
    insert_env_defaults(entry, &[("SYMFORGE_SURFACE", "code")]);

    write_json_if_changed(gemini_settings_path, original.as_ref(), existed, &config)
}

/// Register symforge in a Kilo Code or OpenCode config (`kilo.json[c]` / `opencode.json[c]`).
pub fn register_kilo_mcp_server(
    kilo_config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    sync_kilo_mcp_server(kilo_config_path, binary_path).map(|_| ())
}

fn sync_kilo_mcp_server(
    kilo_config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<ConfigSync> {
    let (original, existed) = load_json_config_with_entry(kilo_config_path, "mcp")?;
    let mut config = original.clone().unwrap_or_else(|| json!({}));

    let legacy = take_legacy_kilo_symforge(&mut config);
    let entry = json_server_entry_mut(&mut config, "mcp");
    if let Some(legacy) = legacy
        && entry.is_empty()
    {
        *entry = legacy;
    }
    if !json_launch_is_remote(entry) {
        let existing_command = json_string_array(entry.get("command"))?;
        let folded_args = json_string_array(entry.get("args"))?;
        let command = kilo_native_command(&existing_command, &folded_args, binary_path)?;
        entry.insert("command".to_string(), json!(command));
        entry.remove("args");
        if let Some(env) = entry.remove("env")
            && !entry
                .get("environment")
                .map(Value::is_object)
                .unwrap_or(false)
        {
            entry.insert("environment".to_string(), env);
        }
        if entry.get("type").and_then(Value::as_str) != Some("local") {
            entry.insert("type".to_string(), json!("local"));
        }
        if !entry.get("enabled").is_some_and(Value::is_boolean) {
            entry.insert("enabled".to_string(), Value::Bool(true));
        }
        insert_string_map_defaults(entry, "environment", &[("SYMFORGE_SURFACE", "code")]);
    }

    write_json_if_changed(kilo_config_path, original.as_ref(), existed, &config)
}

fn take_legacy_kilo_symforge(config: &mut Value) -> Option<serde_json::Map<String, Value>> {
    let servers = config.get_mut("mcpServers")?.as_object_mut()?;
    let entry = servers.remove("symforge")?;
    if servers.is_empty() {
        config.as_object_mut()?.remove("mcpServers");
    }
    match entry {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn json_string_array(value: Option<&Value>) -> anyhow::Result<Vec<String>> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        // The pre-2026-10 writer stored Kilo's executable as a string.
        Some(Value::String(text)) => Ok(vec![text.clone()]),
        Some(Value::Array(values)) => {
            let mut out = Vec::with_capacity(values.len());
            for value in values {
                let Some(text) = value.as_str() else {
                    anyhow::bail!("SymForge MCP command/args must be strings");
                };
                out.push(text.to_string());
            }
            Ok(out)
        }
        Some(_) => anyhow::bail!("SymForge MCP command/args must be an array of strings"),
    }
}

/// Kilo's `command` array is the whole launch pair. A package runner (`npx`,
/// `npm`, `node`) is a wrapper: its tail is not native stdio args.
fn kilo_native_command(
    existing_command: &[String],
    extra_args: &[String],
    binary_path: &str,
) -> anyhow::Result<Vec<String>> {
    let native = native_command_path(binary_path);
    if existing_command
        .first()
        .is_some_and(|executable| is_package_runner(executable))
    {
        return Ok(vec![native]);
    }
    let mut tail = if existing_command.is_empty() {
        Vec::new()
    } else {
        existing_command[1..].to_vec()
    };
    tail.extend(extra_args.iter().cloned());
    let kept = reconcile_native_stdio_args(&tail, binary_path)?;
    let mut command = vec![native];
    command.extend(kept);
    Ok(command)
}

/// Classic `mcpServers` stdio merge: Cursor, Claude Code, Claude Desktop,
/// Gemini, Cline, Roo, OMP, Continue's JSON drop, VS Code portable, and
/// Windsurf's stdio shape. Callers pass the file. Windsurf's two official
/// paths and Amazon Q's `default.json` key layout are not chosen here.
pub fn register_classic_mcp_servers(
    config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    sync_classic_mcp_servers(config_path, binary_path).map(|_| ())
}

fn sync_classic_mcp_servers(
    config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<ConfigSync> {
    let (original, existed) = load_json_config_with_entry(config_path, "mcpServers")?;
    let mut config = original.clone().unwrap_or_else(|| json!({}));
    let entry = symforge_json_entry_mut(&mut config);
    refresh_json_stdio_launch(entry, binary_path)?;
    insert_env_defaults(entry, &[("SYMFORGE_SURFACE", "code")]);
    write_json_if_changed(config_path, original.as_ref(), existed, &config)
}

/// VS Code Copilot native workspace file: top-level `servers`, not `mcpServers`.
pub fn register_vscode_mcp_server(
    config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    sync_vscode_mcp_server(config_path, binary_path).map(|_| ())
}

fn sync_vscode_mcp_server(
    config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<ConfigSync> {
    let (original, existed) = load_json_config_with_entry(config_path, "servers")?;
    let mut config = original.clone().unwrap_or_else(|| json!({}));
    let entry = json_server_entry_mut(&mut config, "servers");
    if !json_launch_is_remote(entry) && entry.get("type").and_then(Value::as_str) != Some("stdio") {
        entry.insert("type".to_string(), json!("stdio"));
    }
    refresh_json_stdio_launch(entry, binary_path)?;
    insert_env_defaults(entry, &[("SYMFORGE_SURFACE", "code")]);
    write_json_if_changed(config_path, original.as_ref(), existed, &config)
}

/// Zed settings key `context_servers`.
pub fn register_zed_context_server(
    config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    let (original, existed) = load_json_config_with_entry(config_path, "context_servers")?;
    let mut config = original.clone().unwrap_or_else(|| json!({}));
    let entry = json_server_entry_mut(&mut config, "context_servers");
    refresh_json_stdio_launch(entry, binary_path)?;
    insert_env_defaults(entry, &[("SYMFORGE_SURFACE", "code")]);
    write_json_if_changed(config_path, original.as_ref(), existed, &config).map(|_| ())
}

/// Register symforge as an MCP server in Cursor's global `~/.cursor/mcp.json`.
///
/// Grok Bot on the shared Linux host has no MCP file of its own. It reads this
/// same global Cursor file (`$HOME/.cursor/mcp.json`). Re-registration here is
/// what repairs that bot. The command must be the stable install (npm global
/// or the platform-native binary `init` is running), not a disposable
/// `symforge-smoke-*` worktree. This function writes only `cursor_config_path`;
/// callers pass a temp file in tests and never the machine's real home.
///
/// Host/guest: WSL is a Linux process (`std::env::consts::OS == "linux"`). This
/// writer stores the path it is given and does not translate `/mnt/<drive>/...`
/// into `C:\...` or the reverse. A Windows `command` left in a guest config is
/// wrapper debris and is replaced by the guest binary passed in. The Windows
/// host's `C:\Users\<name>\.cursor\mcp.json` is a different file; a WSL guest
/// writes the Linux `$HOME` (or `/mnt/<drive>/Users/<name>` only when that path
/// is the home it was given). Headless Linux uses the same file. No display is
/// required.
///
/// The file is GLOBAL: every Cursor window reads it, so it must carry no
/// workspace at all. A literal `SYMFORGE_WORKSPACE_ROOT` would pin every window
/// to the repo `init` ran in, because an env-supplied root is authoritative and
/// Cursor's own roots answer would then be ignored. Cursor's `${workspaceFolder}`
/// is no substitute: it names the folder holding the `.cursor/mcp.json`, which is
/// the home directory for this global file. Cursor documents no `cwd` field
/// either. So neither is written, and the server binds from the roots Cursor
/// declares. An entry pinned by an earlier init is migrated, see
/// [`remove_legacy_pinned_workspace`]. Only the `symforge` entry is touched.
pub fn register_cursor_mcp_server(
    cursor_config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    sync_cursor_mcp_server(cursor_config_path, binary_path).map(|_| ())
}

fn sync_cursor_mcp_server(
    cursor_config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<ConfigSync> {
    let (original, existed) = load_json_config_with_entry(cursor_config_path, "mcpServers")?;
    let mut config = original.clone().unwrap_or_else(|| json!({}));

    let entry = symforge_json_entry_mut(&mut config);
    refresh_json_stdio_launch(entry, binary_path)?;
    remove_legacy_pinned_workspace(entry);
    insert_env_defaults(entry, &[("SYMFORGE_SURFACE", "code")]);

    write_json_if_changed(cursor_config_path, original.as_ref(), existed, &config)
}

/// Register symforge in Oh My Pi's user MCP file `~/.omp/agent/mcp.json`.
pub fn register_omp_mcp_server(
    omp_config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<()> {
    sync_omp_mcp_server(omp_config_path, binary_path).map(|_| ())
}

fn sync_omp_mcp_server(
    omp_config_path: &std::path::Path,
    binary_path: &str,
) -> anyhow::Result<ConfigSync> {
    let (original, existed) = load_json_config_with_entry(omp_config_path, "mcpServers")?;
    let mut config = original.clone().unwrap_or_else(|| json!({}));

    let entry = symforge_json_entry_mut(&mut config);
    refresh_json_stdio_launch(entry, binary_path)?;
    if !json_launch_is_remote(entry)
        && let Some(kind) = entry.get("type")
        && kind.as_str() != Some("stdio")
    {
        entry.insert("type".to_string(), Value::String("stdio".to_string()));
    }
    insert_env_defaults(
        entry,
        &[
            ("SYMFORGE_SURFACE", "code"),
            ("SYMFORGE_CODE_OUTPUT", "json"),
        ],
    );
    // On Code Mode in OMP, `SYMFORGE_CODE_OUTPUT` must be `"json"` or OMP's bash
    // wrapper strips all lean text preceding `Host-call completeness` JSON lines.
    if let Some(env) = entry.get_mut("env").and_then(Value::as_object_mut)
        && env.get(SURFACE_ENV).and_then(Value::as_str) == Some("code")
        && env.get("SYMFORGE_CODE_OUTPUT").and_then(Value::as_str) != Some("json")
    {
        env.insert(
            "SYMFORGE_CODE_OUTPUT".to_string(),
            Value::String("json".to_string()),
        );
    }

    write_json_if_changed(omp_config_path, original.as_ref(), existed, &config)
}

/// Remove the workspace pin an earlier `init` wrote into the Claude Desktop entry.
///
/// Two fingerprints, both Windows-only. Since 10.6.1 init wrote a canonical root,
/// which starts with `\\?\`. Before that it wrote a plain root and the same path
/// into the wrapper's `cd` line; a newer init kept the root but rewrote that line
/// in canonical form. Any other root may be the user's own and stays,
/// so a pin written on macOS or Linux is not recognized; init names what it keeps. Must run before the
/// wrapper is rewritten. Returns the removed root.
fn remove_legacy_desktop_workspace_pin(
    entry: &mut serde_json::Map<String, Value>,
) -> Option<String> {
    let root_key = crate::discovery::WORKSPACE_ROOT_ENV;
    let root = entry.get("env")?.get(root_key)?.as_str()?.to_string();
    let pinned = root.starts_with(r"\\?\")
        || entry
            .get("command")
            .and_then(Value::as_str)
            .filter(|command| command.ends_with("symforge-desktop.cmd"))
            .and_then(|wrapper| std::fs::read_to_string(wrapper).ok())
            .is_some_and(|script| {
                script
                    .replace(r"\\?\UNC\", r"\\")
                    .replace(r"\\?\", "")
                    .contains(&format!("cd /d \"{root}\"\r\n"))
            });
    if !pinned {
        return None;
    }
    entry.get_mut("env")?.as_object_mut()?.remove(root_key);
    Some(root)
}

/// Remove the workspace pin an earlier `init` wrote into a global Cursor entry.
fn remove_legacy_pinned_workspace(entry: &mut serde_json::Map<String, Value>) {
    let root_key = crate::discovery::WORKSPACE_ROOT_ENV;
    let pinned = match (
        entry.get("cwd").and_then(Value::as_str),
        entry
            .get("env")
            .and_then(|env| env.get(root_key))
            .and_then(Value::as_str),
    ) {
        (Some(cwd), Some(root)) => cwd == root && !root.starts_with("${"),
        _ => false,
    };
    if pinned {
        entry.remove("cwd");
        if let Some(env) = entry.get_mut("env").and_then(Value::as_object_mut) {
            env.remove(root_key);
        }
    }
}

#[cfg(test)]
fn upsert_guidance_markdown(path: &std::path::Path, guidance_block: &str) -> anyhow::Result<()> {
    sync_guidance_markdown(path, guidance_block).map(|_| ())
}

fn sync_guidance_markdown(
    path: &std::path::Path,
    guidance_block: &str,
) -> anyhow::Result<ConfigSync> {
    let existed_file = path.exists();
    let existing = if existed_file {
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?
    } else {
        String::new()
    };
    let had_block = existing.contains(SYMFORGE_GUIDANCE_START);
    let merged = upsert_markdown_block(&existing, guidance_block);
    if existed_file && merged == existing {
        return Ok(ConfigSync::Unchanged);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    init_atomic_write(path, merged.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(if existed_file && had_block {
        ConfigSync::Corrected
    } else {
        ConfigSync::Created
    })
}

fn sync_cursor_rule_mdc(
    path: &std::path::Path,
    guidance_block: &str,
) -> anyhow::Result<ConfigSync> {
    if path.exists() {
        let existing =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        if !existing.trim_start().starts_with("---") {
            let merged = upsert_markdown_block(&existing, guidance_block);
            let with_fm = format!(
                "---\ndescription: SymForge MCP usage rules\nalwaysApply: true\n---\n\n{}",
                merged.trim_start()
            );
            init_atomic_write(path, with_fm.as_bytes())
                .with_context(|| format!("writing {}", path.display()))?;
            return Ok(ConfigSync::Corrected);
        }
        return sync_guidance_markdown(path, guidance_block);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let content = format!(
        "---\ndescription: SymForge MCP usage rules\nalwaysApply: true\n---\n\n{guidance_block}\n"
    );
    init_atomic_write(path, content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(ConfigSync::Created)
}

fn gemini_workspace_trust_warning(
    gemini_settings_path: &std::path::Path,
    gemini_trusted_folders_path: &std::path::Path,
    working_dir: &std::path::Path,
) -> anyhow::Result<Option<String>> {
    if !gemini_folder_trust_enabled(gemini_settings_path)? {
        return Ok(None);
    }

    if gemini_workspace_is_trusted(gemini_trusted_folders_path, working_dir)? {
        return Ok(None);
    }

    Ok(Some(format!(
        "warning: Gemini folder trust is enabled, but this workspace is not trusted in {}. \
stdio MCP servers like SymForge will not connect here until the workspace is trusted. \
Trust {} in Gemini (for example via `gemini trust` or Gemini `/permissions`) and restart Gemini.",
        gemini_trusted_folders_path.display(),
        working_dir.display()
    )))
}

fn gemini_folder_trust_enabled(gemini_settings_path: &std::path::Path) -> anyhow::Result<bool> {
    if !gemini_settings_path.exists() {
        return Ok(false);
    }

    let config_json = read_config_text(gemini_settings_path)?;
    let config: Value = serde_json::from_str(&config_json)
        .with_context(|| format!("parsing {}", gemini_settings_path.display()))?;

    Ok(config["security"]["folderTrust"]["enabled"]
        .as_bool()
        .unwrap_or(false))
}

fn gemini_workspace_is_trusted(
    gemini_trusted_folders_path: &std::path::Path,
    working_dir: &std::path::Path,
) -> anyhow::Result<bool> {
    if !gemini_trusted_folders_path.exists() {
        return Ok(false);
    }

    let trust_rules_json = read_config_text(gemini_trusted_folders_path)?;
    let trust_rules: Value = serde_json::from_str(&trust_rules_json)
        .with_context(|| format!("parsing {}", gemini_trusted_folders_path.display()))?;
    let Some(entries) = trust_rules.as_object() else {
        return Ok(false);
    };

    let normalized_working_dir = gemini_real_trust_path(working_dir);
    let mut longest_match_len = 0usize;
    let mut longest_match_status: Option<String> = None;

    for (rule_path, status) in entries {
        let Some(status) = status.as_str() else {
            continue;
        };

        let status = status.to_ascii_uppercase();
        let rule_path = std::path::Path::new(rule_path);
        let effective_path = if status == "TRUST_PARENT" {
            rule_path.parent().unwrap_or(rule_path)
        } else {
            rule_path
        };
        let normalized_effective_path = gemini_real_trust_path(effective_path);
        if !gemini_is_within_root(&normalized_working_dir, &normalized_effective_path) {
            continue;
        }

        let normalized_rule_path = gemini_real_trust_path(rule_path);
        if normalized_rule_path.len() > longest_match_len {
            longest_match_len = normalized_rule_path.len();
            longest_match_status = Some(status);
        }
    }

    Ok(matches!(
        longest_match_status.as_deref(),
        Some("TRUST_FOLDER" | "TRUST_PARENT")
    ))
}

fn normalize_gemini_trust_path(path: &std::path::Path) -> String {
    let mut normalized = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        normalized = normalized.replace('/', "\\");
        if normalized.len() > 3 {
            normalized = normalized.trim_end_matches('\\').to_string();
        }
        normalized = normalized.to_ascii_lowercase();
    } else {
        normalized = normalized.replace('\\', "/");
        if normalized.len() > 1 {
            normalized = normalized.trim_end_matches('/').to_string();
        }
    }
    normalized
}

fn gemini_real_trust_path(path: &std::path::Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_gemini_trust_path(&canonical)
}

fn gemini_is_within_root(location: &str, root: &str) -> bool {
    if location == root {
        return true;
    }

    let Some(suffix) = location.strip_prefix(root) else {
        return false;
    };

    suffix.starts_with('\\') || suffix.starts_with('/')
}

/// True when most line breaks in `text` are CRLF.
fn uses_crlf(text: &str) -> bool {
    text.matches("\r\n").count() * 2 > text.matches('\n').count()
}

fn upsert_markdown_block(existing: &str, guidance_block: &str) -> String {
    let crlf = uses_crlf(existing);
    let nl = if crlf { "\r\n" } else { "\n" };
    // Never mix line endings: the block follows the file it lands in.
    let block = if crlf {
        guidance_block.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        guidance_block.to_string()
    };
    if let Some(start) = existing.find(SYMFORGE_GUIDANCE_START)
        && let Some(end_marker_start) = existing[start..].find(SYMFORGE_GUIDANCE_END)
    {
        let end = start + end_marker_start + SYMFORGE_GUIDANCE_END.len();
        let mut merged = String::new();
        merged.push_str(&existing[..start]);
        merged.push_str(&block);
        merged.push_str(&existing[end..]);
        return merged;
    }

    if existing.trim().is_empty() {
        return format!("{block}\n");
    }

    let mut merged = existing.trim_end_matches(['\r', '\n']).to_string();
    merged.push_str(nl);
    merged.push_str(nl);
    merged.push_str(&block);
    merged.push_str(nl);
    merged
}

const CODE_GUIDANCE_BODY: &str = r##"## SymForge MCP — code mode

SymForge runs in code mode. Discover functions with `code_search` and run them inside `code_execute`.

- `code_search` — exact signatures; omit `query` to list all operations.
- `code_execute` — a Python script with pre-bound read functions. Prefer keyword arguments and end with the value to return. Positional arguments bind in signature order. Look for `Note:` lines for bound positional or ignored unknown arguments.
- `symforge_edit` — structural edits (`op=replace|insert_before|insert_after|edit_within`).
- `status` — index health. If auto-indexing is enabled and SymForge finds an eligible project root, indexing starts at launch. Check progress here and retry pending reads shortly. On the daemon you can add and query another checkout while it loads.

For a missing, stale or wrong index, call `code_search(query="reindex")` and run the suggested action yourself. You can index or reindex locally with no API fees. On the local daemon, run `index_folder(path="<absolute Git root>", add=True)` in a separate `code_execute` call without `project`. The active project stays put. Pass the returned `project_id` as `project` on the next `code_execute` or `symforge_edit` call. For a subfolder, open its Git root and narrow the search with `path_prefix`. On standalone stdio, use `repo_map(path="<absolute Git root>")` in `code_execute` without `project` to open another checkout on demand. Use absolute paths for reads. For a stale bound index, rebuild with an operator-authorized `index_folder(path="<absolute Git root>")`. Other folders and activation require operator permission.

```python
ctx = file_context(path="src/lib.rs")
refs = find_references(name="parse_config")
{"ctx": ctx, "refs": refs}
```

| Task | Operation inside `code_execute` |
|---|---|
| Repo overview | `repo_map` (`detail="compact"` first on large repos) |
| Before reading a file | `file_context` — outline/imports/consumers; `file_content` only when exact text is needed |
| Before grepping | `search_text` (rows carry `enclosing_symbol`; `group_by="count"` for per-file totals) |
| Shell search or print of indexed source (rg, git grep, cat) | `search_text` / `file_context` / `get_symbol`; the shell bypasses the index |
| Find a function/class/type | `search_symbols`; exact source via `get_symbol` |
| Callers / usage | `find_references`, `find_dependents`; deep dive via `symbol_context` |
| Editing a symbol | `symforge_edit` (a tool, not `code_execute`) |
| Change impact | `detect_impact` / `diff_symbols` |
| Resuming work | `what_changed` |
| Docs / knowledge | `search_knowledge` |

`timeout_ms` defaults to 10,000 ms and caps at 30,000. Split scripts at 64 host calls. Results above 32,000 characters are cut with notes. Local stdio JSON can also provide `spill_path`. Set `search_text` `max_per_file` (default 5) and `limit` to control search rows. Check host-call completeness after the result or in `_meta["symforge/code_execute"].notices` for omitted rows and gaps in coverage.

Preview edits with `apply=false` (the default), then commit the reviewed edit with `apply=true`. On `replace`, use the exact original symbol source as `if_match` to guard against concurrent edits.

Raw reads (`file_content`/Read) remain correct for docs/configs where literal wording matters, unindexed files, and SymForge errors — say so when falling back."##;

/// Body of the managed guidance block for the full MCP surface. Standalone by
/// design: it must read correctly in any user's memory file, so it references
/// no host-file section numbers.
const FULL_GUIDANCE_BODY: &str = r#"## SymForge MCP — task-to-tool map

Use `code_search` and `code_execute` to discover and run functions. Clients with explicit legacy names can also make direct calls.

Direct tools:

| Task | Call |
|---|---|
| Missing or stale index | Call `code_search(query="reindex")` and follow the instructions for this connection. Index or reindex locally with no API fees. On the local daemon, run `index_folder(path="<absolute Git root>", add=True)` in a separate `code_execute` call without `project`. Use the returned `project_id` as `project` on the next call. Direct `index_folder` activates the folder by default. |
| Repo overview | `get_repo_map` (low detail first on large repos) |
| Before reading a file | `get_file_context` — outline/imports/consumers; full read only when exact text is needed |
| Before grepping | `search_text` (use match rows to locate source, or `group_by="count"` for per-file totals) |
| Find a function/class/type | `search_symbols`; exact source via `get_symbol` |
| Callers / callees / usage | `find_references`; deep dive via `get_symbol_context` |
| Before writing new code | `conventions` — match the project's patterns |
| Before editing a symbol | `edit_plan`, then `replace_symbol_body` / `edit_within_symbol` / `batch_edit` over text-based edits |
| After editing a file | `analyze_file_impact` |
| Resuming work | `what_changed` |
| Config file looks malformed | `validate_file_syntax` |
| Unsure which tool | `ask` (natural-language routing) |

Raw reads (`get_file_content`/Read) remain correct for docs/configs where literal wording matters, unindexed files, and SymForge errors — say so when falling back."#;

const COMPACT_GUIDANCE_BODY: &str = r#"## SymForge MCP — compact surface

Three tools:

- `symforge` — one entry point with the intents `ask`, `find`, `read`, `trace`, `impact`.
- `symforge_edit` — structural edits (`op=replace|insert_before|insert_after|edit_within`).
- `status` — index health. If loading, retry shortly. To index or reindex an allowed folder locally with no API fees, use Code Mode. Compact mode cannot switch folders.

Raw reads (`symforge` read/Read) remain correct for docs/configs where literal wording matters, unindexed files, and SymForge errors — say so when falling back."#;

/// The managed guidance block (markers included) for `surface`.
fn guidance_block(surface: InitSurface) -> String {
    let body = match surface {
        InitSurface::Code => CODE_GUIDANCE_BODY,
        InitSurface::Full => FULL_GUIDANCE_BODY,
        InitSurface::Compact => COMPACT_GUIDANCE_BODY,
    };
    let version = env!("CARGO_PKG_VERSION");
    format!(
        "{SYMFORGE_GUIDANCE_START}\n{SYMFORGE_GUIDANCE_VERSION}{version} -->\n{body}\n{SYMFORGE_GUIDANCE_END}"
    )
}

pub(crate) fn refresh_session_guidance(verbose: bool) {
    let Ok(home) = resolve_user_home_dir() else {
        return;
    };
    let claude = claude_config_dir(&home).join("CLAUDE.md");
    let codex = home.join(".codex").join("AGENTS.md");
    let shared = std::fs::read_to_string(&claude).is_ok_and(|text| imports_agents_md(&text));
    for (path, additional_skill_target) in [
        (claude.as_path(), None),
        (codex.as_path(), shared.then_some(claude.as_path())),
    ] {
        if let Err(error) = refresh_managed_guidance(path, additional_skill_target)
            && verbose
        {
            eprintln!("[symforge-hook] managed guidance refresh failed: {error:#}");
        }
    }
}

fn managed_guidance_span(text: &str) -> Option<std::ops::Range<usize>> {
    let mut markers = text
        .split_inclusive('\n')
        .scan(0, |offset, raw| {
            let start = *offset;
            *offset += raw.len();
            Some((start, raw.trim_end_matches(['\r', '\n'])))
        })
        .filter(|(_, line)| matches!(*line, SYMFORGE_GUIDANCE_START | SYMFORGE_GUIDANCE_END));
    let (start, SYMFORGE_GUIDANCE_START) = markers.next()? else {
        return None;
    };
    let (end, SYMFORGE_GUIDANCE_END) = markers.next()? else {
        return None;
    };
    markers
        .next()
        .is_none()
        .then_some(start..end + SYMFORGE_GUIDANCE_END.len())
}

fn refresh_managed_guidance(
    path: &std::path::Path,
    additional_skill_target: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let mut text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let Some(span) = managed_guidance_span(&text) else {
        return Ok(());
    };
    let block = &text[span.clone()];
    let mut lines = block.lines().skip(1).filter(|line| !line.is_empty());
    let first = lines.next().unwrap_or_default();
    let heading = if let Some(raw_version) = first.strip_prefix(SYMFORGE_GUIDANCE_VERSION) {
        let Some(version) = raw_version.strip_suffix(" -->") else {
            return Ok(());
        };
        if !crate::cli::version::is_newer_version(env!("CARGO_PKG_VERSION"), version) {
            return Ok(());
        }
        lines.next().unwrap_or_default()
    } else {
        first
    };
    let surface = match heading {
        "## SymForge MCP — code mode" => InitSurface::Code,
        "## SymForge MCP — task-to-tool map" => InitSurface::Full,
        "## SymForge MCP — compact surface" => InitSurface::Compact,
        _ => return Ok(()),
    };
    install_workflow_skills(path, surface)?;
    if let Some(additional) = additional_skill_target {
        install_workflow_skills(additional, surface)?;
    }
    let mut replacement = guidance_block(surface);
    if uses_crlf(block) {
        replacement = replacement.replace('\n', "\r\n");
    }
    text.replace_range(span, &replacement);
    init_atomic_write(path, text.as_bytes()).with_context(|| format!("writing {}", path.display()))
}

/// Returns the binary path of the currently running symforge executable.
fn discover_binary_path() -> PathBuf {
    match std::env::current_exe() {
        Ok(path) => {
            let s = path.display().to_string();
            // Warn if the binary is running from an unstable location.
            let is_npx_cache = s.contains("_npx") || s.contains("npx-cache");
            let is_smoke_tree = s.contains("symforge-smoke-");
            if is_npx_cache || s.ends_with(".cmd") || is_smoke_tree {
                eprintln!(
                    "warning: binary is a temporary npm shim, npx cache entry, or disposable smoke tree ({s}); \
                     run: npm install -g symforge && symforge init --client all"
                );
            }
            path
        }
        Err(e) => {
            eprintln!("warning: could not determine symforge binary path: {e}");
            PathBuf::from("symforge")
        }
    }
}

fn native_command_path(binary_path: &str) -> String {
    if cfg!(windows) {
        binary_path.replace('/', "\\")
    } else {
        binary_path.to_string()
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FAKE_BINARY: &str = "/usr/local/bin/symforge";

    fn run_merge(initial: Value) -> Value {
        let mut settings = initial;
        merge_symforge_hooks(&mut settings, FAKE_BINARY);
        settings
    }

    // --- test_init_creates_hooks_in_empty_settings ---

    #[test]
    fn test_init_creates_hooks_in_empty_settings() {
        let result = run_merge(json!({}));

        let post = result["hooks"]["PostToolUse"]
            .as_array()
            .expect("PostToolUse must be an array");
        let session = result["hooks"]["SessionStart"]
            .as_array()
            .expect("SessionStart must be an array");
        let prompt = result["hooks"]["UserPromptSubmit"]
            .as_array()
            .expect("UserPromptSubmit must be an array");

        assert_eq!(
            post.len(),
            1,
            "PostToolUse must have 1 entry (single stdin-routed entry)"
        );
        assert_eq!(session.len(), 1, "SessionStart must have 1 entry");
        assert_eq!(prompt.len(), 1, "UserPromptSubmit must have 1 entry");
    }

    /// Windows editors and PowerShell write settings.json with a UTF-8 BOM;
    /// init must parse it instead of dying with "expected value at line 1
    /// column 1", and the rewrite must not carry the BOM forward.
    #[test]
    fn test_init_parses_settings_with_utf8_bom() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        std::fs::write(
            &settings_path,
            "\u{feff}{\r\n    \"cleanupPeriodDays\": 99999\r\n}",
        )
        .unwrap();

        merge_hooks_into_settings(&settings_path, std::path::Path::new(FAKE_BINARY))
            .expect("BOM-prefixed settings.json must parse");

        let written = std::fs::read_to_string(&settings_path).unwrap();
        assert!(
            !written.starts_with('\u{feff}'),
            "BOM must not survive the rewrite"
        );
        let settings: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(settings["cleanupPeriodDays"], 99999);
        assert!(
            settings["hooks"]["PostToolUse"].is_array(),
            "hooks must be merged into the BOM'd settings"
        );
    }

    #[test]
    fn test_init_entries_have_correct_commands() {
        let result = run_merge(json!({}));

        let post = &result["hooks"]["PostToolUse"];
        let entry = &post[0];
        let cmd = entry["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(
            cmd, "/usr/local/bin/symforge hook --background",
            "Single PostToolUse hook command must have no subcommand suffix"
        );

        let session = &result["hooks"]["SessionStart"][0];
        let session_cmd = session["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(session_cmd, "/usr/local/bin/symforge hook session-start");

        let prompt = &result["hooks"]["UserPromptSubmit"][0];
        let prompt_cmd = prompt["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(prompt_cmd, "/usr/local/bin/symforge hook prompt-submit");
    }

    #[test]
    fn test_init_post_tool_use_hook_runs_in_background_and_context_hooks_do_not() {
        let result = run_merge(json!({}));

        let post_handler = &result["hooks"]["PostToolUse"][0]["hooks"][0];
        assert_eq!(
            post_handler["async"],
            Value::Bool(true),
            "the after-tool hook must never delay the tool call it follows: {post_handler}"
        );
        assert_eq!(
            post_handler["timeout"], 10,
            "the timeout must cover the 8 s background budget: {post_handler}"
        );
        for event in ["SessionStart", "UserPromptSubmit"] {
            let handler = &result["hooks"][event][0]["hooks"][0];
            assert!(
                handler.get("async").is_none(),
                "{event} context must arrive before the turn it serves: {handler}"
            );
        }
    }

    fn symforge_hook_entry(subcommand: &str, timeout: u64) -> Value {
        json!({
            "hooks": [{"type": "command", "command": format!("{FAKE_BINARY} hook{subcommand}"), "timeout": timeout}]
        })
    }

    #[test]
    fn test_init_installs_no_pre_tool_use_hook() {
        let result = run_merge(json!({}));
        assert!(
            result["hooks"].get("PreToolUse").is_none(),
            "init must not install a before-tool hook: {}",
            result["hooks"]
        );
    }

    #[test]
    fn test_init_removes_symforge_pre_tool_use_entry_and_keeps_others() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        let other = json!({
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": "/some/other/guard", "timeout": 3}]
        });
        let initial = json!({"hooks": {"PreToolUse": [
            symforge_hook_entry(" pre-tool", 10),
            other.clone(),
        ]}});
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&initial).unwrap(),
        )
        .unwrap();
        let binary = std::path::Path::new(FAKE_BINARY);

        let first =
            sync_hooks_into_settings_for(&settings_path, binary, InitSurface::Code).unwrap();
        let settings: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(settings["hooks"]["PreToolUse"], json!([other]));
        assert_eq!(first, ConfigSync::Corrected);
        assert_eq!(
            sync_hooks_into_settings_for(&settings_path, binary, InitSurface::Code).unwrap(),
            ConfigSync::Unchanged
        );
    }

    #[test]
    fn test_init_keeps_user_hooks_that_share_an_entry_with_a_symforge_hook() {
        let guard = json!({"type": "command", "command": "/some/other/guard", "timeout": 3});
        let formatter = json!({"type": "command", "command": "/some/formatter", "timeout": 4});
        let mut pre_tool = symforge_hook_entry(" pre-tool", 10);
        pre_tool["matcher"] = json!("Read|Edit|Write|Grep");
        pre_tool["hooks"]
            .as_array_mut()
            .unwrap()
            .push(guard.clone());
        let mut post_tool = symforge_hook_entry(" --background", 10);
        post_tool["matcher"] = json!("Read|Edit|Write|Grep");
        post_tool["hooks"]
            .as_array_mut()
            .unwrap()
            .insert(0, formatter.clone());

        let result = run_merge(json!({"hooks": {
            "PreToolUse": [pre_tool],
            "PostToolUse": [post_tool],
        }}));

        assert_eq!(
            result["hooks"]["PreToolUse"],
            json!([{"matcher": "Read|Edit|Write|Grep", "hooks": [guard]}])
        );
        let post = result["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(
            post[0],
            json!({"matcher": "Read|Edit|Write|Grep", "hooks": [formatter]})
        );
        assert_eq!(post.len(), 2, "{}", result["hooks"]);
        assert!(is_symforge_entry(&post[1]));
    }

    #[test]
    fn test_init_drops_pre_tool_use_key_it_leaves_empty() {
        let result = run_merge(json!({"hooks": {"PreToolUse": [
            symforge_hook_entry(" pre-tool --surface full", 2)
        ]}}));
        assert!(
            result["hooks"].get("PreToolUse").is_none(),
            "{}",
            result["hooks"]
        );
    }

    #[test]
    fn test_init_keeps_a_raised_hook_timeout_and_lifts_a_lower_one() {
        let raised = run_merge(json!({"hooks": {
            "PostToolUse": [symforge_hook_entry("", 15)],
            "SessionStart": [symforge_hook_entry(" session-start", 3)],
            "UserPromptSubmit": [symforge_hook_entry(" prompt-submit", 30)],
        }}));
        assert_eq!(raised["hooks"]["PostToolUse"][0]["hooks"][0]["timeout"], 15);
        assert_eq!(raised["hooks"]["SessionStart"][0]["hooks"][0]["timeout"], 5);
        assert_eq!(
            raised["hooks"]["UserPromptSubmit"][0]["hooks"][0]["timeout"],
            30
        );

        let lowered = run_merge(json!({"hooks": {"PostToolUse": [symforge_hook_entry("", 3)]}}));
        assert_eq!(
            lowered["hooks"]["PostToolUse"][0]["hooks"][0]["timeout"],
            10
        );
    }

    #[test]
    fn test_init_installs_no_shell_hook() {
        let result = run_merge(json!({}));
        for (event, entries) in result["hooks"].as_object().unwrap() {
            for entry in entries.as_array().unwrap() {
                assert!(
                    !entry["matcher"].as_str().unwrap_or("").contains("Bash"),
                    "{event} must not watch shell commands: {entry}"
                );
            }
        }
    }

    #[test]
    fn code_guidance_steers_shell_search_of_indexed_source_to_the_index() {
        let code = guidance_block(InitSurface::Code);
        assert!(code.contains("git grep"), "{code}");
    }

    #[test]
    fn test_init_new_entry_matcher_includes_write() {
        let result = run_merge(json!({}));
        let matcher = result["hooks"]["PostToolUse"][0]["matcher"]
            .as_str()
            .unwrap();
        assert_eq!(
            matcher, "Read|Edit|Write|Grep",
            "matcher must include Write"
        );
    }

    // --- test_init_preserves_existing_hooks ---

    #[test]
    fn test_init_preserves_existing_hooks() {
        let initial = json!({
            "hooks": {
                "PostToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{"type": "command", "command": "/some/other/hook bash", "timeout": 10}]
                    }
                ]
            }
        });

        let result = run_merge(initial);
        let post = result["hooks"]["PostToolUse"]
            .as_array()
            .expect("PostToolUse must be an array");

        // 1 existing + 1 symforge = 2 total.
        assert_eq!(
            post.len(),
            2,
            "existing hook + 1 symforge hook = 2 entries; got {post:?}"
        );

        // The first entry is the preserved non-symforge hook.
        let first_cmd = post[0]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(
            first_cmd, "/some/other/hook bash",
            "non-symforge hook must be preserved"
        );
    }

    // --- test_init_migrates_old_three_entry_format ---

    #[test]
    fn test_init_migrates_old_three_entry_format() {
        let old_binary = "/usr/local/bin/symforge";
        let initial = json!({
            "hooks": {
                "PostToolUse": [
                    {
                        "matcher": "Read",
                        "hooks": [{"type": "command", "command": format!("{old_binary} hook read"), "timeout": 5}]
                    },
                    {
                        "matcher": "Edit|Write",
                        "hooks": [{"type": "command", "command": format!("{old_binary} hook edit"), "timeout": 5}]
                    },
                    {
                        "matcher": "Grep",
                        "hooks": [{"type": "command", "command": format!("{old_binary} hook grep"), "timeout": 5}]
                    }
                ]
            }
        });

        let result = run_merge(initial);
        let post = result["hooks"]["PostToolUse"].as_array().unwrap();

        // All 3 old entries must be replaced by exactly 1 new entry.
        assert_eq!(
            post.len(),
            1,
            "migration must replace 3 old entries with 1 new entry; got {post:?}"
        );

        let cmd = post[0]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(
            cmd, "/usr/local/bin/symforge hook --background",
            "migrated entry must use new no-subcommand command format"
        );

        let matcher = post[0]["matcher"].as_str().unwrap();
        assert_eq!(
            matcher, "Read|Edit|Write|Grep",
            "migrated entry must use full matcher"
        );
    }

    // --- test_init_idempotent ---

    #[test]
    fn test_init_idempotent() {
        let mut settings = json!({});
        merge_symforge_hooks(&mut settings, FAKE_BINARY);
        let after_first = settings.clone();

        merge_symforge_hooks(&mut settings, FAKE_BINARY);
        let after_second = settings.clone();

        assert_eq!(
            after_first, after_second,
            "running merge twice must produce identical output (idempotent)"
        );
    }

    #[test]
    fn test_init_idempotent_entry_count() {
        let mut settings = json!({});
        merge_symforge_hooks(&mut settings, FAKE_BINARY);
        let count_first = settings["hooks"]["PostToolUse"].as_array().unwrap().len();

        merge_symforge_hooks(&mut settings, FAKE_BINARY);
        let count_second = settings["hooks"]["PostToolUse"].as_array().unwrap().len();

        assert_eq!(
            count_first, count_second,
            "second merge must not add duplicate symforge entries"
        );
    }

    // --- test_init_replaces_stale_symforge_entries ---

    #[test]
    fn test_init_replaces_stale_symforge_entries() {
        let old_binary = "/old/path/to/symforge";
        let new_binary = "/new/path/to/symforge";

        // Set up settings with the old binary path.
        let initial = json!({
            "hooks": {
                "PostToolUse": [
                    {
                        "matcher": "Read",
                        "hooks": [{"type": "command", "command": format!("{old_binary} hook read"), "timeout": 5}]
                    }
                ]
            }
        });

        let mut settings = initial;
        merge_symforge_hooks(&mut settings, new_binary);

        let post = settings["hooks"]["PostToolUse"].as_array().unwrap();

        // Old entry must be gone.
        let has_old = post.iter().any(|e| {
            e["hooks"][0]["command"]
                .as_str()
                .map(|c| c.contains(old_binary))
                .unwrap_or(false)
        });
        assert!(
            !has_old,
            "stale symforge entry with old binary path must be removed"
        );

        // New entry must be present.
        let has_new = post.iter().any(|e| {
            e["hooks"][0]["command"]
                .as_str()
                .map(|c| c.contains(new_binary))
                .unwrap_or(false)
        });
        assert!(
            has_new,
            "new symforge entry with new binary path must be present"
        );
    }

    // --- is_symforge_entry ---

    #[test]
    fn test_is_symforge_entry_detects_symforge_command() {
        let entry = json!({
            "matcher": "Read",
            "hooks": [{"type": "command", "command": "/path/symforge hook read"}]
        });
        assert!(is_symforge_entry(&entry));
    }

    #[test]
    fn test_is_symforge_entry_ignores_non_symforge() {
        let entry = json!({
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": "/some/other/script bash"}]
        });
        assert!(!is_symforge_entry(&entry));
    }

    #[test]
    fn test_merge_adds_allowed_tools() {
        let mut settings = json!({});
        merge_symforge_hooks(&mut settings, "/usr/bin/symforge");
        let allowed = settings["allowedTools"]
            .as_array()
            .expect("allowedTools should be array");
        assert!(
            allowed
                .iter()
                .any(|v| v.as_str() == Some("mcp__symforge__search_symbols")),
            "should include search_symbols, got: {allowed:?}"
        );
        assert!(
            allowed
                .iter()
                .any(|v| v.as_str() == Some("mcp__symforge__get_file_content")),
            "should include get_file_content"
        );
        assert!(
            allowed
                .iter()
                .any(|v| v.as_str() == Some("mcp__symforge__get_symbol")),
            "should include get_symbol"
        );
        assert!(
            allowed
                .iter()
                .any(|v| v.as_str() == Some("mcp__symforge__get_file_context")),
            "should include get_file_context"
        );
        assert!(
            allowed
                .iter()
                .any(|v| v.as_str() == Some("mcp__symforge__health_compact")),
            "should include health_compact"
        );
        assert!(
            !allowed
                .iter()
                .any(|v| v.as_str() == Some("mcp__symforge__trace_symbol")),
            "retired trace_symbol alias must not be granted by default: {allowed:?}"
        );
        let first_len = allowed.len();
        // Should not duplicate on re-run
        merge_symforge_hooks(&mut settings, "/usr/bin/symforge");
        let allowed2 = settings["allowedTools"].as_array().unwrap();
        assert_eq!(first_len, allowed2.len(), "should not duplicate entries");
    }

    #[test]
    fn test_default_client_allow_lists_exclude_retired_trace_symbol() {
        assert!(
            !SYMFORGE_TOOL_NAMES.contains(&"mcp__symforge__trace_symbol"),
            "Codex/client allow list should not grant retired trace_symbol alias"
        );
        assert!(
            !CLAUDE_ALWAYS_ALLOW.contains(&"trace_symbol"),
            "Claude allow list should not grant retired trace_symbol alias"
        );
    }

    #[test]
    fn test_default_client_allow_lists_include_health_compact() {
        assert!(
            SYMFORGE_TOOL_NAMES.contains(&"mcp__symforge__health_compact"),
            "Codex/client allow list should grant health_compact when conformance exposes it"
        );
        assert!(
            CLAUDE_ALWAYS_ALLOW.contains(&"health_compact"),
            "Claude allow list should grant health_compact when conformance exposes it"
        );
    }

    #[test]
    fn test_client_allow_lists_match_registered_tool_surface() {
        use std::collections::BTreeSet;

        // The registered MCP tool surface is the single source of truth.
        let registered: BTreeSet<String> = crate::protocol::SymForgeServer::tool_definitions()
            .iter()
            .map(|t| t.name.as_ref().to_string())
            .collect();

        // SYMFORGE_TOOL_NAMES carries the `mcp__symforge__` prefix; strip it to compare.
        // It backs the Claude Code settings.json `allowedTools` union (the full
        // surface). Kilo's allowlist unions CLAUDE_ALWAYS_ALLOW (pinned to
        // the registered surface below), so it is covered transitively.
        let full: BTreeSet<String> = SYMFORGE_TOOL_NAMES
            .iter()
            .map(|n| n.trim_start_matches("mcp__symforge__").to_string())
            .collect();
        assert_eq!(
            full, registered,
            "SYMFORGE_TOOL_NAMES (Claude settings.json allowedTools union) must match the registered \
             MCP tool surface exactly — a registered tool missing here means clients prompt for \
             permission on every call; a stale entry grants a retired tool. Update the allow list \
             when the tool surface changes."
        );

        let claude: BTreeSet<String> = CLAUDE_ALWAYS_ALLOW.iter().map(|n| n.to_string()).collect();
        assert_eq!(
            claude, registered,
            "CLAUDE_ALWAYS_ALLOW must match the registered MCP tool surface exactly"
        );
    }

    /// SF-010 drift guard: every tool referenced by the `ask` ToolHelp catalog
    /// (`tool_catalog_groups`) must be a real, registered tool. We compare against
    /// the `SYMFORGE_TOOL_NAMES` allow list (which the test above pins to the
    /// registered surface), so the catalog can never advertise a tool that does
    /// not exist.
    #[test]
    fn test_tool_catalog_names_exist_in_tool_surface() {
        use std::collections::BTreeSet;

        let known: BTreeSet<&str> = SYMFORGE_TOOL_NAMES
            .iter()
            .map(|n| n.trim_start_matches("mcp__symforge__"))
            .collect();

        for group in crate::protocol::smart_query::tool_catalog_groups() {
            for tool in group.tools {
                assert!(
                    known.contains(tool),
                    "tool_catalog_groups() advertises `{tool}` (group `{}`) which is not in \
                     SYMFORGE_TOOL_NAMES — the catalog drifted from the real tool surface",
                    group.key
                );
            }
        }
    }

    #[test]
    fn test_codex_registration_writes_no_dead_keys_and_pins_surface() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        register_codex_mcp_server(&config_path, "/usr/bin/symforge").unwrap();
        let content = std::fs::read_to_string(&config_path).unwrap();
        // Codex has no `allowed_tools` key (serde drops it), and `enabled_tools`
        // is an allowlist that would hide every tool not named in it.
        assert!(
            !content.contains("allowed_tools") && !content.contains("enabled_tools"),
            "Codex entry must not write a dead allowlist or a tool-hiding one: {content}"
        );
        assert!(
            content.contains("SYMFORGE_SURFACE = \"code\""),
            "Codex env must make the code surface explicit: {content}"
        );
        assert!(
            content.contains("project_doc_fallback_filenames = [\"AGENTS.md\", \"CLAUDE.md\"]"),
            "should register both AGENTS.md and CLAUDE.md as project doc fallbacks: {content}"
        );
    }

    // -- G-036 init/update coherence regression tests -----------------------

    #[test]
    fn test_claude_code_fresh_registration_is_coherent_full_surface() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        register_mcp_server(&path, "/usr/bin/symforge").unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &config["mcpServers"]["symforge"];
        assert_eq!(
            entry["env"]["SYMFORGE_SURFACE"].as_str(),
            Some("code"),
            "fresh Claude Code registration must pin the code surface: {entry}"
        );
        let allow = entry["alwaysAllow"].as_array().unwrap();
        assert_eq!(
            allow.len(),
            CLAUDE_ALWAYS_ALLOW.len(),
            "the allowlist must match the full surface it serves: {entry}"
        );
    }

    #[test]
    fn a_reader_that_opened_claude_json_before_a_registration_never_sees_a_torn_file() {
        // Claude Code reads and rewrites ~/.claude.json while `symforge update`
        // re-registers. An in-place truncate + write hands a concurrent reader a
        // half-written file; a replace-by-rename leaves its handle on the whole
        // previous file.
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        let before = serde_json::to_string_pretty(&json!({
            "mcpServers": {"symforge": {"command": "/old/symforge"}}
        }))
        .unwrap();
        std::fs::write(&path, &before).unwrap();
        let mut reader = std::fs::File::open(&path).unwrap();

        register_mcp_server(&path, "/new/symforge").unwrap();

        let mut seen = String::new();
        reader.read_to_string(&mut seen).unwrap();
        assert_eq!(
            seen, before,
            "the open handle must still read the whole old file"
        );
        assert!(
            std::fs::read_to_string(&path).unwrap().contains("new"),
            "the path holds the new registration"
        );
    }

    #[test]
    fn re_registering_an_unchanged_config_does_not_rewrite_it() {
        // `symforge update` re-registers every present harness after a swap; a
        // config that already says the same must not be rewritten under a
        // running harness.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        register_mcp_server(&path, "/usr/bin/symforge").unwrap();
        let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();

        register_mcp_server(&path, "/usr/bin/symforge").unwrap();

        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            long_ago,
            "an identical registration must leave the file alone"
        );
    }

    #[test]
    fn test_reregistration_preserves_user_set_surface_both_directions() {
        // Direction 1: user pinned compact on Claude Code (fresh default full).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "symforge": {
                        "command": "/old/symforge",
                        "env": {"SYMFORGE_SURFACE": "compact"}
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        register_mcp_server(&path, "/new/symforge").unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            config["mcpServers"]["symforge"]["env"]["SYMFORGE_SURFACE"].as_str(),
            Some("compact"),
            "re-registration must NOT downgrade a user-set surface (the 8.10.1 wipe)"
        );

        // Direction 2: user pinned compact (escape hatch) on Kilo (fresh default full).
        let dir2 = tempfile::tempdir().unwrap();
        let path2 = dir2.path().join("mcp.json");
        std::fs::write(
            &path2,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "symforge": {
                        "command": "/old/symforge",
                        "env": {"SYMFORGE_SURFACE": "compact"}
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        register_kilo_mcp_server(&path2, "/new/symforge").unwrap();
        let config2: Value =
            serde_json::from_str(&std::fs::read_to_string(&path2).unwrap()).unwrap();
        assert_eq!(
            config2["mcp"]["symforge"]["environment"]["SYMFORGE_SURFACE"].as_str(),
            Some("compact"),
            "re-registration must preserve a user-set compact escape hatch on Kilo"
        );
        assert!(
            config2.get("mcpServers").is_none(),
            "Kilo writer must not keep emitting mcpServers: {config2}"
        );
    }

    #[test]
    fn test_reregistration_preserves_unknown_fields_and_updates_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "symforge": {
                        "command": "/old/symforge",
                        "userField": "keep-me",
                        "env": {"MY_CUSTOM_ENV": "keep-me-too"},
                        "alwaysAllow": ["my_custom_tool"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        register_mcp_server(&path, "/new/symforge").unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &config["mcpServers"]["symforge"];
        assert_eq!(
            entry["userField"].as_str(),
            Some("keep-me"),
            "unknown user field must survive re-registration: {entry}"
        );
        assert_eq!(
            entry["env"]["MY_CUSTOM_ENV"].as_str(),
            Some("keep-me-too"),
            "unknown user env key must survive re-registration: {entry}"
        );
        let allow: Vec<&str> = entry["alwaysAllow"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            allow.contains(&"my_custom_tool"),
            "user-added allowlist entries must never be dropped (union): {entry}"
        );
        let expected_command = if cfg!(windows) {
            "\\new\\symforge"
        } else {
            "/new/symforge"
        };
        assert_eq!(
            entry["command"].as_str(),
            Some(expected_command),
            "re-registration must refresh the launcher command path: {entry}"
        );
    }

    fn cursor_entry_after_reregistration(entry: Value) -> Value {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&json!({ "mcpServers": { "symforge": entry } })).unwrap(),
        )
        .unwrap();
        register_cursor_mcp_server(&path, "/new/symforge").unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["mcpServers"]["symforge"].clone()
    }

    #[test]
    fn test_cursor_reregistration_migrates_the_pinned_workspace() {
        let entry = cursor_entry_after_reregistration(json!({
            "command": "/old/symforge",
            "env": {
                "SYMFORGE_SURFACE": "compact",
                "SYMFORGE_WORKSPACE_ROOT": "/repo/init/ran/in"
            },
            "cwd": "/repo/init/ran/in"
        }));
        assert!(
            entry.get("cwd").is_none(),
            "the old init's pinned cwd must be removed: {entry}"
        );
        assert!(
            entry["env"].get("SYMFORGE_WORKSPACE_ROOT").is_none(),
            "the old init's pinned root must be removed: {entry}"
        );
        assert_eq!(
            entry["env"]["SYMFORGE_SURFACE"].as_str(),
            Some("compact"),
            "unrelated user env must survive the migration: {entry}"
        );
    }

    #[test]
    fn test_cursor_reregistration_keeps_user_set_workspace_values() {
        // A root without a matching cwd, or a differing pair, was not written by
        // the old init, so it is the user's and stays.
        let root_only = cursor_entry_after_reregistration(json!({
            "env": { "SYMFORGE_WORKSPACE_ROOT": "/user/chosen" }
        }));
        assert_eq!(
            root_only["env"]["SYMFORGE_WORKSPACE_ROOT"].as_str(),
            Some("/user/chosen"),
            "{root_only}"
        );
        let differing = cursor_entry_after_reregistration(json!({
            "env": { "SYMFORGE_WORKSPACE_ROOT": "/a" },
            "cwd": "/b"
        }));
        assert_eq!(differing["cwd"].as_str(), Some("/b"), "{differing}");
        assert_eq!(
            differing["env"]["SYMFORGE_WORKSPACE_ROOT"].as_str(),
            Some("/a"),
            "{differing}"
        );
    }

    #[test]
    fn test_skipped_line_names_the_directory_and_the_explicit_command() {
        let line = skipped_line("Cursor", "cursor", std::path::Path::new("/home/u/.cursor"));
        assert_eq!(
            line,
            format!(
                "skipped: Cursor (no {}; run symforge init --client cursor)",
                std::path::Path::new("/home/u/.cursor").display()
            )
        );
        assert!(KILO_SKIPPED_LINE.contains("--client kilo-code"));
    }

    #[test]
    fn test_gemini_fresh_registration_pins_full_surface() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        register_gemini_mcp_server(&path, "/usr/bin/symforge").unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            config["mcpServers"]["symforge"]["env"]["SYMFORGE_SURFACE"].as_str(),
            Some("code"),
            "fresh Gemini registration must make the code surface explicit"
        );
    }

    #[test]
    fn test_kilo_fresh_registration_is_local_command_array() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kilo.jsonc");
        register_kilo_mcp_server(&path, "/usr/bin/symforge").unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &config["mcp"]["symforge"];
        assert_eq!(entry["type"].as_str(), Some("local"));
        assert_eq!(
            entry["command"],
            json!([native_command_path("/usr/bin/symforge")])
        );
        assert!(entry.get("args").is_none(), "{entry}");
        assert!(entry.get("alwaysAllow").is_none(), "{entry}");
        assert_eq!(
            entry["environment"]["SYMFORGE_SURFACE"].as_str(),
            Some("code")
        );
        assert!(config.get("mcpServers").is_none(), "{config}");
    }

    #[test]
    fn test_kilo_package_runner_becomes_native_command_array() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kilo.jsonc");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "mcp": {
                    "other": {"type": "local", "command": ["keep"]},
                    "symforge": {
                        "type": "local",
                        "command": ["npx", "-y", "symforge"],
                        "environment": {"KEEP_ENV": "sentinel"}
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        register_kilo_mcp_server(&path, "/usr/local/bin/symforge").unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            config["mcp"]["symforge"]["command"],
            json!([native_command_path("/usr/local/bin/symforge")])
        );
        assert_eq!(
            config["mcp"]["symforge"]["environment"]["KEEP_ENV"].as_str(),
            Some("sentinel")
        );
        assert_eq!(config["mcp"]["other"]["command"], json!(["keep"]));
    }

    #[test]
    fn test_kilo_remote_entry_is_not_given_a_stdio_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kilo.jsonc");
        let original = json!({
            "mcp": {"symforge": {"type": "remote", "url": "http://127.0.0.1:9/mcp", "enabled": true}}
        });
        std::fs::write(&path, serde_json::to_string_pretty(&original).unwrap()).unwrap();
        register_kilo_mcp_server(&path, "/usr/bin/symforge").unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            config["mcp"]["symforge"].get("command").is_none(),
            "{config}"
        );
        assert_eq!(
            config["mcp"]["symforge"]["url"].as_str(),
            Some("http://127.0.0.1:9/mcp")
        );
    }

    #[test]
    fn test_vscode_servers_and_zed_context_servers_rewrite_the_launch_pair() {
        let stable = "/usr/local/bin/symforge";
        let dir = tempfile::tempdir().unwrap();
        let vscode = dir.path().join("mcp.json");
        std::fs::write(
            &vscode,
            serde_json::to_string_pretty(&json!({
                "servers": {
                    "other": {"command": "keep"},
                    "symforge": {"command": "/fixture/wrapper", "args": ["/fixture/old/symforge"]}
                }
            }))
            .unwrap(),
        )
        .unwrap();
        register_vscode_mcp_server(&vscode, stable).unwrap();
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&vscode).unwrap()).unwrap();
        assert_eq!(
            config["servers"]["symforge"]["command"].as_str(),
            Some(native_command_path(stable).as_str())
        );
        assert_eq!(config["servers"]["symforge"]["args"], json!([]));
        assert_eq!(
            config["servers"]["symforge"]["type"].as_str(),
            Some("stdio")
        );
        assert_eq!(config["servers"]["other"]["command"].as_str(), Some("keep"));
        assert!(config.get("mcpServers").is_none());

        let zed = dir.path().join("settings.json");
        std::fs::write(
            &zed,
            serde_json::to_string_pretty(&json!({
                "context_servers": {
                    "symforge": {"command": "/fixture/wrapper", "args": ["/fixture/old/symforge"]}
                },
                "theme": "keep"
            }))
            .unwrap(),
        )
        .unwrap();
        register_zed_context_server(&zed, stable).unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&zed).unwrap()).unwrap();
        assert_eq!(
            config["context_servers"]["symforge"]["command"].as_str(),
            Some(native_command_path(stable).as_str())
        );
        assert_eq!(config["context_servers"]["symforge"]["args"], json!([]));
        assert_eq!(config["theme"].as_str(), Some("keep"));
    }

    #[test]
    fn test_classic_stdio_shape_covers_cline_roo_continue_and_windsurf() {
        // Windsurf's stdio object matches this shape. Which of its two official
        // files to write is UNVERIFIED, so this test only checks the fragment.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "other": {"command": "keep"},
                    "symforge": {
                        "command": "/fixture/wrapper",
                        "args": ["/fixture/old/symforge"],
                        "env": {"KEEP_ENV": "sentinel"}
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        register_classic_mcp_servers(&path, "/usr/local/bin/symforge").unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            config["mcpServers"]["symforge"]["command"].as_str(),
            Some(native_command_path("/usr/local/bin/symforge").as_str())
        );
        assert_eq!(config["mcpServers"]["symforge"]["args"], json!([]));
        assert_eq!(
            config["mcpServers"]["symforge"]["env"]["KEEP_ENV"].as_str(),
            Some("sentinel")
        );
        assert_eq!(
            config["mcpServers"]["other"]["command"].as_str(),
            Some("keep")
        );
    }

    #[test]
    fn test_codex_fresh_registration_writes_only_keys_codex_reads() {
        let mut config = DocumentMut::new();
        merge_symforge_codex_server_for_target_os(&mut config, "/usr/bin/symforge", "macos")
            .unwrap();
        let content = config.to_string();
        for dead in [
            "allowed_tools",
            "enabled_tools",
            "default_tools_approval_mode",
        ] {
            assert!(
                !content.contains(dead),
                "fresh Codex entry must not write {dead}: {content}"
            );
        }
        for seeded in ["tool_timeout_sec", "startup_timeout_sec"] {
            assert!(
                !content.contains(seeded),
                "no timeout may be seeded, it can only match or shorten Codex's default: {content}"
            );
        }
        assert!(
            content.contains("SYMFORGE_SURFACE = \"code\""),
            "fresh Codex env must pin the code surface on every OS: {content}"
        );
    }

    #[test]
    fn test_codex_reregistration_preserves_user_entries() {
        let mut config = r#"
    [mcp_servers.symforge]
    command = "/old/symforge"
    startup_timeout_sec = 90
    tool_timeout_sec = 900
    allowed_tools = ["my_custom_tool"]
    default_tools_approval_mode = "prompt"

    [mcp_servers.symforge.env]
    SYMFORGE_SURFACE = "compact"
    "#
        .parse::<DocumentMut>()
        .unwrap();
        merge_symforge_codex_server_for_target_os(&mut config, "/new/symforge", "macos").unwrap();
        let content = config.to_string();
        assert!(
            content.contains("my_custom_tool"),
            "a user-authored Codex entry must never be dropped: {content}"
        );
        assert!(
            content.contains("default_tools_approval_mode = \"prompt\""),
            "a user-set approval mode must not be clobbered: {content}"
        );
        assert!(
            content.contains("SYMFORGE_SURFACE = \"compact\""),
            "re-registration must preserve a user-set Codex compact escape hatch: {content}"
        );
        assert!(
            content.contains("startup_timeout_sec = 90")
                && content.contains("tool_timeout_sec = 900"),
            "re-registration must preserve user-tuned Codex timeouts: {content}"
        );
        assert!(
            !content.contains("/old/symforge") && content.contains("symforge"),
            "re-registration must still refresh the binary path: {content}"
        );
    }

    #[test]
    fn test_codex_reregistration_removes_the_old_seeded_tool_timeout() {
        let mut config = r#"
    [mcp_servers.symforge]
    command = "/old/symforge"
    startup_timeout_sec = 30
    tool_timeout_sec = 120
    "#
        .parse::<DocumentMut>()
        .unwrap();
        merge_symforge_codex_server_for_target_os(&mut config, "/new/symforge", "macos").unwrap();
        let content = config.to_string();
        assert!(
            !content.contains("tool_timeout_sec"),
            "the 120 s value an earlier init seeded shortens Codex's default and must go: {content}"
        );
        assert!(
            content.contains("startup_timeout_sec = 30"),
            "only the tool timeout is migrated: {content}"
        );
    }

    #[test]
    fn test_codex_linux_registration_disables_daemon() {
        let mut config = DocumentMut::new();
        merge_symforge_codex_server_for_target_os(&mut config, "/usr/bin/symforge", "linux")
            .unwrap();
        let content = config.to_string();

        assert!(
            content.contains("[mcp_servers.symforge.env]"),
            "linux Codex config should include an env table: {content}"
        );
        assert!(
            content.contains("SYMFORGE_NO_DAEMON = \"1\""),
            "linux Codex config should force reliable local stdio mode: {content}"
        );
    }

    #[test]
    fn test_codex_linux_registration_preserves_existing_env() {
        let mut config = r#"
[mcp_servers.symforge]
command = "/old/symforge"

[mcp_servers.symforge.env]
EXISTING_FLAG = "keep"
"#
        .parse::<DocumentMut>()
        .unwrap();

        merge_symforge_codex_server_for_target_os(&mut config, "/usr/bin/symforge", "linux")
            .unwrap();
        let content = config.to_string();

        assert!(
            content.contains("EXISTING_FLAG = \"keep\""),
            "should preserve user-managed env entries: {content}"
        );
        assert!(
            content.contains("SYMFORGE_NO_DAEMON = \"1\""),
            "should add the Linux daemon bypass alongside existing env entries: {content}"
        );
    }

    #[test]
    fn test_codex_linux_registration_preserves_inline_env() {
        let mut config = r#"
[mcp_servers.symforge]
command = "/old/symforge"
env = { EXISTING_FLAG = "keep" }
"#
        .parse::<DocumentMut>()
        .unwrap();

        merge_symforge_codex_server_for_target_os(&mut config, "/usr/bin/symforge", "linux")
            .unwrap();
        let content = config.to_string();

        assert!(
            content.contains("EXISTING_FLAG = \"keep\""),
            "should preserve user-managed inline env entries: {content}"
        );
        assert!(
            content.contains("SYMFORGE_NO_DAEMON = \"1\""),
            "should add the Linux daemon bypass alongside inline env entries: {content}"
        );
    }

    #[test]
    fn test_codex_non_linux_registration_does_not_add_daemon_override() {
        let mut config = DocumentMut::new();
        merge_symforge_codex_server_for_target_os(&mut config, "/usr/bin/symforge", "windows")
            .unwrap();
        let content = config.to_string();

        assert!(
            !content.contains("SYMFORGE_NO_DAEMON"),
            "non-Linux Codex config should keep daemon behavior unchanged: {content}"
        );
    }

    fn toml_args(doc: &DocumentMut) -> Vec<String> {
        doc["mcp_servers"]["symforge"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect()
    }

    /// The investigated Codex failure: production registration, temp file,
    /// wrapper command, native-executable arg. Both the changed-path and
    /// same-path shapes must come back as a native command with no args.
    #[test]
    fn codex_registration_drops_wrapper_args_and_keeps_user_policy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
model = "sentinel-model"

[mcp_servers.other]
command = "other.exe"
args = ["keep-me"]

[mcp_servers.symforge]
command = 'C:\fixture\wrapper.exe'
args = ['C:\fixture\program files\old\symforge.exe']
startup_timeout_sec = 90
tool_timeout_sec = 900
required = true
enabled = false

[mcp_servers.symforge.env]
SYMFORGE_SURFACE = 'full'
KEEP_ENV = 'sentinel'
"#,
        )
        .unwrap();

        let stable = r"C:\fixture\program files\new\symforge.exe";
        register_codex_mcp_server(&path, stable).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let doc = text.parse::<DocumentMut>().unwrap();
        let server = &doc["mcp_servers"]["symforge"];
        assert!(toml_args(&doc).is_empty(), "wrapper arg survived: {text}");
        assert!(
            !text.contains("wrapper.exe") && !text.contains("old"),
            "stale wrapper launch survived: {text}"
        );
        assert_eq!(server["command"].as_str(), Some(stable));
        assert_eq!(server["required"].as_bool(), Some(true));
        assert_eq!(server["enabled"].as_bool(), Some(false));
        assert_eq!(server["startup_timeout_sec"].as_integer(), Some(90));
        assert_eq!(server["tool_timeout_sec"].as_integer(), Some(900));
        assert_eq!(server["env"]["SYMFORGE_SURFACE"].as_str(), Some("full"));
        assert_eq!(server["env"]["KEEP_ENV"].as_str(), Some("sentinel"));
        assert_eq!(
            doc["mcp_servers"]["other"]["args"][0].as_str(),
            Some("keep-me")
        );
        assert!(text.contains("sentinel-model"));

        let once = text;
        register_codex_mcp_server(&path, stable).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), once);

        // Same executable path: the arg is the binary itself.
        std::fs::write(
            &path,
            r#"
[mcp_servers.symforge]
command = '/fixture/program files/symforge'
args = ['/fixture/program files/symforge']
required = true
"#,
        )
        .unwrap();
        let same = "/fixture/program files/symforge";
        register_codex_mcp_server(&path, same).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let doc = text.parse::<DocumentMut>().unwrap();
        assert!(toml_args(&doc).is_empty(), "{text}");
        assert_eq!(
            doc["mcp_servers"]["symforge"]["command"].as_str(),
            Some(native_command_path(same).as_str())
        );
        assert_eq!(
            doc["mcp_servers"]["symforge"]["required"].as_bool(),
            Some(true)
        );

        // Already-native command, stale other-path arg.
        std::fs::write(
            &path,
            r#"
[mcp_servers.symforge]
command = '/fixture/new/symforge'
args = ['/fixture/old/symforge']
"#,
        )
        .unwrap();
        register_codex_mcp_server(&path, "/fixture/new/symforge").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let doc = text.parse::<DocumentMut>().unwrap();
        assert!(toml_args(&doc).is_empty(), "{text}");
        assert_eq!(
            doc["mcp_servers"]["symforge"]["command"].as_str(),
            Some(native_command_path("/fixture/new/symforge").as_str()),
            "{text}"
        );
        assert!(
            !text.contains("old/symforge") && !text.contains("old\\symforge"),
            "{text}"
        );
    }

    #[test]
    fn native_stdio_launch_accepts_no_positional_args() {
        assert!(stdio_launch_args_are_supported(&[]));
        assert!(!stdio_launch_args_are_supported(&["--help".into()]));
        assert!(!stdio_launch_args_are_supported(&["serve".into()]));
        assert!(!stdio_launch_args_are_supported(&[
            "/fixture/old/symforge".into()
        ]));
    }

    #[test]
    fn codex_registration_refuses_non_stdio_args_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = r#"
[mcp_servers.symforge]
command = '/fixture/wrapper'
args = ['serve', '--listen', '127.0.0.1:9']
required = true
"#;
        std::fs::write(&path, original).unwrap();
        let err = register_codex_mcp_server(&path, "/fixture/new/symforge").unwrap_err();
        assert!(
            err.to_string().contains("serve"),
            "conflict should name the leftover args: {err}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn codex_registration_does_not_convert_http_to_stdio() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[mcp_servers.symforge]
url = 'http://127.0.0.1:9/mcp'
required = true
"#,
        )
        .unwrap();
        register_codex_mcp_server(&path, "/fixture/new/symforge").unwrap();
        let doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let server = &doc["mcp_servers"]["symforge"];
        assert!(server.get("command").is_none(), "{server}");
        assert!(server.get("args").is_none(), "{server}");
        assert_eq!(server["url"].as_str(), Some("http://127.0.0.1:9/mcp"));
        assert_eq!(server["required"].as_bool(), Some(true));
    }

    fn json_launch(config: &Value) -> (String, Vec<String>) {
        let entry = &config["mcpServers"]["symforge"];
        let command = entry["command"].as_str().unwrap_or("").to_string();
        let args = entry["args"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        (command, args)
    }

    #[test]
    fn json_harnesses_drop_wrapper_args_and_keep_neighbors() {
        let stable = "/fixture/program files/new/symforge";
        let fixture = serde_json::json!({
            "mcpServers": {
                "other": {"command": "other-binary", "args": ["keep-me"]},
                "symforge": {
                    "command": "/fixture/wrapper",
                    "args": ["/fixture/program files/old/symforge"],
                    "env": {"SYMFORGE_SURFACE": "compact", "KEEP_ENV": "sentinel"},
                    "enabled": false,
                    "timeout": 900
                }
            },
            "disabledServers": ["not-symforge"]
        });
        type Registrar = fn(&std::path::Path, &str) -> anyhow::Result<()>;
        let registrars: &[(&str, Registrar)] = &[
            ("claude", register_mcp_server),
            ("gemini", register_gemini_mcp_server),
            ("cursor", register_cursor_mcp_server),
            ("omp", register_omp_mcp_server),
        ];
        for (name, register) in registrars {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("{name}.json"));
            std::fs::write(&path, serde_json::to_string_pretty(&fixture).unwrap()).unwrap();
            register(&path, stable).unwrap();
            let config: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let (command, args) = json_launch(&config);
            assert_eq!(args, Vec::<String>::new(), "{name}: {config}");
            assert_eq!(command, native_command_path(stable), "{name}");
            assert_eq!(
                config["mcpServers"]["symforge"]["env"]["SYMFORGE_SURFACE"].as_str(),
                Some("compact"),
                "{name}"
            );
            assert_eq!(
                config["mcpServers"]["symforge"]["env"]["KEEP_ENV"].as_str(),
                Some("sentinel"),
                "{name}"
            );
            assert_eq!(
                config["mcpServers"]["symforge"]["enabled"].as_bool(),
                Some(false),
                "{name}"
            );
            assert_eq!(
                config["mcpServers"]["other"]["args"][0].as_str(),
                Some("keep-me"),
                "{name}"
            );
            if *name == "omp" {
                assert_eq!(
                    config["disabledServers"][0].as_str(),
                    Some("not-symforge"),
                    "{config}"
                );
            }
            let once = std::fs::read_to_string(&path).unwrap();
            register(&path, stable).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), once, "{name}");
        }

        // Claude Desktop: on Windows the command is the `.cmd` wrapper and
        // `%*` forwards args to the native binary, so args must still be empty.
        let home = tempfile::tempdir().unwrap();
        let desktop_dir = tempfile::tempdir().unwrap();
        let desktop = desktop_dir.path().join("claude_desktop_config.json");
        std::fs::write(&desktop, serde_json::to_string_pretty(&fixture).unwrap()).unwrap();
        register_claude_desktop_mcp_server_with_home(&desktop, stable, home.path()).unwrap();
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&desktop).unwrap()).unwrap();
        let (command, args) = json_launch(&config);
        assert!(args.is_empty(), "desktop args: {args:?} command: {command}");
        assert!(!command.contains("wrapper") && !command.contains("old"));
        if !cfg!(windows) {
            assert_eq!(command, native_command_path(stable));
        }
    }

    /// Grok Bot reads Cursor's global mcp.json. The live box entry is a
    /// smoke-tree command; re-registration onto a stable path must not keep
    /// that command or its wrapper arg. The file under test is a temp copy.
    #[test]
    fn cursor_registration_replaces_smoke_tree_launch_with_stable_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "other": {"command": "keep"},
                    "symforge": {
                        "command": "/fixture/symforge-smoke-1138/target/debug/symforge",
                        "args": ["/fixture/symforge-smoke-1138/target/debug/symforge"],
                        "env": {"KEEP_ENV": "sentinel"}
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let stable = "/usr/local/bin/symforge";
        register_cursor_mcp_server(&path, stable).unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let (command, args) = json_launch(&config);
        assert_eq!(command, native_command_path(stable));
        assert!(args.is_empty(), "{args:?}");
        assert!(!config.to_string().contains("symforge-smoke-"));
        assert_eq!(
            config["mcpServers"]["other"]["command"].as_str(),
            Some("keep")
        );
        assert_eq!(
            config["mcpServers"]["symforge"]["env"]["KEEP_ENV"].as_str(),
            Some("sentinel")
        );
    }

    /// Host-class inventory for update/re-init. Every row uses a temp home.
    /// Windows and WSL path shapes run here even when this process is native
    /// Linux; booting those kernels is a separate gate.
    #[test]
    fn host_class_reinit_repairs_cursor_global_under_injected_home() {
        struct Class {
            name: &'static str,
            wrapper_command: &'static str,
            wrapper_arg: &'static str,
            stable: &'static str,
        }
        let classes = [
            Class {
                name: "windows",
                wrapper_command: r"C:\fixture\wrapper.exe",
                wrapper_arg: r"C:\fixture\program files\old\symforge.exe",
                stable: r"C:\Program Files\nodejs\symforge.exe",
            },
            Class {
                name: "native-linux",
                wrapper_command: "/fixture/wrapper",
                wrapper_arg: "/fixture/program files/old/symforge",
                stable: "/usr/local/bin/symforge",
            },
            Class {
                name: "wsl-guest",
                wrapper_command: r"C:\Users\fixture\AppData\npm\symforge.cmd",
                wrapper_arg: r"C:\Users\fixture\AppData\npm\node_modules\symforge\symforge.exe",
                stable: "/usr/local/bin/symforge",
            },
            Class {
                name: "wsl-mnt-literal",
                wrapper_command: "/mnt/c/fixture/wrapper",
                wrapper_arg: "/mnt/c/fixture/old/symforge.exe",
                stable: "/mnt/c/Users/fixture/.npm-global/bin/symforge",
            },
            Class {
                name: "headless-linux",
                wrapper_command: "/fixture/wrapper",
                wrapper_arg: "/fixture/old/symforge",
                stable: "/usr/local/bin/symforge",
            },
        ];
        for class in classes {
            let home = tempfile::tempdir().unwrap();
            let cursor = home.path().join(".cursor").join("mcp.json");
            std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
            std::fs::write(
                &cursor,
                serde_json::to_string_pretty(&json!({
                    "mcpServers": {
                        "other": {"command": "keep"},
                        "symforge": {
                            "command": class.wrapper_command,
                            "args": [class.wrapper_arg],
                            "env": {"KEEP_ENV": "sentinel"}
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap();
            let paths = InitPaths::from_current_environment(home.path(), home.path());
            assert_eq!(
                paths.cursor_config,
                home.path().join(".cursor").join("mcp.json"),
                "{}",
                class.name
            );
            register_cursor_mcp_server(&cursor, class.stable).unwrap();
            let config: Value =
                serde_json::from_str(&std::fs::read_to_string(&cursor).unwrap()).unwrap();
            let (command, args) = json_launch(&config);
            assert!(args.is_empty(), "{}: {args:?}", class.name);
            assert_eq!(command, native_command_path(class.stable), "{}", class.name);
            assert!(
                !command.contains("wrapper")
                    && !config.to_string().contains("old\\symforge")
                    && !config.to_string().contains("old/symforge"),
                "{}: {config}",
                class.name
            );
            if class.name.starts_with("wsl") {
                assert!(
                    !command.starts_with("C:"),
                    "{} must not invent a Windows drive command: {command}",
                    class.name
                );
            }
            assert_eq!(
                config["mcpServers"]["symforge"]["env"]["KEEP_ENV"].as_str(),
                Some("sentinel"),
                "{}",
                class.name
            );
            assert_eq!(
                config["mcpServers"]["other"]["command"].as_str(),
                Some("keep"),
                "{}",
                class.name
            );
            assert!(cursor.starts_with(home.path()), "{}", class.name);
        }

        // Guest home that already is the Windows mount stays that path.
        // A Linux process does not rewrite it to `C:\Users\...`.
        if !cfg!(windows) {
            let wsl_home = std::path::PathBuf::from("/mnt/c/Users/fixture");
            let paths = InitPaths::from_current_environment(&wsl_home, &wsl_home);
            assert_eq!(
                paths.cursor_config,
                wsl_home.join(".cursor").join("mcp.json")
            );
            assert!(!paths.cursor_config.display().to_string().contains("C:"));
        }
    }

    #[test]
    fn init_refuses_to_register_a_smoke_tree_binary() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let smoke = std::path::PathBuf::from("/fixture/symforge-smoke-1138/symforge");
        let err =
            run_init_with_context(InitClient::Cursor, home.path(), cwd.path(), &smoke).unwrap_err();
        assert!(err.to_string().contains("smoke-tree"), "{err}");
        assert!(!home.path().join(".cursor").join("mcp.json").exists());
    }

    #[test]
    fn json_registration_leaves_http_entries_on_http() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        let original = json!({
            "mcpServers": {
                "symforge": {"type": "http", "url": "http://127.0.0.1:9/mcp", "enabled": true}
            }
        });
        std::fs::write(&path, serde_json::to_string_pretty(&original).unwrap()).unwrap();
        register_cursor_mcp_server(&path, "/usr/bin/symforge").unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(config["mcpServers"]["symforge"].get("command").is_none());
        assert_eq!(
            config["mcpServers"]["symforge"]["url"].as_str(),
            Some("http://127.0.0.1:9/mcp")
        );
    }

    #[test]
    fn json_registration_refuses_non_stdio_args_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        let original = serde_json::to_string_pretty(&json!({
            "mcpServers": {"symforge": {"command": "/fixture/wrapper", "args": ["serve"]}}
        }))
        .unwrap();
        std::fs::write(&path, &original).unwrap();
        let err = register_omp_mcp_server(&path, "/fixture/new/symforge").unwrap_err();
        assert!(err.to_string().contains("serve"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn project_scope_wrapper_args_are_repaired_without_creating_missing_files() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let project = cwd.path().join(".codex").join("config.toml");
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        std::fs::write(
            &project,
            r#"
[mcp_servers.symforge]
command = '/fixture/wrapper'
args = ['/fixture/old/symforge']
required = true
"#,
        )
        .unwrap();
        let cursor = cwd.path().join(".cursor").join("mcp.json");
        std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        std::fs::write(
            &cursor,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "symforge": {
                        "command": "/fixture/wrapper",
                        "args": ["/fixture/old/symforge"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        run_init_with_context(
            InitClient::All,
            home.path(),
            cwd.path(),
            std::path::Path::new("/usr/local/bin/symforge"),
        )
        .unwrap();

        let doc = std::fs::read_to_string(&project)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert!(toml_args(&doc).is_empty(), "{doc}");
        assert_eq!(
            doc["mcp_servers"]["symforge"]["required"].as_bool(),
            Some(true)
        );
        let cursor_config: Value =
            serde_json::from_str(&std::fs::read_to_string(&cursor).unwrap()).unwrap();
        let (command, args) = json_launch(&cursor_config);
        assert_eq!(command, native_command_path("/usr/local/bin/symforge"));
        assert!(args.is_empty(), "{args:?}");
        // `all` does not invent a project file for a harness that has none.
        assert!(!cwd.path().join(".gemini").join("settings.json").exists());
        assert!(!cwd.path().join(".omp").join("mcp.json").exists());
        // User Cursor config is not created when Cursor is not installed.
        assert!(!home.path().join(".cursor").join("mcp.json").exists());
    }

    #[test]
    fn grok_registration_clears_wrapper_args_and_leaves_http_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[mcp_servers.other]
command = "other.exe"

[mcp_servers.symforge]
command = '/fixture/wrapper'
args = ['/fixture/old/symforge']
enabled = false
custom = "keep"
"#,
        )
        .unwrap();
        register_grok_mcp_server(&path, "/usr/local/bin/symforge").unwrap();
        let doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert!(toml_args(&doc).is_empty(), "{doc}");
        assert_eq!(
            doc["mcp_servers"]["other"]["command"].as_str(),
            Some("other.exe")
        );
        assert_eq!(
            doc["mcp_servers"]["symforge"]["custom"].as_str(),
            Some("keep")
        );

        std::fs::write(
            &path,
            r#"
[mcp_servers.symforge]
url = 'http://127.0.0.1:9/mcp'
"#,
        )
        .unwrap();
        register_grok_mcp_server(&path, "/usr/local/bin/symforge").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let doc = text.parse::<DocumentMut>().unwrap();
        assert!(
            doc["mcp_servers"]["symforge"].get("command").is_none(),
            "{text}"
        );
        assert_eq!(
            doc["mcp_servers"]["symforge"]["url"].as_str(),
            Some("http://127.0.0.1:9/mcp")
        );
    }

    #[test]
    fn grok_registration_keeps_a_disabled_flag_and_defaults_it_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[mcp_servers.symforge]\ncommand = '/old/symforge'\nenabled = false\n",
        )
        .unwrap();
        register_grok_mcp_server(&path, "/usr/local/bin/symforge").unwrap();
        let doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let entry = &doc["mcp_servers"]["symforge"];
        assert_eq!(entry["enabled"].as_bool(), Some(false), "{doc}");
        assert_eq!(
            entry["command"].as_str(),
            Some(native_command_path("/usr/local/bin/symforge").as_str()),
            "the rest of the entry is still repaired"
        );
        assert_eq!(entry["env"]["RUST_LOG"].as_str(), Some("off"));

        std::fs::write(&path, "[mcp_servers.symforge]\ncommand = '/old/symforge'\n").unwrap();
        register_grok_mcp_server(&path, "/usr/local/bin/symforge").unwrap();
        let doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            doc["mcp_servers"]["symforge"]["enabled"].as_bool(),
            Some(true)
        );
    }

    #[test]
    fn test_codex_guidance_is_task_map_block() {
        let block = guidance_block(InitSurface::Full);
        assert!(
            block.contains("| Task | Call |"),
            "codex guidance should carry the task-to-tool map: {block}"
        );
        assert!(
            block.contains("Raw reads (`get_file_content`/Read) remain correct"),
            "codex guidance should keep the raw-read fallback rule: {block}"
        );
        assert!(
            !block.contains("## Agent Directives: Mechanical Overrides")
                && !block.contains("## Tooling Preference"),
            "removed sections must not ship again: {block}"
        );
    }

    #[test]
    fn test_guidance_block_markers_are_bare_lines() {
        let block = guidance_block(InitSurface::Code);
        assert!(
            block.starts_with("<!-- SYMFORGE START -->\n"),
            "start marker must be alone on the first line: {block}"
        );
        assert!(
            block.ends_with("\n<!-- SYMFORGE END -->"),
            "end marker must be alone on the last line: {block}"
        );
        assert!(
            !block.contains("____"),
            "no stray text may fuse onto the markers: {block}"
        );
    }

    #[test]
    fn test_upsert_markdown_block_is_idempotent() {
        let block = guidance_block(InitSurface::Code);
        let existing = format!("# Host file\n\nHost sections stay untouched.\n\n{block}\n");
        assert_eq!(
            upsert_markdown_block(&existing, &block),
            existing,
            "re-running the upsert on an up-to-date file must be a no-op"
        );
    }

    #[test]
    fn test_desktop_registration_rejects_temporary_binary_even_with_legacy_home_binary() {
        let home = tempfile::tempdir().unwrap();
        let home_bin_dir = home.path().join(".symforge").join("bin");
        std::fs::create_dir_all(&home_bin_dir).unwrap();
        let legacy_home_binary = home_bin_dir.join(if cfg!(windows) {
            "symforge.exe"
        } else {
            "symforge"
        });
        std::fs::write(&legacy_home_binary, "stable").unwrap();

        let temp = tempfile::tempdir().unwrap();
        let temp_binary = temp.path().join(if cfg!(windows) {
            "symforge.exe"
        } else {
            "symforge"
        });
        std::fs::write(&temp_binary, "transient").unwrap();

        let error = desktop_binary_for_registration(&temp_binary, home.path()).unwrap_err();
        assert!(
            error.to_string().contains("npm install -g symforge"),
            "temporary binary error should point to the passive global npm install: {error}"
        );
    }

    #[test]
    fn test_desktop_registration_rejects_temporary_binary_without_home_install() {
        let home = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let temp_binary = temp.path().join(if cfg!(windows) {
            "symforge.exe"
        } else {
            "symforge"
        });
        std::fs::write(&temp_binary, "transient").unwrap();

        let error = desktop_binary_for_registration(&temp_binary, home.path()).unwrap_err();
        assert!(
            error.to_string().contains("temporary"),
            "error should explain that desktop config cannot point at temp paths: {error}"
        );
    }

    #[test]
    fn test_codex_registration_rejects_temporary_binary() {
        let home = tempfile::tempdir().unwrap();
        let working_dir = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let temp_binary = temp.path().join(if cfg!(windows) {
            "symforge.exe"
        } else {
            "symforge"
        });
        std::fs::write(&temp_binary, "transient").unwrap();

        let error = run_init_with_context(
            InitClient::Codex,
            home.path(),
            working_dir.path(),
            &temp_binary,
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("temporary"),
            "Codex init should reject temporary binaries: {error}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_claude_desktop_registration_writes_wrapper_into_config_dir() {
        let home = tempfile::tempdir().unwrap();
        let stable_bin_dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("symforge-init-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&stable_bin_dir);
        std::fs::create_dir_all(&stable_bin_dir).unwrap();
        let home_binary = stable_bin_dir.join("symforge.exe");
        std::fs::write(&home_binary, "stable").unwrap();

        let config_dir = tempfile::tempdir().unwrap();
        let config_path = config_dir.path().join("claude_desktop_config.json");
        register_claude_desktop_mcp_server_with_home(
            &config_path,
            &home_binary.display().to_string(),
            home.path(),
        )
        .unwrap();

        let content = std::fs::read_to_string(&config_path).unwrap();
        let config: Value = serde_json::from_str(&content).unwrap();
        let command = config["mcpServers"]["symforge"]["command"]
            .as_str()
            .unwrap();

        // The wrapper lives in the DESKTOP CONFIG DIR (survives npm package
        // swaps), never next to the npm binary (npm wipes that dir on every
        // update, which orphaned the registered command).
        let wrapper = config_dir.path().join("symforge-desktop.cmd");
        assert_eq!(
            normalize_exe_path_for_test(command),
            normalize_exe_path_for_test(&wrapper.display().to_string()),
            "Claude Desktop command must point at the wrapper in the config dir"
        );
        assert!(
            !stable_bin_dir.join("symforge-desktop.cmd").exists(),
            "no wrapper may be written next to the binary (npm wipes that dir)"
        );
        let script = std::fs::read_to_string(&wrapper).unwrap();
        assert!(
            script.contains(&home_binary.display().to_string()),
            "wrapper must launch the binary by absolute path: {script}"
        );
        let _ = std::fs::remove_dir_all(&stable_bin_dir);
    }

    #[cfg(windows)]
    fn normalize_exe_path_for_test(path: &str) -> String {
        path.replace('/', "\\").to_ascii_lowercase()
    }

    // `symforge init --client cursor` registers symforge in Cursor's GLOBAL
    // mcp.json, which every window reads. It must carry no workspace: a literal
    // path pins every window to one repo, and `${workspaceFolder}` means the
    // folder holding `.cursor/mcp.json`, i.e. the home directory here.
    #[test]
    fn test_cursor_registration_writes_no_workspace() {
        let config_dir = tempfile::tempdir().unwrap();
        let config_path = config_dir.path().join("mcp.json");
        let binary = if cfg!(windows) {
            r"C:\bin\symforge.exe"
        } else {
            "/usr/bin/symforge"
        };
        register_cursor_mcp_server(&config_path, binary).unwrap();

        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        let server = &config["mcpServers"]["symforge"];
        assert!(
            server["command"].as_str().is_some_and(|c| !c.is_empty()),
            "cursor server must carry a command: {server}"
        );
        assert!(server["args"].is_array(), "cursor server must carry args");
        let env = server["env"]
            .as_object()
            .expect("cursor env must be a proven object, not absent");
        assert_eq!(
            env.get("SYMFORGE_SURFACE").and_then(Value::as_str),
            Some("code"),
            "cursor env must pin the code surface: {server}"
        );
        assert!(
            !env.contains_key(crate::discovery::WORKSPACE_ROOT_ENV),
            "the global Cursor config must not carry a workspace root: {server}"
        );
        assert!(
            server.get("cwd").is_none(),
            "Cursor documents no cwd field, so none may be written: {server}"
        );
    }

    /// Register Claude Desktop over an entry with this env, launched by a wrapper
    /// that `cd`s to `wrapper_cd`. Returns the new env and wrapper.
    fn desktop_registration(env: Value, wrapper_cd: &str) -> (Value, String) {
        let home = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let config_path = config_dir.path().join("claude_desktop_config.json");
        let wrapper_path = config_dir.path().join("symforge-desktop.cmd");
        std::fs::write(
            &wrapper_path,
            format!("@echo off\r\ncd /d \"{wrapper_cd}\"\r\n\"C:\\old\\symforge.exe\" %*\r\n"),
        )
        .unwrap();
        let existing = json!({ "command": wrapper_path, "args": [], "env": env });
        std::fs::write(
            &config_path,
            json!({ "mcpServers": { "symforge": existing } }).to_string(),
        )
        .unwrap();
        let binary = if cfg!(windows) {
            r"C:\bin\symforge.exe"
        } else {
            "/usr/bin/symforge"
        };
        register_claude_desktop_mcp_server_with_home(&config_path, binary, home.path()).unwrap();

        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        let wrapper = std::fs::read_to_string(&wrapper_path).unwrap();
        (config["mcpServers"]["symforge"]["env"].clone(), wrapper)
    }

    // The desktop app hands this one global entry to every Code session, and an
    // env root outranks the session's own folder. The tests run inside a git
    // checkout, so an init that still records its launch folder fails here.
    #[test]
    fn test_desktop_registration_writes_surface_and_no_workspace() {
        let (env, wrapper) = desktop_registration(json!({}), r"C:\repo");
        assert_eq!(env, json!({ "SYMFORGE_SURFACE": "code" }));
        if cfg!(windows) {
            assert!(
                wrapper.contains("cd /d \"%USERPROFILE%\""),
                "wrapper must start in the writable home folder: {wrapper}"
            );
        }
    }

    #[test]
    fn test_desktop_reregistration_removes_the_root_an_earlier_init_pinned() {
        // Inits since 10.6.1 wrote a canonical root. Earlier ones wrote a plain
        // root and the same path into the wrapper, where a newer init run in
        // that folder later replaced it with the canonical form.
        for (root, wrapper_cd) in [
            (r"\\?\C:\repo", "%USERPROFILE%"),
            (r"C:\repo", r"C:\repo"),
            (r"C:\repo", r"\\?\C:\repo"),
            (r"\\server\share\repo", r"\\?\UNC\server\share\repo"),
        ] {
            let env = json!({
                "SYMFORGE_SURFACE": "compact",
                "SYMFORGE_WORKSPACE_ROOT": root
            });
            let (env, _) = desktop_registration(env, wrapper_cd);
            assert_eq!(env, json!({ "SYMFORGE_SURFACE": "compact" }), "{root}");
        }
    }

    // A plain pin is recognized only by the wrapper beside it, so a config that
    // cannot be saved must leave that wrapper for the next run.
    #[cfg(windows)]
    #[test]
    fn test_desktop_reregistration_keeps_the_wrapper_when_the_config_is_locked() {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 1;
        let home = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let config_path = config_dir.path().join("claude_desktop_config.json");
        let wrapper_path = config_dir.path().join("symforge-desktop.cmd");
        let old_wrapper = "@echo off\r\ncd /d \"C:\\repo\"\r\n\"C:\\old\\symforge.exe\" %*\r\n";
        std::fs::write(&wrapper_path, old_wrapper).unwrap();
        let entry = json!({
            "command": wrapper_path,
            "args": [],
            "env": { "SYMFORGE_WORKSPACE_ROOT": r"C:\repo" }
        });
        std::fs::write(
            &config_path,
            json!({ "mcpServers": { "symforge": entry } }).to_string(),
        )
        .unwrap();
        let binary = r"C:\bin\symforge.exe";

        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&config_path)
            .unwrap();
        register_claude_desktop_mcp_server_with_home(&config_path, binary, home.path())
            .expect_err("a locked config cannot be saved");
        assert_eq!(std::fs::read_to_string(&wrapper_path).unwrap(), old_wrapper);
        drop(lock);

        register_claude_desktop_mcp_server_with_home(&config_path, binary, home.path()).unwrap();
        let config = std::fs::read_to_string(&config_path).unwrap();
        assert!(!config.contains("SYMFORGE_WORKSPACE_ROOT"), "{config}");
    }

    // cmd.exe reads a script in the console code page and expands `%`, so a user
    // name such as `Žan` or a `%` in the path used to break the launch.
    #[cfg(windows)]
    #[test]
    fn test_desktop_wrapper_launches_a_binary_in_an_unusual_folder() {
        let root = tempfile::tempdir().unwrap();
        for folder in [
            "plain",
            "with space",
            "Žan Čuš",
            "日本",
            "a%b",
            "a%TEMP%b",
            "a&b(c)^d!",
        ] {
            let dir = root.path().join(folder);
            std::fs::create_dir(&dir).unwrap();
            let binary = dir.join("symforge.exe");
            std::fs::copy(r"C:\Windows\System32\hostname.exe", &binary).unwrap();
            let wrapper = root.path().join("symforge-desktop.cmd");
            create_desktop_wrapper_windows(&binary.display().to_string(), &wrapper).unwrap();

            let output = crate::process_util::hidden_command(&wrapper)
                .output()
                .unwrap();
            let expected = crate::process_util::hidden_command("hostname")
                .output()
                .unwrap();
            assert_eq!(output.stdout, expected.stdout, "{folder}: {output:?}");
        }
    }

    // A directory squatting on the wrapper path makes the wrapper unwritable.
    #[cfg(windows)]
    #[test]
    fn test_desktop_registration_leaves_the_config_when_the_wrapper_fails() {
        let home = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let config_path = config_dir.path().join("claude_desktop_config.json");
        std::fs::create_dir(config_dir.path().join("symforge-desktop.cmd")).unwrap();
        let old_config = r#"{"mcpServers":{"other":{"command":"x"}}}"#;
        std::fs::write(&config_path, old_config).unwrap();

        register_claude_desktop_mcp_server_with_home(
            &config_path,
            r"C:\bin\symforge.exe",
            home.path(),
        )
        .expect_err("the wrapper cannot be written");
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), old_config);
    }

    #[test]
    fn test_desktop_reregistration_keeps_a_user_set_root() {
        for root in [r"C:\user\chosen", "/user/chosen"] {
            let env = json!({ "SYMFORGE_WORKSPACE_ROOT": root });
            let (env, _) = desktop_registration(env, r"C:\repo");
            assert_eq!(env["SYMFORGE_WORKSPACE_ROOT"].as_str(), Some(root));
        }
    }

    #[test]
    fn test_gemini_guidance_is_task_map_block() {
        let block = guidance_block(InitSurface::Full);
        assert!(
            block.contains("| Task | Call |"),
            "gemini guidance should carry the task-to-tool map: {block}"
        );
        assert!(
            block.contains("validate_file_syntax"),
            "gemini guidance should mention config validation inside SymForge: {block}"
        );
    }

    #[test]
    fn test_kilo_guidance_is_task_map_block() {
        let block = guidance_block(InitSurface::Full);
        assert!(
            block.contains("| Task | Call |"),
            "kilo guidance should carry the task-to-tool map: {block}"
        );
        assert!(
            block.contains("`edit_plan`, then `replace_symbol_body`"),
            "kilo guidance should route symbol edits through edit_plan first: {block}"
        );
    }

    #[test]
    fn test_gemini_registration_creates_config() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        register_gemini_mcp_server(&settings_path, "/usr/bin/symforge").unwrap();
        let content = std::fs::read_to_string(&settings_path).unwrap();
        let config: Value = serde_json::from_str(&content).unwrap();
        assert!(config["mcpServers"]["symforge"]["command"].is_string());
    }

    #[test]
    fn test_gemini_registration_includes_trust() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        register_gemini_mcp_server(&settings_path, "/usr/bin/symforge").unwrap();
        let content = std::fs::read_to_string(&settings_path).unwrap();
        let config: Value = serde_json::from_str(&content).unwrap();
        assert_eq!(
            config["mcpServers"]["symforge"]["trust"],
            json!(true),
            "symforge server must have trust: true"
        );
    }

    #[test]
    fn test_gemini_registration_does_not_seed_a_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        register_gemini_mcp_server(&settings_path, "/usr/bin/symforge").unwrap();
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(
            config["mcpServers"]["symforge"].get("timeout").is_none(),
            "a seeded timeout can only shorten Gemini's 600000 ms default"
        );
    }

    #[test]
    fn test_gemini_reregistration_preserves_user_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"mcpServers":{"symforge":{"command":"/old","timeout":900000}}}"#,
        )
        .unwrap();
        register_gemini_mcp_server(&settings_path, "/usr/bin/symforge").unwrap();
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(
            config["mcpServers"]["symforge"]["timeout"],
            json!(900000),
            "a user-set Gemini timeout must survive re-registration"
        );
    }

    #[test]
    fn test_gemini_reregistration_removes_the_old_seeded_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"mcpServers":{"symforge":{"command":"/old","timeout":120000}}}"#,
        )
        .unwrap();
        register_gemini_mcp_server(&settings_path, "/usr/bin/symforge").unwrap();
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(
            config["mcpServers"]["symforge"].get("timeout").is_none(),
            "the 120000 ms an earlier init seeded shortens Gemini's default and must go"
        );
    }

    #[test]
    fn test_gemini_registration_no_allowed_tools_key() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        register_gemini_mcp_server(&settings_path, "/usr/bin/symforge").unwrap();
        let content = std::fs::read_to_string(&settings_path).unwrap();
        let config: Value = serde_json::from_str(&content).unwrap();
        assert!(
            config.get("allowedTools").is_none(),
            "Gemini config must not include allowedTools (Claude-only concept)"
        );
    }

    #[test]
    fn test_gemini_registration_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        register_gemini_mcp_server(&settings_path, "/usr/bin/symforge").unwrap();
        let first = std::fs::read_to_string(&settings_path).unwrap();
        register_gemini_mcp_server(&settings_path, "/usr/bin/symforge").unwrap();
        let second = std::fs::read_to_string(&settings_path).unwrap();
        assert_eq!(
            first, second,
            "running registration twice must produce identical output"
        );
    }

    #[test]
    fn test_gemini_folder_trust_enabled_defaults_false_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        assert!(
            !gemini_folder_trust_enabled(&settings_path).unwrap(),
            "missing settings should not claim Gemini folder trust is enabled"
        );
    }

    #[test]
    fn test_gemini_folder_trust_enabled_reads_true_flag() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&json!({
                "security": { "folderTrust": { "enabled": true } }
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(
            gemini_folder_trust_enabled(&settings_path).unwrap(),
            "explicit folder trust flag should be honored"
        );
    }

    #[test]
    fn test_gemini_workspace_is_trusted_for_exact_folder_rule() {
        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().join("workspace");
        std::fs::create_dir_all(&working_dir).unwrap();
        let trusted_folders_path = dir.path().join("trustedFolders.json");
        std::fs::write(
            &trusted_folders_path,
            serde_json::to_string_pretty(&json!({
                working_dir.to_string_lossy().to_string(): "TRUST_FOLDER"
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(
            gemini_workspace_is_trusted(&trusted_folders_path, &working_dir).unwrap(),
            "exact TRUST_FOLDER rule should trust the current workspace"
        );
    }

    #[test]
    fn test_gemini_workspace_is_trusted_for_trust_parent_rule() {
        let dir = tempfile::tempdir().unwrap();
        let projects_dir = dir.path().join("projects");
        let trusted_rule_dir = projects_dir.join("seed-project");
        let working_dir = projects_dir.join("active-project");
        std::fs::create_dir_all(&trusted_rule_dir).unwrap();
        std::fs::create_dir_all(&working_dir).unwrap();
        let trusted_folders_path = dir.path().join("trustedFolders.json");
        std::fs::write(
            &trusted_folders_path,
            serde_json::to_string_pretty(&json!({
                trusted_rule_dir.to_string_lossy().to_string(): "TRUST_PARENT"
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(
            gemini_workspace_is_trusted(&trusted_folders_path, &working_dir).unwrap(),
            "TRUST_PARENT should trust sibling workspaces under the same parent"
        );
    }

    #[test]
    fn test_gemini_workspace_is_trusted_prefers_more_specific_do_not_trust_rule() {
        let dir = tempfile::tempdir().unwrap();
        let projects_dir = dir.path().join("projects");
        let trusted_rule_dir = projects_dir.join("seed-project");
        let working_dir = projects_dir.join("active-project");
        std::fs::create_dir_all(&trusted_rule_dir).unwrap();
        std::fs::create_dir_all(&working_dir).unwrap();
        let trusted_folders_path = dir.path().join("trustedFolders.json");
        std::fs::write(
            &trusted_folders_path,
            serde_json::to_string_pretty(&json!({
                trusted_rule_dir.to_string_lossy().to_string(): "TRUST_PARENT",
                working_dir.to_string_lossy().to_string(): "DO_NOT_TRUST"
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(
            !gemini_workspace_is_trusted(&trusted_folders_path, &working_dir).unwrap(),
            "a more specific DO_NOT_TRUST rule should override inherited parent trust"
        );
    }

    #[test]
    fn test_gemini_workspace_trust_warning_reports_untrusted_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().join("workspace");
        std::fs::create_dir_all(&working_dir).unwrap();
        let settings_path = dir.path().join("settings.json");
        let trusted_folders_path = dir.path().join("trustedFolders.json");
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&json!({
                "security": { "folderTrust": { "enabled": true } }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &trusted_folders_path,
            serde_json::to_string_pretty(&json!({
                dir.path().join("elsewhere").to_string_lossy().to_string(): "TRUST_FOLDER"
            }))
            .unwrap(),
        )
        .unwrap();

        let warning =
            gemini_workspace_trust_warning(&settings_path, &trusted_folders_path, &working_dir)
                .unwrap()
                .expect("warning should be emitted for an untrusted workspace");
        assert!(
            warning.contains("Gemini folder trust is enabled"),
            "warning should explain why Gemini MCP will not connect: {warning}"
        );
        assert!(
            warning.contains(&working_dir.display().to_string()),
            "warning should point to the exact workspace path: {warning}"
        );
    }

    #[test]
    fn test_gemini_workspace_trust_warning_suppresses_trusted_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().join("workspace");
        std::fs::create_dir_all(&working_dir).unwrap();
        let settings_path = dir.path().join("settings.json");
        let trusted_folders_path = dir.path().join("trustedFolders.json");
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&json!({
                "security": { "folderTrust": { "enabled": true } }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &trusted_folders_path,
            serde_json::to_string_pretty(&json!({
                working_dir.to_string_lossy().to_string(): "TRUST_FOLDER"
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(
            gemini_workspace_trust_warning(&settings_path, &trusted_folders_path, &working_dir)
                .unwrap()
                .is_none(),
            "trusted workspaces should not produce a Gemini trust warning"
        );
    }

    // ---- surface picker, per-surface guidance, one-copy rule, doctor ----

    fn init_claude(home: &std::path::Path, pick: Option<InitSurface>) -> std::path::PathBuf {
        let cwd = tempfile::tempdir().unwrap();
        let _guard = SurfacePickGuard::set(pick);
        run_init_with_context(
            InitClient::Claude,
            home,
            cwd.path(),
            std::path::Path::new("/usr/local/bin/symforge"),
        )
        .unwrap();
        home.join(".claude.json")
    }

    fn claude_surface_env(config: &std::path::Path) -> String {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(config).unwrap()).unwrap();
        v["mcpServers"]["symforge"]["env"]["SYMFORGE_SURFACE"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn guidance_block_is_rendered_per_surface() {
        let code = guidance_block(InitSurface::Code);
        assert!(code.contains("## SymForge MCP — code mode"));
        for name in [
            "code_search",
            "code_execute",
            "symforge_edit",
            "repo_map",
            "file_context",
            "symbol_context",
            "search_knowledge",
        ] {
            assert!(code.contains(name), "code block must name {name}: {code}");
        }
        assert!(!code.contains("get_repo_map") && !code.contains("both live"));

        let full = guidance_block(InitSurface::Full);
        assert!(full.contains("Direct tools:") && !full.contains("both live"));
        for guidance in [&code, &full] {
            for hint in [
                "index_folder",
                "code_search(query=\"reindex\")",
                "without `project`",
                "reindex",
                "no API fees",
                "add=True",
                "project_id",
            ] {
                assert!(guidance.contains(hint), "missing {hint} in {guidance}");
            }
        }
        // Every tool the full table names must be a registered tool.
        for name in [
            "get_repo_map",
            "get_file_context",
            "search_text",
            "search_symbols",
            "get_symbol",
            "find_references",
            "get_symbol_context",
            "conventions",
            "edit_plan",
            "replace_symbol_body",
            "edit_within_symbol",
            "batch_edit",
            "analyze_file_impact",
            "what_changed",
            "validate_file_syntax",
            "ask",
            "get_file_content",
        ] {
            assert!(
                SYMFORGE_TOOL_NAMES.contains(&format!("mcp__symforge__{name}").as_str()),
                "{name} missing from SYMFORGE_TOOL_NAMES"
            );
            assert!(full.contains(name), "full block must name {name}");
        }

        let compact = guidance_block(InitSurface::Compact);
        assert!(compact.contains("`symforge`") && !compact.contains("code_execute"));
        assert!(compact.contains("reindex") && compact.contains("no API fees"));
        assert!(!compact.contains("index_folder") && !compact.contains("code_search"));
    }

    #[test]
    fn ledger_mcp_2_init_guidance_explains_code_mode_result_and_edit_contract() {
        let guidance = guidance_block(InitSurface::Code);
        for expected in [
            "timeout_ms",
            "30,000",
            "64 host calls",
            "32,000 characters",
            "max_per_file",
            "completeness",
            "Note:",
            "positional",
            "unknown arguments",
            "apply=false",
            "apply=true",
            "if_match",
        ] {
            assert!(
                guidance.contains(expected),
                "init guidance missing {expected}"
            );
        }
    }

    #[test]
    fn ledger_mcp_7_init_installs_the_served_skills_and_references() {
        use rmcp::model::ResourceContents;

        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let _pick = SurfacePickGuard::set(Some(InitSurface::Code));
        run_init_with_context(
            InitClient::Codex,
            home.path(),
            cwd.path(),
            std::path::Path::new(FAKE_BINARY),
        )
        .unwrap();
        let root = home.path().join(".codex").join("skills");
        let catalog = crate::protocol::skills::embedded_catalog();
        for (name, relative) in [
            ("code-mode", "SKILL.md"),
            ("code-mode", "references/patterns.md"),
            ("safe-refactor", "SKILL.md"),
            ("safe-refactor", "references/checklist.md"),
            ("security-review", "SKILL.md"),
            ("triage-debug", "SKILL.md"),
        ] {
            let path = root.join(name).join(relative);
            let local_bytes = std::fs::read(path)
                .unwrap_or_else(|error| panic!("missing {name}/{relative}: {error}"));
            let served = catalog
                .read_resource(&format!("skill://{name}/{relative}"))
                .unwrap()
                .unwrap();
            let ResourceContents::TextResourceContents { text, .. } = &served.contents[0] else {
                panic!("expected a Markdown resource");
            };
            assert_eq!(local_bytes, text.as_bytes());
        }
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 4);
    }

    #[test]
    fn workflow_skill_install_preserves_personal_skill_and_reference() {
        let home = tempfile::tempdir().unwrap();
        let guidance = home.path().join("AGENTS.md");
        let personal_skill = home.path().join("skills/triage-debug/SKILL.md");
        let personal_reference = home.path().join("skills/code-mode/references/patterns.md");
        for path in [&personal_skill, &personal_reference] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "My own file\r\n").unwrap();
        }
        install_workflow_skills(&guidance, InitSurface::Code).unwrap();
        for path in [&personal_skill, &personal_reference] {
            assert_eq!(std::fs::read_to_string(path).unwrap(), "My own file\r\n");
        }
        assert!(home.path().join("skills/code-mode/SKILL.md").is_file());
    }

    #[test]
    fn managed_guidance_refresh_retries_after_a_shared_skill_write_error() {
        let home = tempfile::tempdir().unwrap();
        let guidance = home.path().join("AGENTS.md");
        let claude_dir = home.path().join("claude");
        let claude = claude_dir.join("CLAUDE.md");
        let stale = "Instructions mention <!-- SYMFORGE START --> inline.\n\n<!-- SYMFORGE START -->\n## SymForge MCP — code mode\nlegacy workflow\n<!-- SYMFORGE END -->\n";
        std::fs::write(&guidance, stale).unwrap();
        std::fs::write(&claude_dir, "Cannot write skills under this file").unwrap();
        assert!(refresh_managed_guidance(&guidance, Some(&claude)).is_err());
        assert_eq!(std::fs::read_to_string(&guidance).unwrap(), stale);

        std::fs::remove_file(&claude_dir).unwrap();
        refresh_managed_guidance(&guidance, Some(&claude)).unwrap();
        let text = std::fs::read_to_string(&guidance).unwrap();
        assert!(text.starts_with("Instructions mention <!-- SYMFORGE START --> inline.\n\n"));
        assert!(!text.contains("legacy workflow"));
        assert!(text.contains(SYMFORGE_GUIDANCE_VERSION));
        assert!(claude_dir.join("skills/code-mode/SKILL.md").is_file());
        assert!(!claude.exists());
    }

    #[test]
    fn upsert_is_byte_stable_and_preserves_crlf() {
        let block = guidance_block(InitSurface::Code);
        let lf = upsert_markdown_block("# Host\n", &block);
        assert_eq!(upsert_markdown_block(&lf, &block), lf);

        let crlf_existing = "# Host\r\n\r\nmine\r\n";
        let crlf = upsert_markdown_block(crlf_existing, &block);
        assert!(crlf.starts_with(crlf_existing.trim_end()));
        assert_eq!(crlf.matches('\n').count(), crlf.matches("\r\n").count());
        assert_eq!(upsert_markdown_block(&crlf, &block), crlf);
        // Switching surface keeps the file CRLF-only.
        let switched = upsert_markdown_block(&crlf, &guidance_block(InitSurface::Full));
        assert_eq!(
            switched.matches('\n').count(),
            switched.matches("\r\n").count()
        );
    }

    #[test]
    fn unchanged_guidance_is_not_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        let block = guidance_block(InitSurface::Code);
        upsert_guidance_markdown(&path, &block).unwrap();
        let first = std::fs::read(&path).unwrap();
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        upsert_guidance_markdown(&path, &block).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), first);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
    }

    #[test]
    fn claude_md_importing_agents_md_carries_no_copy() {
        let home = tempfile::tempdir().unwrap();
        let claude_md = home.path().join(".claude").join("CLAUDE.md");
        std::fs::create_dir_all(claude_md.parent().unwrap()).unwrap();
        let stale =
            upsert_markdown_block("@~/.codex/AGENTS.md\n", &guidance_block(InitSurface::Full));
        std::fs::write(&claude_md, &stale).unwrap();

        init_claude(home.path(), None);

        assert_eq!(
            std::fs::read_to_string(&claude_md).unwrap(),
            "@~/.codex/AGENTS.md\n"
        );
        let agents = std::fs::read_to_string(home.path().join(".codex").join("AGENTS.md")).unwrap();
        assert_eq!(agents.matches(SYMFORGE_GUIDANCE_START).count(), 1);
        assert!(agents.contains("code mode"));
    }

    #[test]
    fn claude_md_without_import_keeps_its_own_block() {
        let home = tempfile::tempdir().unwrap();
        init_claude(home.path(), None);
        let claude_md =
            std::fs::read_to_string(home.path().join(".claude").join("CLAUDE.md")).unwrap();
        assert!(claude_md.contains("## SymForge MCP — code mode"));
    }

    #[test]
    fn surface_menu_reads_choices() {
        let ask = |input: &str| read_surface_choice(&mut input.as_bytes(), &mut Vec::new());
        assert_eq!(ask("\n"), InitSurface::Code);
        assert_eq!(ask(""), InitSurface::Code);
        assert_eq!(ask("2\n"), InitSurface::Full);
        assert_eq!(ask("nope\n3\n"), InitSurface::Compact);
    }

    #[test]
    fn non_interactive_keeps_existing_surface_else_code() {
        let fresh = tempfile::tempdir().unwrap();
        let config = init_claude(fresh.path(), None);
        assert_eq!(claude_surface_env(&config), "code");

        let kept = tempfile::tempdir().unwrap();
        std::fs::write(
            kept.path().join(".claude.json"),
            r#"{"mcpServers":{"symforge":{"env":{"SYMFORGE_SURFACE":"full"}}}}"#,
        )
        .unwrap();
        let config = init_claude(kept.path(), None);
        assert_eq!(claude_surface_env(&config), "full");
        assert!(!kept.path().join(".claude/skills").exists());
        let md = std::fs::read_to_string(kept.path().join(".claude").join("CLAUDE.md")).unwrap();
        assert!(
            md.contains("Direct tools:"),
            "guidance must follow the kept surface"
        );
        let settings =
            std::fs::read_to_string(kept.path().join(".claude").join("settings.json")).unwrap();
        assert!(!settings.contains("hook pre-tool"), "{settings}");
    }

    #[test]
    fn explicit_pick_overwrites_every_surface_env() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(".claude.json"),
            r#"{"mcpServers":{"symforge":{"env":{"SYMFORGE_SURFACE":"full"}}}}"#,
        )
        .unwrap();
        let config = init_claude(home.path(), Some(InitSurface::Compact));
        assert_eq!(claude_surface_env(&config), "compact");
        let md = std::fs::read_to_string(home.path().join(".claude").join("CLAUDE.md")).unwrap();
        assert!(md.contains("compact surface"));
        // And back to Code, which restores the bare hook command.
        let config = init_claude(home.path(), Some(InitSurface::Code));
        assert_eq!(claude_surface_env(&config), "code");
        let settings =
            std::fs::read_to_string(home.path().join(".claude").join("settings.json")).unwrap();
        assert!(!settings.contains("--surface"));

        let codex = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        for pick in [None, Some(InitSurface::Full)] {
            let _guard = SurfacePickGuard::set(pick);
            run_init_with_context(
                InitClient::Codex,
                codex.path(),
                cwd.path(),
                std::path::Path::new("/usr/local/bin/symforge"),
            )
            .unwrap();
            let doc = std::fs::read_to_string(codex.path().join(".codex").join("config.toml"))
                .unwrap()
                .parse::<DocumentMut>()
                .unwrap();
            let expected = if pick.is_some() { "full" } else { "code" };
            assert_eq!(
                doc["mcp_servers"]["symforge"]["env"]["SYMFORGE_SURFACE"].as_str(),
                Some(expected)
            );
        }
    }

    #[test]
    fn doctor_warns_for_agent_tools_the_surface_hides() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("reader.md"),
            "---\nname: reader\ntools: Read, mcp__symforge__search_text, mcp__symforge__code_execute\n---\nbody mentions mcp__symforge__ask\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("ok.md"),
            "---\ntools: mcp__symforge__code_search\n---\n",
        )
        .unwrap();
        let code = unexposed_agent_tool_warnings(dir.path(), InitSurface::Code);
        assert_eq!(code.len(), 1, "{code:?}");
        assert!(code[0].contains("reader.md") && code[0].contains("mcp__symforge__search_text"));
        assert!(!code[0].contains("lists mcp__symforge__code_execute"));
        assert!(
            unexposed_agent_tool_warnings(dir.path(), InitSurface::Full)
                .iter()
                .all(|w| !w.contains("search_text"))
        );
        assert!(
            unexposed_agent_tool_warnings(&dir.path().join("missing"), InitSurface::Code)
                .is_empty()
        );
    }

    #[test]
    fn omp_registration_sets_json_code_output_writes_guidance_and_warns_on_stale_single_underscore_tools()
     {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let agents_dir = home.path().join(".omp").join("agent").join("agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(
            agents_dir.join("stale.md"),
            "---\nname: stale\ntools: read, mcp__symforge_get_file_context, mcp__symforge_code_execute, mcp__symforge_edit\n---\n",
        )
        .unwrap();

        let before_warnings = unexposed_omp_agent_tool_warnings(&agents_dir, InitSurface::Code);
        assert_eq!(before_warnings.len(), 1, "{before_warnings:?}");
        assert!(before_warnings[0].contains("mcp__symforge_get_file_context"));
        assert!(!before_warnings[0].contains("lists mcp__symforge_edit"));

        run_init_with_context(
            InitClient::Omp,
            home.path(),
            cwd.path(),
            std::path::Path::new("/usr/local/bin/symforge"),
        )
        .unwrap();

        let mcp: Value = serde_json::from_str(
            &std::fs::read_to_string(home.path().join(".omp/agent/mcp.json")).unwrap(),
        )
        .unwrap();
        let env = &mcp["mcpServers"]["symforge"]["env"];
        assert_eq!(env["SYMFORGE_SURFACE"].as_str(), Some("code"));
        assert_eq!(env["SYMFORGE_CODE_OUTPUT"].as_str(), Some("json"));

        let agents_md = std::fs::read_to_string(home.path().join(".omp/agent/AGENTS.md")).unwrap();
        assert!(agents_md.contains("## SymForge MCP — code mode"));

        assert!(
            unexposed_omp_agent_tool_warnings(&agents_dir, InitSurface::Code).is_empty(),
            "init must auto-repair stale OMP agent frontmatter tools"
        );
    }

    #[test]
    fn grok_registration_defaults_surface_to_code_and_honors_explicit_surface_pick() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        run_init_with_context(
            InitClient::Grok,
            home.path(),
            cwd.path(),
            std::path::Path::new("/usr/local/bin/symforge"),
        )
        .unwrap();
        let doc = std::fs::read_to_string(home.path().join(".grok/config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            doc["mcp_servers"]["symforge"]["env"]["SYMFORGE_SURFACE"].as_str(),
            Some("code")
        );
        assert!(
            std::fs::read_to_string(home.path().join(".grok/AGENTS.md"))
                .unwrap()
                .contains("## SymForge MCP — code mode")
        );

        let _pick = SurfacePickGuard::set(Some(InitSurface::Full));
        run_init_with_context(
            InitClient::Grok,
            home.path(),
            cwd.path(),
            std::path::Path::new("/usr/local/bin/symforge"),
        )
        .unwrap();
        let doc2 = std::fs::read_to_string(home.path().join(".grok/config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            doc2["mcp_servers"]["symforge"]["env"]["SYMFORGE_SURFACE"].as_str(),
            Some("full")
        );
    }

    #[test]
    fn repair_project_launch_pairs_repairs_kilo_and_opencode_mcp_map_entries() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let kilo_proj = cwd.path().join(".kilo").join("kilo.jsonc");
        std::fs::create_dir_all(kilo_proj.parent().unwrap()).unwrap();
        std::fs::write(
            &kilo_proj,
            r#"{"mcp":{"symforge":{"type":"local","command":["/old/symforge"],"enabled":true,"environment":{"SYMFORGE_SURFACE":"code"}}}}"#,
        )
        .unwrap();
        let oc_proj = cwd.path().join("opencode.json");
        std::fs::write(
            &oc_proj,
            r#"{"mcp":{"symforge":{"type":"local","command":["/old/symforge"],"enabled":true,"environment":{"SYMFORGE_SURFACE":"code"}}}}"#,
        )
        .unwrap();

        run_init_with_context(
            InitClient::All,
            home.path(),
            cwd.path(),
            std::path::Path::new("/usr/local/bin/symforge"),
        )
        .unwrap();

        let expected = native_command_path("/usr/local/bin/symforge");
        for path in [&kilo_proj, &oc_proj] {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(
                v["mcp"]["symforge"]["command"][0].as_str(),
                Some(expected.as_str())
            );
        }
    }

    #[test]
    fn proper_existing_configs_are_left_byte_untouched_while_wrong_configs_are_corrected() {
        let dir = tempfile::tempdir().unwrap();
        let bin = native_command_path("/usr/local/bin/symforge");

        // 1. Custom 4-space formatted OMP config that is ALREADY proper must stay byte-exact!
        let omp_path = dir.path().join("omp.json");
        let custom_proper_omp = format!(
            "{{\n    \"mcpServers\": {{\n        \"symforge\": {{\n            \"command\": {},\n            \"args\": [],\n            \"env\": {{\n                \"SYMFORGE_SURFACE\": \"code\",\n                \"SYMFORGE_CODE_OUTPUT\": \"json\"\n            }}\n        }}\n    }}\n}}\n",
            serde_json::to_string(&bin).unwrap()
        );
        std::fs::write(&omp_path, &custom_proper_omp).unwrap();
        assert_eq!(
            sync_omp_mcp_server(&omp_path, "/usr/local/bin/symforge").unwrap(),
            ConfigSync::Unchanged
        );
        assert_eq!(
            std::fs::read_to_string(&omp_path).unwrap(),
            custom_proper_omp,
            "already-proper custom-indented JSON must not be reformatted"
        );

        // 2. Wrong OMP config (`npx -y symforge`, invalid surface `"codemode"`, wrong `SYMFORGE_CODE_OUTPUT: "lean"`) is corrected!
        std::fs::write(
            &omp_path,
            r#"{"mcpServers":{"symforge":{"command":"npx","args":["-y","symforge"],"env":{"SYMFORGE_SURFACE":"codemode","SYMFORGE_CODE_OUTPUT":"lean"}}}}"#,
        )
        .unwrap();
        assert_eq!(
            sync_omp_mcp_server(&omp_path, "/usr/local/bin/symforge").unwrap(),
            ConfigSync::Corrected
        );
        let fixed: Value =
            serde_json::from_str(&std::fs::read_to_string(&omp_path).unwrap()).unwrap();
        assert_eq!(
            fixed["mcpServers"]["symforge"]["command"].as_str(),
            Some(bin.as_str())
        );
        assert_eq!(fixed["mcpServers"]["symforge"]["args"], json!([]));
        assert_eq!(
            fixed["mcpServers"]["symforge"]["env"]["SYMFORGE_SURFACE"],
            json!("code")
        );
        assert_eq!(
            fixed["mcpServers"]["symforge"]["env"]["SYMFORGE_CODE_OUTPUT"],
            json!("json")
        );

        // 3. Wrong OpenCode/Kilo config (`type: "stdio"` and invalid surface `""`) is corrected to `type: "local"` + `code`!
        let oc_path = dir.path().join("opencode.json");
        std::fs::write(
            &oc_path,
            r#"{"mcp":{"symforge":{"type":"stdio","command":["npx","-y","symforge"],"enabled":"yes","environment":{"SYMFORGE_SURFACE":""}}}}"#,
        )
        .unwrap();
        assert_eq!(
            sync_kilo_mcp_server(&oc_path, "/usr/local/bin/symforge").unwrap(),
            ConfigSync::Corrected
        );
        let oc_fixed: Value =
            serde_json::from_str(&std::fs::read_to_string(&oc_path).unwrap()).unwrap();
        assert_eq!(oc_fixed["mcp"]["symforge"]["type"], json!("local"));
        assert_eq!(oc_fixed["mcp"]["symforge"]["enabled"], json!(true));
        assert_eq!(oc_fixed["mcp"]["symforge"]["command"], json!([bin]));
        assert_eq!(
            oc_fixed["mcp"]["symforge"]["environment"]["SYMFORGE_SURFACE"],
            json!("code")
        );
        assert_eq!(
            sync_kilo_mcp_server(&oc_path, "/usr/local/bin/symforge").unwrap(),
            ConfigSync::Unchanged
        );
    }

    #[test]
    fn reconcile_agent_symforge_tools_repairs_stale_frontmatter_preserving_readonly_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let reviewer = dir.path().join("code-reviewer.md");
        std::fs::write(
            &reviewer,
            "---\nname: code-reviewer\ntools: read, grep, mcp__symforge_get_file_context, mcp__symforge_search_symbols\n---\nKeep body untouched.\n",
        )
        .unwrap();
        let coder = dir.path().join("rust-pro.md");
        std::fs::write(
            &coder,
            "---\nname: rust-pro\ntools: read, edit, mcp__symforge__get_symbol, mcp__symforge__replace_symbol_body\n---\nCoder body.\n",
        )
        .unwrap();

        let count = reconcile_agent_symforge_tools(dir.path(), true, InitSurface::Code).unwrap();
        assert_eq!(count, 2);

        let rev_after = std::fs::read_to_string(&reviewer).unwrap();
        assert!(
            rev_after.contains(
                "tools: read, grep, mcp__symforge_code_search, mcp__symforge_code_execute, mcp__symforge_status\n"
            ),
            "{rev_after}"
        );
        assert!(
            !rev_after.contains("mcp__symforge_edit"),
            "read-only agent must not gain edit: {rev_after}"
        );
        assert!(rev_after.ends_with("Keep body untouched.\n"));

        let coder_after = std::fs::read_to_string(&coder).unwrap();
        assert!(
            coder_after.contains(
                "tools: read, edit, mcp__symforge_code_search, mcp__symforge_code_execute, mcp__symforge_status, mcp__symforge_edit\n"
            ),
            "{coder_after}"
        );

        // Second run finds proper configuration and leaves every file untouched (0 repaired).
        assert_eq!(
            reconcile_agent_symforge_tools(dir.path(), true, InitSurface::Code).unwrap(),
            0
        );
    }

    #[test]
    fn omp_mcp_sync_repairs_invalid_type_preserves_valid_type_and_disabled_servers() {
        let dir = tempfile::tempdir().unwrap();
        let omp_path = dir.path().join("mcp.json");
        let bin = native_command_path("/usr/local/bin/symforge");
        let bin_json = serde_json::to_string(&bin).unwrap();

        // 1. `"type": "local"` is repaired to `"type": "stdio"`, and `"disabledServers": ["symforge"]` is preserved.
        std::fs::write(
            &omp_path,
            format!(
                r#"{{"disabledServers":["symforge"],"mcpServers":{{"symforge":{{"type":"local","command":{bin_json},"args":[],"env":{{"SYMFORGE_SURFACE":"code","SYMFORGE_CODE_OUTPUT":"json"}}}}}}}}"#
            ),
        )
        .unwrap();
        assert_eq!(
            sync_omp_mcp_server(&omp_path, "/usr/local/bin/symforge").unwrap(),
            ConfigSync::Corrected
        );
        let repaired_text = std::fs::read_to_string(&omp_path).unwrap();
        let repaired: Value = serde_json::from_str(&repaired_text).unwrap();
        assert_eq!(repaired["mcpServers"]["symforge"]["type"], json!("stdio"));
        assert_eq!(repaired["disabledServers"], json!(["symforge"]));

        // 2. Existing config with `"type": "stdio"` and custom indentation remains Unchanged and byte-exact.
        let custom_with_stdio = format!(
            "{{\n    \"disabledServers\": [\n        \"symforge\"\n    ],\n    \"mcpServers\": {{\n        \"symforge\": {{\n            \"type\": \"stdio\",\n            \"command\": {bin_json},\n            \"args\": [],\n            \"env\": {{\n                \"SYMFORGE_SURFACE\": \"code\",\n                \"SYMFORGE_CODE_OUTPUT\": \"json\"\n            }}\n        }}\n    }}\n}}\n"
        );
        std::fs::write(&omp_path, &custom_with_stdio).unwrap();
        assert_eq!(
            sync_omp_mcp_server(&omp_path, "/usr/local/bin/symforge").unwrap(),
            ConfigSync::Unchanged
        );
        assert_eq!(
            std::fs::read_to_string(&omp_path).unwrap(),
            custom_with_stdio
        );

        // 3. Existing config with omitted `"type"` remains Unchanged and byte-exact.
        let custom_without_type = format!(
            "{{\n    \"mcpServers\": {{\n        \"symforge\": {{\n            \"command\": {bin_json},\n            \"args\": [],\n            \"env\": {{\n                \"SYMFORGE_SURFACE\": \"code\",\n                \"SYMFORGE_CODE_OUTPUT\": \"json\"\n            }}\n        }}\n    }}\n}}\n"
        );
        std::fs::write(&omp_path, &custom_without_type).unwrap();
        assert_eq!(
            sync_omp_mcp_server(&omp_path, "/usr/local/bin/symforge").unwrap(),
            ConfigSync::Unchanged
        );
        assert_eq!(
            std::fs::read_to_string(&omp_path).unwrap(),
            custom_without_type
        );
    }

    #[test]
    fn omp_init_syncs_named_profiles_and_repairs_existing_dot_mcp_json_only() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let bin = native_command_path("/usr/local/bin/symforge");

        // Named profile `work` with stale `mcp.json` and stale agent frontmatter, but NO `.mcp.json`.
        let work_agent = home
            .path()
            .join(".omp")
            .join("profiles")
            .join("work")
            .join("agent");
        std::fs::create_dir_all(work_agent.join("agents")).unwrap();
        std::fs::write(
            work_agent.join("mcp.json"),
            r#"{"mcpServers":{"other":{"command":"echo","args":[]},"symforge":{"type":"local","command":"/old/symforge","args":[]}}}"#,
        )
        .unwrap();
        std::fs::write(
            work_agent.join("agents").join("dev.md"),
            "---\nname: dev\ntools: read, edit, mcp__symforge_get_symbol, mcp__symforge_replace_symbol_body\n---\nBody.\n",
        )
        .unwrap();

        // Compatibility `.mcp.json` present in `~/.omp/agent/.mcp.json` and `<cwd>/.omp/.mcp.json`.
        let user_dot_mcp = home.path().join(".omp").join("agent").join(".mcp.json");
        std::fs::create_dir_all(user_dot_mcp.parent().unwrap()).unwrap();
        std::fs::write(
            &user_dot_mcp,
            r#"{"mcpServers":{"symforge":{"type":"local","command":"/old/symforge","args":[]}}}"#,
        )
        .unwrap();
        let proj_dot_mcp = cwd.path().join(".omp").join(".mcp.json");
        std::fs::create_dir_all(proj_dot_mcp.parent().unwrap()).unwrap();
        std::fs::write(
            &proj_dot_mcp,
            r#"{"mcpServers":{"symforge":{"type":"local","command":"/old/symforge","args":[]}}}"#,
        )
        .unwrap();

        run_init_with_context(
            InitClient::Omp,
            home.path(),
            cwd.path(),
            std::path::Path::new("/usr/local/bin/symforge"),
        )
        .unwrap();

        for path in [work_agent.join("mcp.json"), user_dot_mcp, proj_dot_mcp] {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let entry = &v["mcpServers"]["symforge"];
            assert_eq!(entry["type"], json!("stdio"), "{}", path.display());
            assert_eq!(entry["command"], json!(bin), "{}", path.display());
            assert_eq!(entry["env"]["SYMFORGE_SURFACE"], json!("code"));
            assert_eq!(entry["env"]["SYMFORGE_CODE_OUTPUT"], json!("json"));
        }
        assert!(
            std::fs::read_to_string(work_agent.join("AGENTS.md"))
                .unwrap()
                .contains("## SymForge MCP — code mode")
        );
        let dev_after = std::fs::read_to_string(work_agent.join("agents").join("dev.md")).unwrap();
        assert!(
            dev_after.contains("mcp__symforge_code_execute"),
            "{dev_after}"
        );
        assert!(dev_after.contains("mcp__symforge_edit"), "{dev_after}");

        // Absent `.mcp.json` files must never be created from scratch.
        assert!(!work_agent.join(".mcp.json").exists());
        let clean_home = tempfile::tempdir().unwrap();
        let clean_cwd = tempfile::tempdir().unwrap();
        run_init_with_context(
            InitClient::Omp,
            clean_home.path(),
            clean_cwd.path(),
            std::path::Path::new("/usr/local/bin/symforge"),
        )
        .unwrap();
        assert!(!clean_home.path().join(".omp/agent/.mcp.json").exists());
        assert!(!clean_cwd.path().join(".omp/.mcp.json").exists());
        assert!(!clean_cwd.path().join(".omp/mcp.json").exists());

        // `InitClient::All` syncs named profiles even when `mcp.json` lacks `"symforge"`
        // (creating `AGENTS.md`), ignores regular files in `profiles/`, and skips malformed
        // profiles (`[]` or invalid JSON) without aborting subsequent profiles.
        let all_home = tempfile::tempdir().unwrap();
        let all_cwd = tempfile::tempdir().unwrap();
        let profiles_root = all_home.path().join(".omp").join("profiles");
        std::fs::create_dir_all(&profiles_root).unwrap();
        std::fs::write(profiles_root.join("README.txt"), "regular file").unwrap();

        let broken_arr = profiles_root.join("a_broken_array").join("agent");
        std::fs::create_dir_all(&broken_arr).unwrap();
        std::fs::write(broken_arr.join("mcp.json"), "[]").unwrap();

        let broken_syn = profiles_root.join("b_broken_syntax").join("agent");
        std::fs::create_dir_all(&broken_syn).unwrap();
        std::fs::write(broken_syn.join("mcp.json"), "{invalid json").unwrap();

        let fresh_prof = profiles_root.join("z_fresh").join("agent");
        std::fs::create_dir_all(&fresh_prof).unwrap();
        std::fs::write(
            fresh_prof.join("mcp.json"),
            r#"{"mcpServers":{"other":{"command":"echo","args":[]}}}"#,
        )
        .unwrap();

        run_init_with_context(
            InitClient::All,
            all_home.path(),
            all_cwd.path(),
            std::path::Path::new("/usr/local/bin/symforge"),
        )
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(broken_arr.join("mcp.json")).unwrap(),
            "[]"
        );
        assert!(!broken_arr.join("AGENTS.md").exists());
        let fresh_val: Value =
            serde_json::from_str(&std::fs::read_to_string(fresh_prof.join("mcp.json")).unwrap())
                .unwrap();
        assert_eq!(fresh_val["mcpServers"]["symforge"]["command"], json!(bin));
        assert_eq!(
            fresh_val["mcpServers"]["symforge"]["env"]["SYMFORGE_CODE_OUTPUT"],
            json!("json")
        );
        assert!(
            std::fs::read_to_string(fresh_prof.join("AGENTS.md"))
                .unwrap()
                .contains("## SymForge MCP — code mode")
        );
    }

    #[test]
    fn omp_environment_warnings_and_eval_namespaces_yaml_detection() {
        assert!(omp_config_yml_enables_eval_namespaces(
            "mcp.evalNamespaces: true\n"
        ));
        assert!(omp_config_yml_enables_eval_namespaces(
            "mcp:\n  notifications: false\n  evalNamespaces: true # inline comment\n"
        ));
        assert!(omp_config_yml_enables_eval_namespaces(
            "mcp: { evalNamespaces: true }\n"
        ));
        assert!(omp_config_yml_enables_eval_namespaces(
            "mcp:\r\n  evalNamespaces: true\r\n"
        ));
        assert!(omp_config_yml_enables_eval_namespaces(
            "\"mcp\":\n  \"evalNamespaces\": true\n"
        ));
        assert!(!omp_config_yml_enables_eval_namespaces(
            "mcp:\n  evalNamespaces: false\n"
        ));
        assert!(!omp_config_yml_enables_eval_namespaces(
            "mcp:\n  # evalNamespaces: true\n"
        ));
        assert!(!omp_config_yml_enables_eval_namespaces(
            "# mcp.evalNamespaces: true\n"
        ));
        assert!(!omp_config_yml_enables_eval_namespaces(
            "mcp:\n  notifications: true\nother:\n  evalNamespaces: true\n"
        ));
        assert!(!omp_config_yml_enables_eval_namespaces(
            "other:\n  evalNamespaces: true\n"
        ));

        let home = tempfile::tempdir().unwrap();
        let agent_dir = home.path().join(".omp").join("agent");
        let plugins_dir = home.path().join(".omp").join("plugins");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(&plugins_dir).unwrap();

        std::fs::write(
            plugins_dir.join("omp-plugins.lock.json"),
            r#"{"plugins":{"context-mode":{"enabled":true}}}"#,
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("config.yml"),
            "mcp:\n  evalNamespaces: true\n",
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("mcp.json"),
            r#"{"disabledServers":["symforge"],"mcpServers":{"symforge":{"command":"symforge"}}}"#,
        )
        .unwrap();

        let full = omp_environment_warnings(home.path(), &agent_dir, true);
        assert_eq!(full.len(), 3, "{full:?}");
        assert!(full[0].contains("OMP plugin context-mode is enabled"));
        assert!(full[1].contains("mcp.evalNamespaces is true"));
        assert!(full[2].contains("disabledServers"));

        let profile_only = omp_environment_warnings(home.path(), &agent_dir, false);
        assert_eq!(profile_only.len(), 2, "{profile_only:?}");
        assert!(profile_only.iter().all(|w| !w.contains("context-mode")));

        std::fs::write(
            plugins_dir.join("omp-plugins.lock.json"),
            r#"{"plugins":{"context-mode":{"enabled":false}}}"#,
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("config.yml"),
            "mcp:\n  evalNamespaces: false\n",
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("mcp.json"),
            r#"{"disabledServers":["other"],"mcpServers":{"symforge":{"command":"symforge"}}}"#,
        )
        .unwrap();
        assert!(omp_environment_warnings(home.path(), &agent_dir, true).is_empty());
    }
}

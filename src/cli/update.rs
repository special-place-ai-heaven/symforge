//! Explicit npm-managed self-update command.
//!
//! `symforge update` must be safe to run while MCP harness sessions are open,
//! so it never terminates a stdio server and never lets npm write the path the
//! harnesses spawn. It orchestrates:
//!  1. a short circuit: when neither installed package is behind the latest
//!     published version the swap is skipped (verification still runs), so a
//!     newer live binary is never downgraded;
//!  2. a STAGED install: npm installs the new wrapper + OS-native platform
//!     package (`symforge-<os>-<arch>`) into a staging prefix beside the live
//!     install, and the staged binary must report the latest version before the
//!     live tree is touched;
//!  3. the swap: each staged file is renamed over its live counterpart. A
//!     running Windows image refuses replacement but allows a rename, so there
//!     the old binary is moved aside and the new one follows immediately. Live
//!     sessions keep executing from the moved file (Unix keeps the old inode).
//!     Every replaced file keeps a copy until the new binary is verified; a
//!     failed swap, restart, or verification restores them;
//!  4. VERIFIES the resolved `symforge --version` reached the latest published
//!     version — and FAILS LOUDLY (stale nested package, a PATH-shadowing install,
//!     or a WSL Windows-prefix bleed) instead of a hollow success, even when the
//!     npm registry is unreachable (it floors against the running binary's version
//!     and surfaces a launcher that ran but could not resolve a binary);
//!  5. stops ONLY the daemon, right before the swap, and starts it again after it
//!     through the stdio client's own spawn path so the next session finds it warm,
//!     then replays a harness `initialize` against the new binary and fails loudly
//!     if it does not answer;
//!  6. re-registers ONLY the harnesses that already carry a SymForge entry,
//!     running the new binary's `init` from the home directory, never the
//!     caller's cwd; and
//!  7. only AFTER a confirmed re-registration, clears the retired `~/.symforge/bin`
//!     durable-install leftovers. Dead version-registry entries are pruned first.

use anyhow::{Context, bail};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::cli::harness::{AttachEntry, HarnessId, HarnessRegistry, HarnessState, HarnessStatus};
use crate::cli::init::EntryKind;
use crate::daemon::InstalledDaemon;
use crate::domain::ControlStateDir;

/// Hard ceiling on the staging `npm install` so a hung registry fetch can NEVER
/// hang the terminal. The live install is untouched while it runs. A plain
/// const, not config: it only needs to be "longer than a healthy install,
/// shorter than human patience".
const NPM_INSTALL_TIMEOUT: Duration = Duration::from_secs(180);
/// Poll cadence while waiting on the npm child.
const NPM_INSTALL_POLL: Duration = Duration::from_millis(200);
/// How long the new binary gets to answer a replayed harness `initialize`.
const INITIALIZE_VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// The first request every MCP harness sends. It names a protocol revision
/// every SymForge release still serves, so the replay does not depend on the
/// newest one.
const INITIALIZE_REQUEST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"symforge-update-verify","version":"1"}}}"#;

/// Map `(os, arch)` to the npm platform package that ships the native binary.
/// Mirrors `SUPPORTED_TARGETS` in `npm/lib/resolve-binary.js`. `os` is
/// `std::env::consts::OS`, `arch` is `std::env::consts::ARCH`.
fn platform_package_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("windows", "x86_64") => Some("symforge-windows-x64"),
        ("linux", "x86_64") => Some("symforge-linux-x64"),
        ("macos", "aarch64") => Some("symforge-macos-arm64"),
        ("macos", "x86_64") => Some("symforge-macos-x64"),
        _ => None,
    }
}

fn npm_executable_for_os(os: &str) -> &'static str {
    if os == "windows" { "npm.cmd" } else { "npm" }
}

/// The resolved `symforge` launcher name for spawning the freshly-installed
/// binary (`.cmd` shim on Windows, bare name elsewhere).
fn symforge_launcher() -> &'static str {
    if std::env::consts::OS == "windows" {
        "symforge.cmd"
    } else {
        "symforge"
    }
}

/// True for `MAJOR.MINOR.PATCH` with an optional `-prerelease` / `+build`
/// suffix drawn from `[0-9A-Za-z.+-]`. The version comes from a network response
/// and is placed into an npm argument, so anything else is refused. (npm is
/// spawned with argv, never through a shell; this also keeps a value such as
/// `--foo` or a range from being read by npm as something else.)
fn is_strict_semver(version: &str) -> bool {
    let (core, suffix) = match version.find(['-', '+']) {
        Some(i) => (&version[..i], &version[i + 1..]),
        None => (version, "x"),
    };
    let numeric = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| numeric(p))
        && !suffix.is_empty()
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// Build the `npm install` package specs. With a known `version`, the
/// `symforge` wrapper and (when the OS/arch is known) the platform package are
/// both pinned to exactly that version, so npm cannot resolve `latest` from a
/// stale cached registry answer; without one they stay at `@latest`. Naming the
/// platform package explicitly makes npm materialize the new nested binary
/// instead of silently reusing a stale one.
fn install_specs(os: &str, arch: &str, version: Option<&str>) -> Vec<String> {
    let tag = version.unwrap_or("latest");
    let mut specs = vec![format!("symforge@{tag}")];
    if let Some(pkg) = platform_package_for(os, arch) {
        specs.push(format!("{pkg}@{tag}"));
    }
    specs
}

/// Arguments for the staging install. It is a LOCAL install rooted at
/// `staging` (not `-g`), so the layout is `<staging>/node_modules/<pkg>` on
/// every OS and the live global tree is never written by npm.
fn staging_install_args(staging: &Path, specs: &[String]) -> Vec<String> {
    let mut args = vec![
        "install".to_string(),
        "--prefix".to_string(),
        staging.display().to_string(),
        "--no-save".to_string(),
        // Revalidate the registry answer npm holds instead of trusting a recent one.
        "--prefer-online".to_string(),
    ];
    args.extend(specs.iter().cloned());
    args
}

/// File name of the native binary inside a platform package.
fn native_binary_name(os: &str) -> &'static str {
    if os == "windows" {
        "symforge.exe"
    } else {
        "symforge"
    }
}

/// Where npm keeps GLOBAL packages under `prefix`: `<prefix>/node_modules` on
/// Windows, `<prefix>/lib/node_modules` elsewhere.
fn global_modules_dir(prefix: &Path, os: &str) -> PathBuf {
    if os == "windows" {
        prefix.join("node_modules")
    } else {
        prefix.join("lib").join("node_modules")
    }
}

/// The native binary inside `<modules>/<platform package>` — for the live
/// tree, the exact path `symforge init` registers with every harness.
fn native_binary_in(modules: &Path, platform_package: &str, os: &str) -> PathBuf {
    modules
        .join(platform_package)
        .join("bin")
        .join(native_binary_name(os))
}

/// Scratch prefix the new packages install into before the swap: a sibling of
/// the global `node_modules`, so it is on the live install's volume (the swap is
/// a rename, never a copy) and outside every package dir npm manages.
fn update_staging_dir(npm_prefix: &Path) -> PathBuf {
    npm_prefix.join(".symforge-update-staging")
}

/// Where the platform package can live, in the launcher's own `require.resolve`
/// order: nested under the wrapper (what `npm install -g symforge` creates),
/// then beside it (what an explicit `npm install -g symforge-<os>-<arch>` adds).
fn platform_package_dirs(modules: &Path, platform_package: &str) -> [PathBuf; 2] {
    [
        modules
            .join("symforge")
            .join("node_modules")
            .join(platform_package),
        modules.join(platform_package),
    ]
}

/// The platform package dirs the swap must update: every one that exists, the
/// launcher's first choice first, or the top-level one for a fresh install.
fn live_platform_packages(modules: &Path, platform_package: &str) -> Vec<PathBuf> {
    let [nested, top] = platform_package_dirs(modules, platform_package);
    match (nested.is_dir(), top.is_dir()) {
        (true, true) => vec![nested, top],
        (true, false) => vec![nested],
        (false, _) => vec![top],
    }
}

/// Parse a `symforge --version` semver out of arbitrary launcher output. Scans
/// EVERY line (not just the first) so a leading banner/notice on stdout does not
/// hide the version, and accepts the first digit-leading dotted token.
fn parse_symforge_version(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        line.split_whitespace()
            .map(str::trim)
            .find(|tok| tok.contains('.') && tok.chars().next().is_some_and(|c| c.is_ascii_digit()))
            .map(str::to_string)
    })
}

/// Outcome of probing a `symforge --version`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstalledProbe {
    /// The launcher ran and reported this version.
    Version(String),
    /// The launcher RAN but exited non-zero / printed no version — e.g. it could
    /// not resolve a native binary (a stale/missing platform package or the WSL
    /// Windows-prefix trap). Carries a trimmed diagnostic line from stderr.
    LauncherFailed(String),
    /// The launcher could not be executed at all (not on PATH / spawn error).
    Unprobeable,
}

/// Run `<program> --version` and classify the result. Inspects BOTH stdout and
/// the exit status: the npm launcher prints resolve errors to stderr and exits
/// non-zero with empty stdout, which must surface as a loud failure, not a
/// silent "could not probe".
fn probe_version(program: impl AsRef<std::ffi::OsStr>) -> InstalledProbe {
    let output = match crate::process_util::hidden_command(program)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(_) => return InstalledProbe::Unprobeable,
    };
    if let Some(version) = parse_symforge_version(&String::from_utf8_lossy(&output.stdout)) {
        return InstalledProbe::Version(version);
    }
    // Ran but produced no version: surface its own diagnostic.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("launcher produced no version output")
        .to_string();
    InstalledProbe::LauncherFailed(detail)
}

/// Clear a demonstrably-dead sidecar record for the current project (CWD
/// `.symforge`). The sidecar is NOT killed: its pid is the in-process MCP server
/// (killing it would drop the user's editor connection), and a TCP-alive probe
/// does not prove the recorded pid owns the port (recycled-pid hazard). Only a
/// `Dead` record is cleaned, and "cleared" is reported only when a re-read
/// confirms it.
fn clear_dead_sidecar_record() -> Option<String> {
    use crate::sidecar::port_file::{
        SidecarLiveness, cleanup_files, cleanup_stale_descriptors, read_sidecar_status,
    };

    let control_state_dir: ControlStateDir = crate::version_registry::resolve_home()?;
    let project_root = std::env::current_dir().ok();
    let status = read_sidecar_status(&control_state_dir, "127.0.0.1", project_root.as_deref());
    // Task 8: purge stale per-adapter descriptors alongside the legacy files.
    cleanup_stale_descriptors(&control_state_dir, "127.0.0.1");
    if !matches!(status.liveness, SidecarLiveness::Dead) {
        return None;
    }
    cleanup_files(&control_state_dir);
    let after = read_sidecar_status(&control_state_dir, "127.0.0.1", project_root.as_deref());
    if matches!(after.liveness, SidecarLiveness::NoSidecar) {
        Some("cleared a stale sidecar record".to_string())
    } else {
        Some(format!(
            "skipped: clearing a stale sidecar record (it still reads as {})",
            after.liveness.as_str()
        ))
    }
}

/// Resolve the durable-install `bin` directory the same way the rest of SymForge
/// resolves its home: `$SYMFORGE_HOME/bin` when `SYMFORGE_HOME` is set (it is set
/// in the standard MCP server config and routinely points at the SAME default
/// `~/.symforge`), else `~/.symforge/bin`. Returns `None` only when neither is
/// resolvable.
/// Remove the retired durable-install artifacts under the resolved durable `bin`
/// directory (`$SYMFORGE_HOME/bin` when set, else `~/.symforge/bin`) — the only
/// place the retired durable mechanism ever wrote. The real safety invariant is
/// the self-exe guard: it never deletes the binary backing the current process.
/// Callers must only invoke this AFTER clients are re-registered off the orphan.
fn remove_orphan_durable_bin() -> Vec<String> {
    let Some(control_state_dir) = crate::version_registry::resolve_home() else {
        return Vec::new();
    };
    remove_orphan_durable_bin_at(&control_state_dir)
}

fn remove_orphan_durable_bin_at(control_state_dir: &crate::domain::ControlStateDir) -> Vec<String> {
    let bin = control_state_dir.as_path().join("bin");
    let self_exe = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok());

    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for name in [
        "symforge.exe",
        "symforge",
        "symforge.version",
        "symforge-desktop.cmd",
    ] {
        let path = bin.join(name);
        if !path.exists() {
            continue;
        }
        // Never delete the binary backing the running update process.
        if let Some(self_exe) = &self_exe
            && std::fs::canonicalize(&path).ok().as_ref() == Some(self_exe)
        {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed.push(name.to_string()),
            Err(error) => failed.push(format!(
                "skipped: removing retired durable-install leftover {}: {error}",
                path.display()
            )),
        }
    }
    let mut lines = Vec::new();
    if !removed.is_empty() {
        lines.push(format!(
            "removed retired durable-install leftover(s) from {}: {}",
            bin.display(),
            removed.join(", ")
        ));
    }
    lines.extend(failed);
    lines
}

/// What the harness scan found: every registry target's state, plus whether
/// the Grok and Oh My Pi configs (registrable by `init` but not covered by the
/// harness registry) already carry a SymForge entry.
#[derive(Debug, Clone)]
pub(crate) struct HarnessScan {
    statuses: Vec<HarnessStatus>,
    /// What `~/.grok/config.toml` holds for SymForge (`Absent` when it is
    /// missing, unreadable, or does not parse).
    grok_entry: EntryKind,
    /// What `~/.omp/agent/mcp.json` holds for SymForge, same rule.
    omp_entry: EntryKind,
    /// What `~/.gemini/antigravity/mcp_config.json` holds for SymForge.
    antigravity_entry: EntryKind,
    /// What `~/.config/opencode/opencode.json[c]` holds for SymForge.
    opencode_entry: EntryKind,
    /// What `~/.config/kilo/kilo.json[c]` (or `~/.kilocode/mcp.json`) holds for SymForge.
    kilo_user_entry: EntryKind,
    /// What `~/.copilot/mcp-config.json` holds for SymForge.
    copilot_entry: EntryKind,
    /// What `~/.cline/mcp.json` holds for SymForge.
    cline_entry: EntryKind,
    /// Harnesses attached over HTTP: no binary path to repoint.
    http_attached: Vec<HarnessId>,
}

/// One client `update` re-registers: the `init --client` value and the name
/// shown to the user. Non-registry stdio clients are modeled directly here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Target {
    slug: &'static str,
    name: &'static str,
}

impl Target {
    const GROK: Self = Self {
        slug: "grok",
        name: "Grok",
    };
    const OMP: Self = Self {
        slug: "omp",
        name: "Oh My Pi",
    };
    const ANTIGRAVITY: Self = Self {
        slug: "antigravity",
        name: "Antigravity",
    };
    const OPENCODE: Self = Self {
        slug: "opencode",
        name: "OpenCode",
    };
    const KILO_USER: Self = Self {
        slug: "kilo-user",
        name: "Kilo CLI",
    };
    const COPILOT: Self = Self {
        slug: "copilot",
        name: "VS Code portable",
    };
    const CLINE: Self = Self {
        slug: "cline",
        name: "Cline",
    };
}

impl From<HarnessId> for Target {
    fn from(id: HarnessId) -> Self {
        Self {
            slug: id.slug(),
            name: id.display_name(),
        }
    }
}

/// Decide which clients `update` re-registers. Only a client that ALREADY
/// carries a `symforge` entry is touched, so update never creates config for a
/// client the user does not run. Every such client is re-registered on every
/// run, not only after a swap: a command that already runs the live binary
/// says nothing about its hooks, allow lists, env defaults, or guidance (each
/// writer skips a file that is already correct). Kilo Code is excluded: its
/// config is project-local, and update never writes project-local files. A
/// harness attached over HTTP has no binary path to repoint. Returns the
/// targets plus the lines to print.
fn plan_reregistration(scan: &HarnessScan) -> (Vec<Target>, Vec<String>) {
    let mut targets = Vec::new();
    let mut skipped = Vec::new();
    for status in &scan.statuses {
        match &status.state {
            HarnessState::PresentCurrent | HarnessState::PresentStale(_)
                if status.id == HarnessId::KiloCode =>
            {
                skipped.push(format!(
                    "skipped: {} (its config is project-local; run `symforge init --client kilo-code` inside that project)",
                    status.id.display_name()
                ));
            }
            HarnessState::PresentCurrent | HarnessState::PresentStale(_)
                if scan.http_attached.contains(&status.id) =>
            {
                skipped.push(format!(
                    "skipped: {} (it attaches over HTTP; there is no binary path to repoint)",
                    status.id.display_name()
                ));
            }
            HarnessState::PresentCurrent | HarnessState::PresentStale(_) => {
                targets.push(status.id.into());
            }
            // The parse error text is deliberately not echoed: a TOML error
            // quotes the offending line, which can carry a bearer token.
            HarnessState::Malformed(_) => skipped.push(format!(
                "skipped: {} (its config {} does not parse; left untouched)",
                status.id.display_name(),
                status.config_path.display()
            )),
            HarnessState::NotInstalled | HarnessState::Absent => {}
        }
    }
    for (entry, target) in [
        (scan.grok_entry, Target::GROK),
        (scan.omp_entry, Target::OMP),
        (scan.antigravity_entry, Target::ANTIGRAVITY),
        (scan.opencode_entry, Target::OPENCODE),
        (scan.kilo_user_entry, Target::KILO_USER),
        (scan.copilot_entry, Target::COPILOT),
        (scan.cline_entry, Target::CLINE),
    ] {
        match entry {
            EntryKind::Stdio => targets.push(target),
            EntryKind::Remote => skipped.push(format!(
                "skipped: {} (it attaches over HTTP; there is no binary path to repoint)",
                target.name
            )),
            EntryKind::Absent => {}
        }
    }
    (targets, skipped)
}

/// What `symforge update` did, printed at the end (and before a post-swap
/// failure) so every step's outcome is visible — including every step it
/// skipped or could not complete.
#[derive(Debug, Default)]
struct UpdateSummary {
    old_version: String,
    new_version: String,
    swap: SwapState,
    reregistered: Vec<&'static str>,
    daemon: Option<Result<InstalledDaemon, String>>,
    initialize: Option<Result<(), String>>,
    notes: Vec<String>,
}

/// How far the swap got, so the summary never calls a half-swapped install
/// unchanged.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum SwapState {
    #[default]
    NotRun,
    /// Neither installed package was behind the latest published version.
    UpToDate,
    /// The registry was unreachable and npm staged the installed version.
    StagedIsInstalled,
    /// Files were being replaced and the previous ones could not all be put
    /// back.
    Started,
    Swapped,
    /// The swap happened and was undone after a failure.
    RolledBack,
}

impl UpdateSummary {
    fn render(&self) -> String {
        let version = match self.swap {
            SwapState::Swapped => format!("{} -> {}", self.old_version, self.new_version),
            SwapState::UpToDate => {
                format!("{} (already the latest; swap skipped)", self.old_version)
            }
            SwapState::StagedIsInstalled => format!(
                "{} (the registry was unreachable and npm staged this same version; swap skipped)",
                self.old_version
            ),
            SwapState::Started => format!(
                "{} -> {} INCOMPLETE (some files are new, and the previous ones could not all be restored; see the error)",
                self.old_version, self.new_version
            ),
            SwapState::RolledBack => format!(
                "{} (the swap to {} was undone after a failure)",
                self.old_version, self.new_version
            ),
            SwapState::NotRun => format!("{} (unchanged)", self.old_version),
        };
        let reregistered = if self.reregistered.is_empty() {
            "none".to_string()
        } else {
            self.reregistered.join(", ")
        };
        let daemon = match &self.daemon {
            Some(Ok(InstalledDaemon::Running {
                port,
                started: true,
            })) => format!("yes (port {port})"),
            Some(Ok(InstalledDaemon::Running {
                port,
                started: false,
            })) => format!("no, the running daemon already runs this binary (port {port})"),
            Some(Ok(InstalledDaemon::Skipped(why))) => format!("no, skipped ({why})"),
            Some(Err(error)) => format!("no ({error})"),
            None => "no (not attempted)".to_string(),
        };
        let initialize = match &self.initialize {
            Some(Ok(())) => "yes".to_string(),
            Some(Err(error)) => format!("no ({error})"),
            None => "no (not attempted)".to_string(),
        };
        let mut out = format!(
            "symforge update summary:\n  version: {version}\n  re-registered: {reregistered}\n  daemon restarted: {daemon}\n  binary answers initialize: {initialize}"
        );
        for note in &self.notes {
            out.push_str("\n  ");
            out.push_str(note);
        }
        out
    }
}

fn probe_label(probe: &InstalledProbe) -> String {
    match probe {
        InstalledProbe::Version(version) => version.clone(),
        InstalledProbe::LauncherFailed(_) | InstalledProbe::Unprobeable => "unknown".to_string(),
    }
}

/// Side effects of an update, injected so the orchestration is unit-testable
/// without touching npm, the network, the daemon, or the filesystem.
pub(crate) trait UpdateOps {
    /// Sweep the `.old-*` copies swaps kept of the files they replaced. One
    /// still held by a live session is reported as skipped and cleaned on a
    /// later run. Runs only once the binary at the install path is verified:
    /// until then those copies are what a rollback restores. Returns summary
    /// lines.
    fn sweep_stale_staging(&mut self) -> Vec<String>;
    /// The saved-index format of the installed binary; `None` if it does not
    /// say.
    fn index_format(&mut self) -> Option<u32>;
    /// Stop the recorded daemon right before the swap: its records are what the
    /// new binary replaces, and the ownership gate that protects the stop can
    /// still identify it while its binary is in place. Returns a summary line.
    fn stop_daemon(&mut self) -> anyhow::Result<String>;
    /// Stop the connectors of this installation and state home that still run a
    /// version older than `version`: a harness session keeps its connector for
    /// as long as it lives. Returns summary lines.
    fn stop_old_connectors(&mut self, version: &str) -> Vec<String>;
    /// Install `specs` into the staging prefix with `program` (npm). The live
    /// install is not touched. A failed or timed-out install carries the tail
    /// of npm's output.
    fn stage_install(&mut self, program: &str, specs: &[String]) -> anyhow::Result<StageOutcome>;
    /// `--version` of the staged binary.
    fn staged_version(&mut self) -> InstalledProbe;
    /// Rename the staged packages' files over the live ones, keeping a copy of
    /// each replaced file for [`UpdateOps::roll_back`]. Returns summary lines.
    fn swap_staged_into_place(&mut self) -> anyhow::Result<Vec<String>>;
    /// Put back every file the swap replaced. The error names where the
    /// previous files are when any could not be restored.
    fn roll_back(&mut self) -> anyhow::Result<()>;
    /// `version` of the installed `symforge` wrapper package, if readable.
    fn wrapper_version(&mut self) -> Option<String>;
    /// Probe the resolved `symforge --version` after install.
    fn installed_version(&mut self) -> InstalledProbe;
    /// Latest version published to the npm registry, or `None` when offline.
    fn latest_version(&mut self) -> Option<String>;
    /// Prune dead version-registry entries (paths whose binary was deleted while
    /// the drive is online) and clear a demonstrably-dead sidecar record. Runs
    /// UNCONDITIONALLY and early, so a failed update still cleans cruft.
    /// Returns summary lines (empty when nothing was pruned).
    fn prune_registry(&mut self) -> Vec<String>;
    /// Scan the known harness configs.
    fn harness_scan(&mut self) -> HarnessScan;
    /// Re-register one client onto the freshly-installed binary by spawning
    /// the NEW binary's `init`.
    fn reregister(&mut self, target: Target) -> anyhow::Result<()>;
    /// Remove the retired durable-install leftovers ONLY when `reregistered` is
    /// true (otherwise clients still point at the orphan and deleting it would
    /// break them). Registry pruning is handled separately by [`UpdateOps::prune_registry`].
    /// Returns summary lines.
    fn reconcile_durable(&mut self, reregistered: bool) -> Vec<String>;
    /// Detect whether a DIFFERENT install shadows the binary npm just installed
    /// on `$PATH`. Derives "our binary" from the global npm prefix and compares
    /// it to the PATH-first `symforge`. Returns `None` when our install wins, the
    /// prefix is unresolvable, or no shadow exists. This is ADDITIVE to the
    /// reactive stale-version bail: it also fires when the shadow is the SAME
    /// version (which the stale-version check cannot see).
    fn shadow_report(&mut self) -> Option<crate::path_shadow::ShadowReport>;
    /// Set when the update installs into a different prefix than npm's global
    /// one, so a plain `npm install -g` would miss this copy.
    fn prefix_mismatch(&mut self) -> Option<PrefixMismatch> {
        None
    }
    /// `--version` of the binary at the live install path (the one harnesses
    /// spawn), probed directly rather than through the PATH launcher.
    fn live_version(&mut self) -> InstalledProbe;
    /// Make sure a daemon of `version`, running from the live install path, owns
    /// the daemon records; replaces an older recorded daemon. A policy refusal
    /// comes back as [`InstalledDaemon::Skipped`]; an error means a daemon
    /// started from the new binary did not become ready.
    fn restart_daemon(&mut self, version: &str) -> anyhow::Result<InstalledDaemon>;
    /// Replay a harness `initialize` against the live binary over stdio.
    fn verify_initialize(&mut self) -> anyhow::Result<()>;
}

struct RealUpdateOps {
    npm_prefix: PathBuf,
    live_modules: PathBuf,
    staging: PathBuf,
    platform_package: &'static str,
    /// Every installed copy of the platform package, the launcher's first
    /// choice first.
    live_packages: Vec<PathBuf>,
    /// The binary the launcher resolves, which `init` registers everywhere.
    live_binary: PathBuf,
    staged_binary: PathBuf,
    home: PathBuf,
    /// Each file the swap replaced, with the copy kept of its previous version
    /// (`None`: the file is new).
    journal: Vec<(PathBuf, Option<PathBuf>)>,
    /// Set by `run_update` when `npm_prefix` is not npm's own global prefix.
    mismatch: Option<PrefixMismatch>,
    /// Explicit surface pick forwarded to every `init` child (`None`: keep each harness's).
    surface: Option<crate::cli::InitSurface>,
}

impl RealUpdateOps {
    /// `npm_prefix` must be canonical: the paths derived from it are registered
    /// with every harness and compared against the daemon's own path.
    fn new(os: &str, platform_package: &'static str, npm_prefix: PathBuf, home: PathBuf) -> Self {
        let live_modules = global_modules_dir(&npm_prefix, os);
        let staging = update_staging_dir(&npm_prefix);
        let live_packages = live_platform_packages(&live_modules, platform_package);
        Self {
            live_binary: live_packages[0].join("bin").join(native_binary_name(os)),
            staged_binary: native_binary_in(&staging.join("node_modules"), platform_package, os),
            live_packages,
            npm_prefix,
            live_modules,
            staging,
            platform_package,
            home,
            journal: Vec::new(),
            mismatch: None,
            surface: None,
        }
    }
}

impl UpdateOps for RealUpdateOps {
    fn index_format(&mut self) -> Option<u32> {
        let output = crate::process_util::hidden_command(&self.live_binary)
            .arg("index-format")
            .stdin(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        String::from_utf8_lossy(&output.stdout).trim().parse().ok()
    }

    fn sweep_stale_staging(&mut self) -> Vec<String> {
        let aside = stale_staging_dir(&self.npm_prefix);
        let installation = [self.live_modules.clone(), aside.clone()];
        sweep_stale_dir(&aside, |set_aside_at| {
            processes_running_since(&installation, set_aside_at)
        })
    }

    fn stop_daemon(&mut self) -> anyhow::Result<String> {
        use crate::daemon::DaemonStopOutcome;
        // `main()` is synchronous, so a short-lived runtime is safe (no
        // nested-runtime panic).
        let outcome = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .context("building a runtime for the daemon stop")?
            .block_on(crate::daemon::stop_running_daemon_for_update())?;
        Ok(match outcome {
            DaemonStopOutcome::NotRunning => "no running daemon to stop".to_string(),
            DaemonStopOutcome::Stopped { pid } => format!("stopped the daemon (pid {pid})"),
            DaemonStopOutcome::StopTimedOut { pid } => format!(
                "skipped: stopping the daemon (pid {pid} did not exit in time; the restart replaces it)"
            ),
            DaemonStopOutcome::SkippedSafety => "skipped: stopping the daemon (its record failed \
                 the ownership check and it was left running)"
                .to_string(),
        })
    }

    fn stop_old_connectors(&mut self, version: &str) -> Vec<String> {
        let control_state_dir = match crate::daemon::process_control_state_dir() {
            Ok(dir) => dir,
            Err(error) => return vec![format!("skipped: stopping old sessions: {error}")],
        };
        let live_binaries: Vec<PathBuf> = self
            .live_packages
            .iter()
            .map(|package| {
                package
                    .join("bin")
                    .join(native_binary_name(std::env::consts::OS))
            })
            .collect();
        stop_old_connectors_at(
            control_state_dir,
            &[&self.live_modules, &stale_staging_dir(&self.npm_prefix)],
            &live_binaries,
            version,
        )
    }

    fn stage_install(&mut self, program: &str, specs: &[String]) -> anyhow::Result<StageOutcome> {
        // A leftover from an interrupted run would be overlaid onto the live
        // install along with the fresh files, so start from an empty staging dir.
        match std::fs::remove_dir_all(&self.staging) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("clearing the staging directory {}", self.staging.display())
                });
            }
        }
        let args = staging_install_args(&self.staging, specs);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // Bounded wait: spawn + poll `try_wait` against a deadline and kill the
        // child on timeout, returning `Failed` so the caller bails instead of
        // hanging.
        run_staged_install(
            program,
            &args,
            Instant::now() + NPM_INSTALL_TIMEOUT,
            NPM_INSTALL_POLL,
        )
    }

    fn staged_version(&mut self) -> InstalledProbe {
        probe_version(&self.staged_binary)
    }

    fn swap_staged_into_place(&mut self) -> anyhow::Result<Vec<String>> {
        let staged_modules = self.staging.join("node_modules");
        let aside = stale_staging_dir(&self.npm_prefix);
        // The platform package first, into every copy the launcher could
        // resolve: it holds the binary harnesses spawn. Every copy but the last
        // is fed from copies, since a rename consumes the staged file.
        let staged_platform = staged_modules.join(self.platform_package);
        let last = self.live_packages.len() - 1;
        for (index, live) in self.live_packages.iter().enumerate() {
            overlay_package(
                &staged_platform,
                live,
                &aside,
                index < last,
                &mut self.journal,
            )
            .with_context(|| format!("swapping the staged files into {}", live.display()))?;
        }
        let live_wrapper = self.live_modules.join("symforge");
        overlay_package(
            &staged_modules.join("symforge"),
            &live_wrapper,
            &aside,
            false,
            &mut self.journal,
        )
        .with_context(|| format!("swapping the staged files into {}", live_wrapper.display()))?;
        let mut notes: Vec<String> = self
            .journal
            .iter()
            .map(|(live, _)| format!("wrote {}", live.display()))
            .collect();
        if let Err(error) = std::fs::remove_dir_all(&self.staging) {
            notes.push(format!(
                "skipped: removing the staging directory {}: {error}",
                self.staging.display()
            ));
        }
        Ok(notes)
    }

    fn roll_back(&mut self) -> anyhow::Result<()> {
        let aside = stale_staging_dir(&self.npm_prefix);
        let mut failed = Vec::new();
        // ponytail: files the swap newly created stay; the previous version
        // ignores them. Delete them here if a release ever adds one that must not
        // outlive a rollback.
        let journal = std::mem::take(&mut self.journal);
        for (live, previous) in journal.iter().rev() {
            let Some(previous) = previous else { continue };
            if let Err(error) =
                put_in_place(previous, live, &aside, |src, dst| std::fs::rename(src, dst))
            {
                failed.push(format!(
                    "{} (from {}): {error}",
                    live.display(),
                    previous.display()
                ));
            }
        }
        // Observed, not assumed: every file that had a previous version must
        // be back on disk.
        for (live, previous) in &journal {
            if previous.is_some()
                && !live.exists()
                && !failed
                    .iter()
                    .any(|f| f.starts_with(&live.display().to_string()))
            {
                failed.push(format!("{} is missing after the restore", live.display()));
            }
        }
        if failed.is_empty() {
            return Ok(());
        }
        bail!(
            "could not restore {} file(s); the previous version's files are kept in {}. Put \
             each back by hand, then rerun `symforge update`:\n  {}",
            failed.len(),
            aside.display(),
            failed.join("\n  ")
        )
    }

    fn wrapper_version(&mut self) -> Option<String> {
        let manifest =
            std::fs::read_to_string(self.live_modules.join("symforge").join("package.json"))
                .ok()?;
        serde_json::from_str::<serde_json::Value>(&manifest).ok()?["version"]
            .as_str()
            .map(str::to_string)
    }

    fn installed_version(&mut self) -> InstalledProbe {
        // This update process is still the OLD binary, so ask the launcher what
        // it now resolves to.
        probe_version(symforge_launcher())
    }

    fn latest_version(&mut self) -> Option<String> {
        crate::cli::version::latest_npm_version()
    }

    fn prune_registry(&mut self) -> Vec<String> {
        let mut lines: Vec<String> = clear_dead_sidecar_record().into_iter().collect();
        let Some(home) = crate::version_registry::resolve_home() else {
            return lines;
        };
        let pruned = crate::version_registry::prune_missing_entries(&home);
        if pruned > 0 {
            lines.push(format!(
                "pruned {pruned} stale version-registry entr{}",
                if pruned == 1 { "y" } else { "ies" }
            ));
        }
        lines
    }

    fn harness_scan(&mut self) -> HarnessScan {
        // The working dir only feeds the project-local Kilo Code target, which
        // `plan_reregistration` never re-registers; home keeps the caller's cwd
        // out of it. Presence comes from the scan (the desired attach entry is a
        // placeholder); an entry without a `command` is attached over HTTP.
        let registry = HarnessRegistry::known_with(&self.home, &self.home);
        let statuses = registry.scan(&AttachEntry::new("", None));
        let http_attached = statuses
            .iter()
            .filter(|status| {
                matches!(
                    status.state,
                    HarnessState::PresentCurrent | HarnessState::PresentStale(_)
                ) && crate::cli::harness::registered_command(status).is_none()
            })
            .map(|status| status.id)
            .collect();
        // An unreadable or unparsable config reads as "no entry": it is neither
        // written nor described.
        let entry_of = |path: PathBuf, kind: fn(&str) -> EntryKind| {
            crate::cli::init::read_config_text(&path).map_or(EntryKind::Absent, |text| kind(&text))
        };
        let kilo_user_cfg = entry_of(
            crate::cli::init::kilo_user_config_path(&self.home),
            crate::cli::init::mcp_map_symforge_entry,
        );
        let kilo_home_legacy = entry_of(
            self.home.join(".kilocode").join("mcp.json"),
            crate::cli::init::json_symforge_entry,
        );
        let kilo_user_entry = if kilo_user_cfg != EntryKind::Absent {
            kilo_user_cfg
        } else {
            kilo_home_legacy
        };
        HarnessScan {
            statuses,
            grok_entry: entry_of(
                self.home.join(".grok").join("config.toml"),
                crate::cli::init::toml_symforge_entry,
            ),
            omp_entry: entry_of(
                self.home.join(".omp").join("agent").join("mcp.json"),
                crate::cli::init::json_symforge_entry,
            ),
            antigravity_entry: entry_of(
                self.home
                    .join(".gemini")
                    .join("antigravity")
                    .join("mcp_config.json"),
                crate::cli::init::json_symforge_entry,
            ),
            opencode_entry: entry_of(
                crate::cli::init::opencode_user_config_path(&self.home),
                crate::cli::init::mcp_map_symforge_entry,
            ),
            kilo_user_entry,
            copilot_entry: entry_of(
                self.home.join(".copilot").join("mcp-config.json"),
                crate::cli::init::json_symforge_entry,
            ),
            cline_entry: entry_of(
                self.home.join(".cline").join("mcp.json"),
                crate::cli::init::json_symforge_entry,
            ),
            http_attached,
        }
    }

    fn reregister(&mut self, target: Target) -> anyhow::Result<()> {
        // The NEW binary writes the registration (this process is still the old
        // one). User-scope mode makes init write only user-profile harness files:
        // it never repairs project-scope files at the home folder, and the
        // caller's cwd is never captured as a workspace root.
        let mut command = reregister_command(&self.live_binary, target.slug, self.surface);
        let status = command
            .current_dir(&self.home)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .with_context(|| {
                format!(
                    "starting `{} init --client {}`",
                    self.live_binary.display(),
                    target.slug
                )
            })?;
        anyhow::ensure!(
            status.success(),
            "`symforge init --client {}` exited with {status}",
            target.slug
        );
        Ok(())
    }

    fn reconcile_durable(&mut self, reregistered: bool) -> Vec<String> {
        if reregistered {
            remove_orphan_durable_bin()
        } else {
            Vec::new()
        }
    }

    fn shadow_report(&mut self) -> Option<crate::path_shadow::ShadowReport> {
        let installed = launcher_path_in_prefix(&self.npm_prefix, std::env::consts::OS);
        crate::path_shadow::detect_shadow(&installed)
    }

    fn prefix_mismatch(&mut self) -> Option<PrefixMismatch> {
        self.mismatch.clone()
    }

    fn live_version(&mut self) -> InstalledProbe {
        probe_version(&self.live_binary)
    }

    fn restart_daemon(&mut self, version: &str) -> anyhow::Result<InstalledDaemon> {
        // `main()` is synchronous, so a short-lived runtime is safe (no
        // nested-runtime panic).
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .context("building a runtime for the daemon restart")?
            .block_on(crate::daemon::ensure_installed_daemon_running(
                &self.live_binary,
                version,
            ))
    }

    fn verify_initialize(&mut self) -> anyhow::Result<()> {
        // ponytail: from home, the probe binds no project, so this proves the
        // binary starts and answers the handshake, not that a project session
        // serves. Replay from a registered project root if that ever matters.
        verify_initialize_at(&self.live_binary, &self.home, INITIALIZE_VERIFY_TIMEOUT)
    }
}

const CONNECTOR_EXIT_WAIT: Duration = Duration::from_secs(5);

/// The candidates are the connectors recorded in this state home. One is
/// stopped only when the OS says its program is a symforge binary under
/// `installation` and not one of `live_binaries`, and its recorded version is
/// older (records before #1175 name none, and are older). One whose record says
/// it hands its session over is left running.
fn stop_old_connectors_at(
    control_state_dir: &crate::domain::ControlStateDir,
    installation: &[&Path],
    live_binaries: &[PathBuf],
    version: &str,
) -> Vec<String> {
    let mut stopped = 0;
    let mut switching = 0;
    let mut notes = Vec::new();
    for connector in crate::sidecar::port_file::live_connectors(control_state_dir) {
        let pid = connector.pid;
        if pid == std::process::id()
            || connector
                .version
                .as_deref()
                .is_some_and(|old| !crate::cli::version::is_newer_version(version, old))
        {
            continue;
        }
        let Some(program) = crate::daemon::recorded_pid_executable_path(pid) else {
            notes.push(format!(
                "skipped: stopping the old session process {pid} (the system does not say which \
                 program it runs); it stops at its next tool call"
            ));
            continue;
        };
        let program = canonical_or_as_is(&program);
        let ours = installation
            .iter()
            .any(|dir| program.starts_with(canonical_or_as_is(dir)))
            && program
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("symforge"));
        if !ours {
            continue;
        }
        if connector.hands_over {
            switching += 1;
            continue;
        }
        if may_run_a_live_binary(&connector, &program, live_binaries) {
            notes.push(format!(
                "skipped: stopping the session process {pid} (recorded as {}, but it may already run \
                 the installed program); if that session still uses the old version, reconnect it",
                connector.version.as_deref().unwrap_or("an unnamed older version")
            ));
            continue;
        }
        let failure = stop_only(pid).err();
        let deadline = Instant::now() + CONNECTOR_EXIT_WAIT;
        while crate::sidecar::port_file::process_may_be_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if crate::sidecar::port_file::process_may_be_alive(pid) {
            notes.push(format!(
                "skipped: the old session process {pid} did not stop{}",
                failure.map_or(String::new(), |error| format!(" ({error})"))
            ));
            continue;
        }
        crate::sidecar::port_file::cleanup_descriptor_for_pid(control_state_dir, pid);
        stopped += 1;
    }
    if stopped > 0 {
        notes.insert(
            0,
            format!(
                "stopped {stopped} session process(es) still running an older version that cannot \
                 switch by themselves; reconnect the symforge MCP server in those sessions (in \
                 Claude Code: /mcp) or restart them"
            ),
        );
    }
    if switching > 0 {
        notes.push(format!(
            "left {switching} session process(es) running; each moves to the installed version at \
             a later tool call if it can, and otherwise keeps its old version until reconnected"
        ));
    }
    notes
}

/// Stop `pid` and none of its children: an old connector may have started the
/// daemon that serves everyone now.
fn stop_only(pid: u32) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let status = crate::process_util::hidden_command("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("taskkill: {status}")))
        }
    }
    #[cfg(not(windows))]
    crate::daemon::terminate_process(pid)
}

/// Whether `connector` may run a file that is installed right now: its pid went
/// to a newer process. Linux compares the file itself.
#[cfg(target_os = "linux")]
fn may_run_a_live_binary(
    connector: &crate::sidecar::port_file::SessionDescriptor,
    _program: &Path,
    live_binaries: &[PathBuf],
) -> bool {
    use std::os::unix::fs::MetadataExt;
    let file = |path: &Path| {
        std::fs::metadata(path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    };
    let running = file(Path::new(&format!("/proc/{}/exe", connector.pid)));
    running.is_none() || live_binaries.iter().any(|live| file(live) == running)
}

/// Windows names the installed path for a program that was replaced there, so
/// the start time decides: a process older than its record wrote it.
#[cfg(windows)]
fn may_run_a_live_binary(
    connector: &crate::sidecar::port_file::SessionDescriptor,
    _program: &Path,
    _live_binaries: &[PathBuf],
) -> bool {
    crate::daemon::process_started_at_unix_secs(connector.pid)
        .is_none_or(|started| started > connector.updated_at_unix_secs)
}

/// macOS may name the installed path for a program that was replaced there.
#[cfg(not(any(target_os = "linux", windows)))]
fn may_run_a_live_binary(
    _connector: &crate::sidecar::port_file::SessionDescriptor,
    program: &Path,
    live_binaries: &[PathBuf],
) -> bool {
    live_binaries
        .iter()
        .any(|live| canonical_or_as_is(live) == program)
}

fn canonical_or_as_is(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Replay a harness's first exchange against `binary` over stdio: send
/// `initialize` and require a JSON-RPC result for it within `timeout`. Runs from
/// `cwd` with no workspace override, so the probe binds no project.
fn verify_initialize_at(binary: &Path, cwd: &Path, timeout: Duration) -> anyhow::Result<()> {
    let mut child = crate::process_util::hidden_command(binary)
        .current_dir(cwd)
        .env_remove(crate::discovery::WORKSPACE_ROOT_ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("starting {} as a stdio MCP server", binary.display()))?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        child
            .kill()
            .context("stopping the `initialize` probe server")?;
        bail!("stdio pipes were not attached to the probe server");
    };
    let (lines_tx, lines_rx) = std::sync::mpsc::channel();
    // The reader ends when the child's stdout closes (the kill below).
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });

    let answered = writeln!(stdin, "{INITIALIZE_REQUEST}")
        .and_then(|()| stdin.flush())
        .context("writing `initialize` to the probe server")
        .and_then(|()| {
            let deadline = Instant::now() + timeout;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match lines_rx.recv_timeout(remaining) {
                    Ok(line) if is_initialize_result(&line) => break Ok(()),
                    Ok(_) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        break Err(anyhow::anyhow!(
                            "no `initialize` result within {}s",
                            timeout.as_secs()
                        ));
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        break Err(anyhow::anyhow!(
                            "the server closed stdout before answering `initialize`"
                        ));
                    }
                }
            }
        });
    drop(stdin);
    child
        .kill()
        .context("stopping the `initialize` probe server")?;
    child
        .wait()
        .context("reaping the `initialize` probe server")?;
    answered
}

/// A JSON-RPC success response to the replayed `initialize` (id 1).
fn is_initialize_result(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .is_ok_and(|message| message["id"] == 1 && message["result"]["protocolVersion"].is_string())
}

/// How many trailing lines of npm's output a failed staging install reports.
const NPM_OUTPUT_TAIL_LINES: usize = 20;
/// How long to wait for the output readers after the child is done. A
/// grandchild (`node.exe` under a killed `cmd.exe`) can hold the pipes open.
const NPM_READER_GRACE: Duration = Duration::from_secs(2);

/// Result of the staging install.
pub(crate) enum StageOutcome {
    Installed,
    /// Non-zero exit or timeout; `output_tail` is npm's last output lines.
    Failed {
        output_tail: String,
    },
}

type OutputTail = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>;

/// Relay `source` line by line (raw bytes) to `sink` while keeping the last
/// [`NPM_OUTPUT_TAIL_LINES`] lines. Drains until EOF so the child never blocks
/// on a full pipe.
fn relay_lines(mut source: impl BufRead, mut sink: impl Write, tail: &OutputTail) {
    let mut line = Vec::new();
    loop {
        line.clear();
        match source.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let _ = sink.write_all(&line).and_then(|()| sink.flush());
        let text = String::from_utf8_lossy(&line).trim_end().to_string();
        if text.is_empty() {
            continue;
        }
        let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
        if tail.len() == NPM_OUTPUT_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(text);
    }
}

/// Spawn `program`, relay its stdout/stderr live, and wait under `deadline`.
/// Output goes through pipes because a hidden-console child's inherited console
/// handles are replaced on Windows, which silently dropped npm's errors.
fn run_staged_install(
    program: &str,
    args: &[&str],
    deadline: Instant,
    poll: Duration,
) -> anyhow::Result<StageOutcome> {
    let mut child = crate::process_util::hidden_command(program)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to start `{}`", invocation_text(program, args)))?;
    let tail = OutputTail::default();
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        let tail = tail.clone();
        readers.push(std::thread::spawn(move || {
            relay_lines(std::io::BufReader::new(out), std::io::stdout(), &tail)
        }));
    }
    if let Some(err) = child.stderr.take() {
        let tail = tail.clone();
        readers.push(std::thread::spawn(move || {
            relay_lines(std::io::BufReader::new(err), std::io::stderr(), &tail)
        }));
    }
    let succeeded = wait_or_kill(&mut child, deadline, poll);
    // Bounded wait: unfinished readers are detached rather than joined.
    let grace_end = Instant::now() + NPM_READER_GRACE;
    while Instant::now() < grace_end && !readers.iter().all(|r| r.is_finished()) {
        std::thread::sleep(Duration::from_millis(10));
    }
    if succeeded? {
        return Ok(StageOutcome::Installed);
    }
    let tail = tail.lock().unwrap_or_else(|e| e.into_inner());
    Ok(StageOutcome::Failed {
        output_tail: tail.iter().cloned().collect::<Vec<_>>().join("\n"),
    })
}

/// A child process we can poll for completion and force-kill. The seam exists so
/// [`wait_or_kill`]'s timeout logic is unit-testable with a fake that never
/// exits, without spawning a real slow process.
trait Waitable {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>>;
    fn kill(&mut self) -> std::io::Result<()>;
}

impl Waitable for std::process::Child {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        std::process::Child::try_wait(self)
    }
    fn kill(&mut self) -> std::io::Result<()> {
        std::process::Child::kill(self)
    }
}

/// Poll `child` until it exits or `deadline` passes. On exit, return whether it
/// succeeded; on timeout, kill it and return `Ok(false)` so the caller takes the
/// existing graceful-bail path. The npm swap must NEVER block indefinitely — a
/// locked-file retry loop was the original Windows hang.
fn wait_or_kill<C: Waitable>(
    child: &mut C,
    deadline: Instant,
    poll: Duration,
) -> anyhow::Result<bool> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        if Instant::now() >= deadline {
            child.kill().context("killing the timed-out npm install")?;
            child.try_wait().context("reaping the killed npm install")?;
            return Ok(false);
        }
        std::thread::sleep(poll);
    }
}

/// The dedicated stale-staging directory for moved-aside binaries:
/// `<npm-global-prefix>/.symforge-update-stale`, a sibling of the GLOBAL
/// `node_modules`. Derived from the npm global prefix (`npm prefix -g`), NEVER by
/// walking `current_exe()`'s `node_modules` ancestors: a nested layout
/// (`.../node_modules/symforge/node_modules/symforge-windows-x64/bin/...`) would
/// resolve INSIDE the wrapper package npm rimrafs, and a divergent prefix (WSL
/// bleed) would free the wrong tree. It sits outside every package dir (npm may
/// rimraf `node_modules/*` on reinstall, so a still-locked `.old` must not live
/// inside it) and, in the normal install, on the same volume as the binary (so
/// the move is a rename, not a cross-volume copy).
fn stale_staging_dir(npm_prefix: &std::path::Path) -> std::path::PathBuf {
    npm_prefix.join(".symforge-update-stale")
}

/// The file in the stale dir naming the leftovers a verified update could not
/// delete. Only these are removed at startup: anything else there may still be
/// what a rollback needs.
const LEFTOVER_LIST: &str = "leftovers";

/// When the file `name` was set aside, in unix seconds; `None` for a name
/// SymForge does not give (`<file>.old-<pid>-<nanos>[-<count>]`, or `.new-`).
fn set_aside_at(name: &str) -> Option<u64> {
    if name.contains(['/', '\\']) {
        return None;
    }
    let (_, suffix) = name
        .rsplit_once(".old-")
        .or_else(|| name.rsplit_once(".new-"))?;
    let parts: Vec<u128> = suffix
        .split('-')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    match parts[..] {
        [_, nanos] | [_, nanos, _] => u64::try_from(nanos / 1_000_000_000).ok(),
        _ => None,
    }
}

/// Delete the files earlier swaps set aside in `dir`. One that a process still
/// runs cannot be deleted on Windows: it is listed for [`remove_listed_leftovers`]
/// and reported with the processes `holders` names for the time it was set aside.
fn sweep_stale_dir(dir: &Path, holders: impl Fn(u64) -> Vec<u32>) -> Vec<String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => return vec![format!("skipped: sweeping {}: {error}", dir.display())],
    };
    let mut removed = 0usize;
    let mut kept = Vec::new();
    let mut reason = String::new();
    let mut newest = 0;
    let mut lines = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                lines.push(format!("skipped: sweeping {}: {error}", dir.display()));
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(at) = set_aside_at(&name) else {
            continue;
        };
        match std::fs::remove_file(entry.path()) {
            Ok(()) => removed += 1,
            Err(error) => {
                newest = newest.max(at);
                reason = format!("{name}: {error}");
                kept.push(name);
            }
        }
    }
    if removed > 0 {
        lines.push(format!(
            "swept {removed} stale staged binar{} from {}",
            if removed == 1 { "y" } else { "ies" },
            dir.display()
        ));
    }
    let list = dir.join(LEFTOVER_LIST);
    if kept.is_empty() {
        // A list naming only deleted files is harmless if this fails.
        let _ = std::fs::remove_file(list);
        return lines;
    }
    let pids: Vec<String> = holders(newest).iter().map(u32::to_string).collect();
    let held_by = if pids.is_empty() {
        "a process that could not be identified".to_string()
    } else {
        format!(
            "process(es) {} (this update is {})",
            pids.join(", "),
            std::process::id()
        )
    };
    let later = match std::fs::write(&list, kept.join("\n")) {
        Ok(()) => "the next symforge start after that removes them".to_string(),
        Err(error) => format!("a later update removes them (listing them failed: {error})"),
    };
    lines.push(format!(
        "skipped: {} leftover(s) in {} could not be removed ({reason}), likely still run by {held_by}; {later}",
        kept.len(),
        dir.display()
    ));
    lines
}

fn remove_listed_leftovers(dir: &Path) {
    let Ok(list) = std::fs::read_to_string(dir.join(LEFTOVER_LIST)) else {
        return;
    };
    for name in list.lines().filter(|name| set_aside_at(name).is_some()) {
        // Still held: a later start tries again.
        let _ = std::fs::remove_file(dir.join(name));
    }
}

/// Remove what an update left behind because a process still ran it, such as
/// the updater itself.
pub(crate) fn remove_update_leftovers() {
    if let Some(prefix) = running_npm_prefix(std::env::consts::OS) {
        remove_listed_leftovers(&stale_staging_dir(&prefix));
    }
}

/// The symforge processes running a program under `installation` since before
/// `set_aside_at`: the ones that can still hold a file set aside then.
#[cfg(windows)]
fn processes_running_since(installation: &[PathBuf], set_aside_at: u64) -> Vec<u32> {
    let Ok(output) = crate::process_util::hidden_command("tasklist")
        .args(["/FI", "IMAGENAME eq symforge.exe", "/FO", "CSV", "/NH"])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split("\",\"").nth(1)?.parse().ok())
        .filter(|&pid| {
            crate::daemon::process_started_at_unix_secs(pid)
                .is_some_and(|started| started <= set_aside_at)
                && crate::daemon::recorded_pid_executable_path(pid).is_some_and(|program| {
                    let program = canonical_or_as_is(&program);
                    installation
                        .iter()
                        .any(|dir| program.starts_with(canonical_or_as_is(dir)))
                })
        })
        .collect()
}

/// Elsewhere a running program's file can be deleted, so nothing holds one.
#[cfg(not(windows))]
fn processes_running_since(_installation: &[PathBuf], _set_aside_at: u64) -> Vec<u32> {
    Vec::new()
}

/// Rename every file under `staged` over its counterpart under `live`, creating
/// directories as needed, and record each replacement in `journal`. With
/// `keep_staged`, each staged file is copied beside its target first and the
/// copy is moved instead, so `staged` can feed another target. Files present
/// only in `live` are left in place.
// ponytail: overlay, not a mirror; delete live-only files if a release ever
// drops a file that must not linger.
fn overlay_package(
    staged: &Path,
    live: &Path,
    aside_dir: &Path,
    keep_staged: bool,
    journal: &mut Vec<(PathBuf, Option<PathBuf>)>,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(live).with_context(|| format!("creating {}", live.display()))?;
    for entry in
        std::fs::read_dir(staged).with_context(|| format!("reading {}", staged.display()))?
    {
        let entry = entry.with_context(|| format!("reading {}", staged.display()))?;
        let mut from = entry.path();
        let to = live.join(entry.file_name());
        if entry
            .file_type()
            .with_context(|| format!("inspecting {}", from.display()))?
            .is_dir()
        {
            overlay_package(&from, &to, aside_dir, keep_staged, journal)?;
            continue;
        }
        if keep_staged {
            let copy = aside_dir.join(format!(
                "{}.new-{}",
                entry.file_name().to_string_lossy(),
                stage_suffix()
            ));
            std::fs::create_dir_all(aside_dir)
                .and_then(|()| std::fs::copy(&from, &copy))
                .with_context(|| format!("copying {} to {}", from.display(), copy.display()))?;
            from = copy;
        }
        replace_file(&from, &to, aside_dir, journal, |src, dst| {
            std::fs::rename(src, dst)
        })
        .with_context(|| format!("moving {} to {}", from.display(), to.display()))?;
    }
    Ok(())
}

/// Move `src` over `dst`, first keeping a copy of `dst`'s current file in
/// `aside_dir` (a hard link where the filesystem allows, so the running binary
/// is never read) and journaling it. The entry is journaled BEFORE the move, so
/// a move that fails midway is still restored by a rollback.
fn replace_file(
    src: &Path,
    dst: &Path,
    aside_dir: &Path,
    journal: &mut Vec<(PathBuf, Option<PathBuf>)>,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let previous = if dst.exists() {
        std::fs::create_dir_all(aside_dir)?;
        let previous = aside_path(aside_dir, dst);
        if std::fs::hard_link(dst, &previous).is_err() {
            std::fs::copy(dst, &previous)?;
        }
        Some(previous)
    } else {
        None
    };
    journal.push((dst.to_path_buf(), previous));
    put_in_place(src, dst, aside_dir, rename)
}

/// Move `src` over `dst` so that `dst` holds either the old or the new file at
/// every step except, on Windows, between two back-to-back renames. A plain
/// rename replaces atomically everywhere except over a running Windows image,
/// which refuses replacement (`PermissionDenied`) yet allows being renamed:
/// there `dst` goes aside into `aside_dir` and `src` follows immediately. If
/// that second rename fails, the old file is moved back. `rename` is injected
/// so the move-back path is testable.
fn put_in_place(
    src: &Path,
    dst: &Path,
    aside_dir: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let refused = match rename(src, dst) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    if refused.kind() != std::io::ErrorKind::PermissionDenied || !dst.exists() {
        return Err(refused);
    }
    std::fs::create_dir_all(aside_dir)?;
    let aside = aside_path(aside_dir, dst);
    move_path_aside(dst, &aside)?;
    if let Err(error) = rename(src, dst) {
        return match move_path_aside(&aside, dst) {
            Ok(()) => Err(error),
            Err(restore) => Err(std::io::Error::other(format!(
                "{error}; moving the previous file back also failed ({restore}), it is at {}",
                aside.display()
            ))),
        };
    }
    Ok(())
}

/// A unique `aside_dir` name for a previous copy of `file`.
fn aside_path(aside_dir: &Path, file: &Path) -> PathBuf {
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    aside_dir.join(format!("{name}.old-{}", stage_suffix()))
}

/// A unique-enough suffix for a staged `.old-*` filename: pid, wall-clock nanos,
/// and a per-process counter (no `rand` dependency needed; the counter keeps two
/// names minted within one clock tick apart).
fn stage_suffix() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let count = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{nanos}-{count}", std::process::id())
}

/// Move `src` to `dst`, freeing `src` for npm. `std::fs::rename` (which maps to
/// `MoveFileExW`) handles the common case; fall back to an explicit
/// `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` on error. A running `.exe` can be
/// renamed aside (DELETE access) even though it cannot be overwritten.
#[cfg(windows)]
fn move_path_aside(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => windows_native::move_file_replace_existing(src, dst),
    }
}

/// Unix renames over a running binary directly, so [`replace_file`] only moves
/// a file aside on the Windows refusal path; a plain rename suffices here.
#[cfg(not(windows))]
fn move_path_aside(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::rename(src, dst)
}

/// Resolve the npm global prefix via `npm prefix -g`. This is the authoritative
/// install root (the parent of the GLOBAL `node_modules`); staging and sweep
/// derive their directory from it, and shadow detection derives the launcher
/// path from it. Returns `None` when `npm` is unavailable or the prefix cannot
/// be parsed, or when it names no existing directory (npm masks UUID-shaped
/// path segments as `***` in its output).
fn npm_global_prefix() -> Option<std::path::PathBuf> {
    let program = npm_executable_for_os(std::env::consts::OS);
    let output = crate::process_util::hidden_command(program)
        .args(["prefix", "-g"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    resolve_prefix(String::from_utf8_lossy(&output.stdout).trim())
}

/// The real directory behind `npm prefix -g` output. nvm-windows reports
/// `C:\Program Files\nodejs`, a link to the active version dir; the launcher
/// (and so every registration `init` writes) resolves through it, so the
/// paths update derives must too.
fn resolve_prefix(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    dunce::canonicalize(raw)
        .ok()
        .filter(|prefix| prefix.is_dir())
}

/// Hold an exclusive lock on `<npm prefix>/.symforge-update.lock` for as long as
/// the returned file lives, so a second `symforge update` cannot clear the
/// staging directory under the first. The OS drops the lock when the process
/// exits, so a crashed run never leaves it stuck.
fn lock_update(npm_prefix: &Path) -> anyhow::Result<std::fs::File> {
    let path = npm_prefix.join(".symforge-update.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening the update lock {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            bail!("symforge update: another `symforge update` is already running")
        }
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("locking {}", path.display()))
        }
    }
}

/// The npm global prefix whose package tree holds `exe`, read from the path
/// alone: `<prefix>/lib/node_modules/symforge[-<os>-<arch>]/...` on Unix,
/// `<prefix>/node_modules/symforge[-<os>-<arch>]/...` on Windows. The outermost
/// match wins, because the platform package nests under the wrapper. `None` for
/// any other layout (a cargo install, a manual binary).
fn npm_prefix_of_exe(exe: &Path, os: &str) -> Option<PathBuf> {
    let parts: Vec<_> = exe.components().collect();
    let is_named = |part: &std::path::Component<'_>, name: &str| {
        part.as_os_str()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(name))
    };
    let at = (1..parts.len().saturating_sub(1)).find(|&i| {
        is_named(&parts[i], "node_modules")
            && parts[i + 1].as_os_str().to_str().is_some_and(|s| {
                s.eq_ignore_ascii_case("symforge")
                    || s.to_ascii_lowercase().starts_with("symforge-")
            })
    })?;
    let prefix_end = if os == "windows" {
        at
    } else {
        // Unix globals live in `<prefix>/lib/node_modules`; a project-local
        // `node_modules` is not a prefix to update.
        (at >= 2 && is_named(&parts[at - 1], "lib")).then_some(at - 1)?
    };
    Some(parts[..prefix_end].iter().collect())
}

/// The npm global prefix the RUNNING symforge was installed into, when it runs
/// from an npm package tree that has its launcher shim in place.
fn running_npm_prefix(os: &str) -> Option<PathBuf> {
    let exe = dunce::canonicalize(std::env::current_exe().ok()?).ok()?;
    let prefix = resolve_prefix(npm_prefix_of_exe(&exe, os)?.to_str()?)?;
    launcher_path_in_prefix(&prefix, os)
        .exists()
        .then_some(prefix)
}

/// Where the update installs, and why it differs from what a plain
/// `npm install -g` would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrefixMismatch {
    /// The prefix the update installs into (the running copy's).
    pub(crate) install_prefix: PathBuf,
    /// Plain-language explanation naming both prefixes and the setting behind npm's.
    pub(crate) message: String,
}

/// Pick the prefix to update: the running copy's when it is in an npm tree,
/// otherwise npm's global prefix. Returns the mismatch when both exist and
/// differ. `env_prefix` is the `NPM_CONFIG_PREFIX` value, if set.
fn choose_update_prefix(
    running: Option<PathBuf>,
    npm_global: Option<PathBuf>,
    env_prefix: Option<&str>,
) -> Option<(PathBuf, Option<PrefixMismatch>)> {
    let Some(running) = running else {
        return Some((npm_global?, None));
    };
    let mismatch = npm_global.filter(|global| *global != running).map(|global| {
        let source = match env_prefix {
            Some(value) => format!(
                "the NPM_CONFIG_PREFIX environment variable ({value}), which overrides any npmrc `prefix`"
            ),
            None => "an npmrc `prefix` setting or npm's default".to_string(),
        };
        PrefixMismatch {
            message: format!(
                "this symforge is installed under the npm prefix {}, but npm's global prefix is {} \
                 (set by {source}). `npm install -g symforge` installs into {} and leaves this copy \
                 unchanged; `symforge update` installs into {}.",
                running.display(),
                global.display(),
                global.display(),
                running.display(),
            ),
            install_prefix: running.clone(),
        }
    });
    Some((running, mismatch))
}

/// `NPM_CONFIG_PREFIX` as npm reads it (the name is case-insensitive to npm).
fn env_npm_config_prefix() -> Option<String> {
    std::env::vars()
        .find(|(name, value)| name.eq_ignore_ascii_case("npm_config_prefix") && !value.is_empty())
        .map(|(_, value)| value)
}

/// Pure mapping from an npm global prefix to the `symforge` launcher path it
/// installs, given the target OS. Windows places the shim at the prefix root;
/// every other platform uses the conventional `<prefix>/bin/<name>` layout.
fn launcher_path_in_prefix(prefix: &std::path::Path, os: &str) -> std::path::PathBuf {
    if os == "windows" {
        prefix.join("symforge.cmd")
    } else {
        prefix.join("bin").join("symforge")
    }
}

pub fn run_update(surface: Option<crate::cli::InitSurface>) -> anyhow::Result<()> {
    // Asked once, here: the per-harness `init` children run with a null stdin.
    let surface = crate::cli::init::resolve_surface_pick(surface);
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let platform_package = platform_package_for(os, arch).with_context(|| {
        format!("symforge update: no npm platform package ships a binary for {os}-{arch}")
    })?;
    let (npm_prefix, mismatch) = choose_update_prefix(
        running_npm_prefix(os),
        npm_global_prefix(),
        env_npm_config_prefix().as_deref(),
    )
    .context(
        "symforge update: could not resolve the npm global prefix (`npm prefix -g` failed or \
         named no existing directory); is npm on PATH?",
    )?;
    let home = crate::cli::init::resolve_user_home_dir()?;
    let _lock = lock_update(&npm_prefix)?;
    let mut ops = RealUpdateOps::new(os, platform_package, npm_prefix, home);
    ops.mismatch = mismatch;
    ops.surface = surface;
    orchestrate_update(os, arch, &mut ops)
}

pub(crate) fn orchestrate_update(
    os: &str,
    arch: &str,
    ops: &mut impl UpdateOps,
) -> anyhow::Result<()> {
    let mut summary = UpdateSummary::default();
    let result = update_steps(os, arch, ops, &mut summary);
    // Printed on success AND failure, so no skipped step goes unreported.
    eprintln!("{}", summary.render());
    result
}

fn update_steps(
    os: &str,
    arch: &str,
    ops: &mut impl UpdateOps,
    summary: &mut UpdateSummary,
) -> anyhow::Result<()> {
    // Clean cruft from prior runs first, whatever happens to the swap below.
    // Copies a prior swap kept are swept only after this run verifies the
    // binary: until then they may be the only copy of the previous version.
    summary.notes.extend(ops.prune_registry());

    let mismatch = ops.prefix_mismatch();
    if let Some(mismatch) = &mismatch {
        eprintln!("symforge update: note: {}", mismatch.message);
    }

    let mut latest = ops.latest_version();
    if let Some(version) = latest.take_if(|v| !is_strict_semver(v)) {
        summary.notes.push(format!(
            "skipped: pinning the latest published version (the registry answered {version:?}, \
             which is not a plain version); staging @latest"
        ));
    } else if latest.is_none() {
        summary.notes.push(
            "skipped: confirming the latest published version (the npm registry was unreachable)"
                .to_string(),
        );
    }
    let before = ops.live_version();
    summary.old_version = probe_label(&before);
    // Skip unless the registry names a version newer than BOTH installed
    // packages: a live binary ahead of the registry (a lagging registry, a
    // pre-release) is never downgraded, and a wrapper a failed swap left behind
    // is still repaired.
    let wrapper = ops.wrapper_version();
    let mut old_format = None;
    let behind = |version: &str| {
        latest
            .as_deref()
            .is_some_and(|latest| crate::cli::version::is_newer_version(latest, version))
    };
    let current = latest.is_some()
        && matches!(&before, InstalledProbe::Version(v) if !behind(v))
        && wrapper.as_deref().is_some_and(|w| !behind(w));

    if current {
        summary.swap = SwapState::UpToDate;
        eprintln!(
            "symforge update: {} is not behind the latest published version; skipping the swap.",
            summary.old_version
        );
    } else {
        let program = npm_executable_for_os(os);
        let specs = install_specs(os, arch, latest.as_deref());
        let plain_cmd = match &mismatch {
            Some(m) => format!(
                "npm install -g --prefix {} {}",
                m.install_prefix.display(),
                specs[0]
            ),
            // The wrapper alone: naming the platform package globally creates a
            // second copy of the binary beside the nested one.
            None => format!("npm install -g {}", specs[0]),
        };
        eprintln!(
            "symforge update: installing {} into a staging directory; running sessions are not touched until it is verified.",
            specs.join(" ")
        );
        if let StageOutcome::Failed { output_tail } = ops.stage_install(program, &specs)? {
            let npm_said = if output_tail.trim().is_empty() {
                "\nNo npm output was captured.".to_string()
            } else {
                let indented: Vec<String> = output_tail.lines().map(|l| format!("  {l}")).collect();
                format!("\nnpm said:\n{}", indented.join("\n"))
            };
            let hint = if output_tail.contains("E404") || output_tail.contains("ETARGET") {
                "\nnpm reported a package or version the registry did not serve. If the \
                 release is new it may still be processing; retry in a few minutes."
            } else {
                ""
            };
            bail!(
                "symforge update failed: the staging install (`{program} install ... {}`) exited \
                 unsuccessfully or timed out. The live install was NOT touched and running sessions \
                 are unaffected. Retry, or install from a plain shell:\n  {plain_cmd}\n\
                 (The version registry was already pruned.){npm_said}{hint}",
                specs.join(" ")
            );
        }
        let untouched = "The live install was NOT touched.";
        match ops.staged_version() {
            InstalledProbe::Version(staged) => {
                if let Some(latest) = &latest
                    && &staged != latest
                {
                    bail!(
                        "symforge update failed: the staged binary reports {staged}, not the latest \
                         published {latest}. npm was asked to stage exactly {latest} and delivered \
                         {staged}; the registry may still be publishing it, so try again in a \
                         few minutes. \
                         {untouched}"
                    );
                }
                if let InstalledProbe::Version(live) = &before
                    && crate::cli::version::is_newer_version(live, &staged)
                {
                    bail!(
                        "symforge update failed: the staged binary reports {staged}, older than the \
                         installed {live}; update does not downgrade. {untouched}"
                    );
                }
                summary.new_version = staged;
            }
            InstalledProbe::LauncherFailed(detail) => bail!(
                "symforge update failed: the staged binary did not report a version:\n  {detail}\n{untouched}"
            ),
            InstalledProbe::Unprobeable => {
                bail!("symforge update failed: the staged binary could not be run. {untouched}")
            }
        }
        // Offline, npm installs from its cache: a staged copy of exactly what is
        // installed is no reason to stop anyone's daemon.
        // ponytail: the staging dir stays until the next run clears it.
        let staged_is_installed = latest.is_none()
            && matches!(&before, InstalledProbe::Version(v) if *v == summary.new_version)
            && wrapper.as_deref() == Some(summary.new_version.as_str());
        if staged_is_installed {
            summary.swap = SwapState::StagedIsInstalled;
            eprintln!(
                "symforge update: npm staged the installed {}; skipping the swap.",
                summary.new_version
            );
        } else {
            // Only the daemon is stopped here; old stdio sessions are stopped once
            // the new binary is verified. A failed stop is not fatal: the restart below replaces
            // an older daemon it finds.
            old_format = ops.index_format();
            summary.notes.push(match ops.stop_daemon() {
                Ok(line) => line,
                Err(error) => format!("skipped: stopping the daemon: {error:#}"),
            });
            summary.swap = SwapState::Started;
            match ops.swap_staged_into_place() {
                Ok(lines) => summary.notes.extend(lines),
                Err(error) => {
                    return Err(roll_back(
                        ops,
                        summary,
                        error.context(
                            "symforge update failed while swapping the staged files into place",
                        ),
                    ));
                }
            }
            summary.swap = SwapState::Swapped;
        }
    }
    let swapped = summary.swap == SwapState::Swapped;

    if let Err(error) = verify_live(ops, summary, swapped) {
        summary.notes.push(
            "skipped: harness re-registration (the binary at the install path failed verification)"
                .to_string(),
        );
        if !swapped {
            return Err(error.context("symforge update failed"));
        }
        if matches!(summary.daemon, Some(Ok(InstalledDaemon::Running { .. }))) {
            summary.notes.push(match ops.stop_daemon() {
                Ok(line) => format!("{line} before restoring the previous version"),
                Err(error) => {
                    format!("skipped: stopping the new daemon before restoring: {error:#}")
                }
            });
        }
        return Err(roll_back(ops, summary, error));
    }
    // Before the sweep: Windows deletes a program file only once nothing runs it.
    let version = summary.new_version.clone();
    summary.notes.extend(ops.stop_old_connectors(&version));
    summary.notes.extend(ops.sweep_stale_staging());

    // Verify the install took effect for the PATH launcher too. It is not what
    // harnesses spawn, so a problem here fails the update only after the
    // harness-facing steps below have run.
    let running = env!("CARGO_PKG_VERSION");
    let pkg = platform_package_for(os, arch).unwrap_or("symforge-<os>-<arch>");
    let launcher_problem = match ops.installed_version() {
        InstalledProbe::LauncherFailed(detail) => Some(anyhow::anyhow!(
            "symforge update incomplete: the freshly-installed `symforge` launcher could not \
             resolve a native binary. Launcher reported:\n  {detail}\n\
             This is usually a stale/missing platform package or a WSL Windows-prefix bleed. Rerun \
             `symforge update`; on WSL, ensure your Linux npm prefix bin is on PATH ahead of \
             /usr/local and /mnt."
        )),
        InstalledProbe::Unprobeable => {
            summary.notes.push(
                "skipped: verifying `symforge --version` through the launcher on PATH (it could not \
                 be run; the npm prefix bin may not be on PATH)"
                    .to_string(),
            );
            None
        }
        InstalledProbe::Version(installed) => {
            // When the registry is reachable, require the resolved binary to be
            // at the latest; otherwise floor against the version of the binary
            // running this update — the swap must produce something at least as
            // new, or it demonstrably did not take effect.
            let (stale, target) = match &latest {
                Some(l) => (
                    crate::cli::version::is_newer_version(l, &installed),
                    l.clone(),
                ),
                None => (
                    crate::cli::version::is_newer_version(running, &installed),
                    running.to_string(),
                ),
            };
            stale.then(|| {
                let lead = mismatch.as_ref().map_or(String::new(), |m| {
                    format!("prefix mismatch: {}\n", m.message)
                });
                anyhow::anyhow!(
                    "symforge update incomplete: {lead}`symforge --version` still reports {installed}, \
                     behind {target}. The resolved `symforge` is not the one just installed. Likely causes:\n  \
                     - a stale platform package {pkg} the launcher resolves first — rerun `symforge update`\n  \
                     - a PATH-shadowing install — run `which -a symforge`; a root /usr/local copy can win over your npm prefix\n  \
                     - on WSL, a Windows npm prefix bleeding in via /mnt — put your Linux npm prefix bin ahead of /usr/local and /mnt on PATH"
                )
            })
        }
    };

    // Proactive PATH-shadow check: the version check above cannot see a
    // same-version shadow or name the exact offending path and fix.
    if let Some(report) = ops.shadow_report() {
        eprintln!("{}", crate::path_shadow::format_shadow_warning(&report));
    }

    // Re-point the harnesses that already use SymForge. Only after every one of
    // them succeeded are the retired durable-install artifacts cleared —
    // deleting the orphan while a client still references it would break it.
    let (targets, skipped) = plan_reregistration(&ops.harness_scan());
    summary.notes.extend(skipped);
    let mut all_reregistered = true;
    for target in targets {
        match ops.reregister(target) {
            Ok(()) => summary.reregistered.push(target.name),
            Err(error) => {
                all_reregistered = false;
                summary.notes.push(format!(
                    "skipped: re-registering {}: {error:#}",
                    target.name
                ));
            }
        }
    }
    if !all_reregistered {
        summary.notes.push(
            "skipped: removing retired durable-install leftovers (a re-registration failed)"
                .to_string(),
        );
    }
    summary
        .notes
        .extend(ops.reconcile_durable(all_reregistered));
    if let Some(old) = old_format
        && ops.index_format().is_some_and(|new| new != old)
    {
        summary.notes.push(
            "the index format changed: existing indexes will be rebuilt once on first use"
                .to_string(),
        );
    }
    match launcher_problem {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Prove the binary at the install path works: it reports a version, a daemon
/// of that version serves, and it answers a harness `initialize`. After a swap
/// a daemon that will not start is a failure; without one it is only reported
/// (sessions start the daemon on demand).
fn verify_live(
    ops: &mut impl UpdateOps,
    summary: &mut UpdateSummary,
    swapped: bool,
) -> anyhow::Result<()> {
    summary.new_version = match ops.live_version() {
        InstalledProbe::Version(version) => version,
        InstalledProbe::LauncherFailed(detail) => bail!(
            "symforge update incomplete: the binary at the install path did not report a version:\n  {detail}"
        ),
        InstalledProbe::Unprobeable => {
            bail!("symforge update incomplete: the binary at the install path could not be run")
        }
    };
    match ops.restart_daemon(&summary.new_version) {
        Ok(daemon) => summary.daemon = Some(Ok(daemon)),
        Err(error) => {
            summary.daemon = Some(Err(format!("{error:#}")));
            if swapped {
                return Err(error.context("the daemon did not start from the new binary"));
            }
        }
    }
    if let Err(error) = ops.verify_initialize() {
        summary.initialize = Some(Err(format!("{error:#}")));
        return Err(error.context(
            "the binary at the install path did not answer a harness `initialize`; new sessions \
             will fail until this is fixed",
        ));
    }
    summary.initialize = Some(Ok(()));
    Ok(())
}

/// Undo a swap after `error`, and say what state the install is left in.
fn roll_back(
    ops: &mut impl UpdateOps,
    summary: &mut UpdateSummary,
    error: anyhow::Error,
) -> anyhow::Error {
    match ops.roll_back() {
        Ok(()) => {
            summary.swap = SwapState::RolledBack;
            error.context(format!(
                "symforge update failed; the previous version ({}) was restored. The daemon starts \
                 again with the next session. Rerun `symforge update` to retry",
                summary.old_version
            ))
        }
        Err(restore) => error.context(format!(
            "symforge update failed, and restoring the previous version failed too: {restore:#}"
        )),
    }
}

/// Build the child command `update` uses to re-register one harness. It runs
/// the NEW binary's `init` in explicit user-scope mode: user-profile files only,
/// never project-scope repair or project-local writes. The env flag keeps an
/// older live binary (which ignores unknown env) runnable instead of failing
/// its argument parser on a new CLI switch.
fn reregister_command(
    live_binary: &Path,
    slug: &str,
    surface: Option<crate::cli::InitSurface>,
) -> std::process::Command {
    let mut command = crate::process_util::hidden_command(live_binary);
    command
        .args(["init", "--client", slug])
        .args(
            surface
                .map(|s| ["--surface", s.as_str()])
                .into_iter()
                .flatten(),
        )
        .env(crate::cli::init::USER_SCOPE_ENV, "1")
        .env_remove(crate::discovery::WORKSPACE_ROOT_ENV)
        .stdin(Stdio::null());
    command
}

/// Test seam: run the same re-registration child `update` spawns, with an
/// explicit working folder (which may stand for an old real profile) and
/// captured output. The child resolves its own home from HOME / USERPROFILE,
/// so tests can redirect it to a throwaway folder and assert the working folder
/// is untouched. Returns stdout followed by stderr on success.
#[cfg(feature = "__test-internals")]
pub fn reregister_harness_for_test(
    live_binary: &Path,
    current_dir: &Path,
    slug: &str,
    surface: Option<crate::cli::InitSurface>,
) -> anyhow::Result<String> {
    let output = reregister_command(live_binary, slug, surface)
        .current_dir(current_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("starting `{} init --client {slug}`", live_binary.display()))?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    anyhow::ensure!(
        output.status.success(),
        "`symforge init --client {slug}` exited with {}: {text}",
        output.status
    );
    Ok(text)
}

fn invocation_text(program: &str, args: &[&str]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(program.to_string());
    parts.extend(args.iter().map(|arg| (*arg).to_string()));
    parts.join(" ")
}

/// Native Win32 fallback for moving a file aside. `unsafe` here is FFI-only,
/// justified by a SAFETY comment; the crate-level `unsafe_code = "deny"` is
/// opted out per-item, matching the repo's test-env precedent.
#[cfg(windows)]
mod windows_native {
    /// Build a NUL-terminated UTF-16 buffer for a Win32 wide-string path arg.
    fn to_wide(path: &std::path::Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Move `src` to `dst` via `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` — the
    /// fallback when `std::fs::rename` fails. Renaming a running `.exe` aside
    /// needs only DELETE access, so it succeeds where an overwrite-in-place is
    /// refused. Same-volume only (no `COPY_ALLOWED`): a locked image can be
    /// renamed within its volume but never block-copied across one.
    #[allow(unsafe_code)]
    pub(super) fn move_file_replace_existing(
        src: &std::path::Path,
        dst: &std::path::Path,
    ) -> std::io::Result<()> {
        use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};
        let src_w = to_wide(src);
        let dst_w = to_wide(dst);
        // SAFETY: `src_w`/`dst_w` are NUL-terminated UTF-16 buffers that outlive
        // this call; the PCWSTR wrappers only borrow their pointers for the
        // duration of MoveFileExW. MOVEFILE_REPLACE_EXISTING is a valid flag; the
        // call returns a Result we map into an io::Error.
        unsafe {
            MoveFileExW(
                windows::core::PCWSTR(src_w.as_ptr()),
                windows::core::PCWSTR(dst_w.as_ptr()),
                MOVEFILE_REPLACE_EXISTING,
            )
        }
        .map_err(|e| std::io::Error::other(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records every side effect in order so tests can assert sequencing.
    struct FakeOps {
        events: Vec<String>,
        latest: Option<String>,
        /// Successive `live_version` answers: before the swap, then after.
        live: Vec<InstalledProbe>,
        stage_result: bool,
        stage_output: String,
        staged: InstalledProbe,
        stop: Result<String, String>,
        installed: InstalledProbe,
        wrapper: Option<String>,
        swap_fails: bool,
        roll_back: Result<(), String>,
        daemon: Result<InstalledDaemon, String>,
        initialize: Result<(), String>,
        scan: Vec<(HarnessId, HarnessState)>,
        reregister_fails: Vec<&'static str>,
        grok_entry: EntryKind,
        omp_entry: EntryKind,
        reconciled_with: Option<bool>,
        shadow: Option<crate::path_shadow::ShadowReport>,
        mismatch: Option<PrefixMismatch>,
        /// `index_format` answers before and after the swap.
        index_formats: (Option<u32>, Option<u32>),
    }

    impl Default for FakeOps {
        fn default() -> Self {
            Self {
                events: Vec::new(),
                latest: Some("7.15.4".to_string()),
                live: vec![
                    InstalledProbe::Version("7.15.3".to_string()),
                    InstalledProbe::Version("7.15.4".to_string()),
                ],
                stage_result: true,
                stage_output: String::new(),
                staged: InstalledProbe::Version("7.15.4".to_string()),
                stop: Ok("stopped the daemon (pid 7)".to_string()),
                installed: InstalledProbe::Version("7.15.4".to_string()),
                wrapper: Some("7.15.3".to_string()),
                swap_fails: false,
                roll_back: Ok(()),
                daemon: Ok(InstalledDaemon::Running {
                    port: 4242,
                    started: true,
                }),
                initialize: Ok(()),
                scan: vec![
                    (HarnessId::ClaudeCode, HarnessState::PresentCurrent),
                    (HarnessId::Cursor, HarnessState::NotInstalled),
                ],
                reregister_fails: Vec::new(),
                grok_entry: EntryKind::Absent,
                omp_entry: EntryKind::Absent,
                reconciled_with: None,
                shadow: None,
                mismatch: None,
                index_formats: (None, None),
            }
        }
    }

    impl FakeOps {
        fn happened(&self, event: &str) -> bool {
            self.events.iter().any(|e| e == event)
        }
        fn position(&self, event: &str) -> usize {
            self.events
                .iter()
                .position(|e| e == event)
                .unwrap_or_else(|| panic!("{event} never happened: {:?}", self.events))
        }
    }

    impl UpdateOps for FakeOps {
        fn index_format(&mut self) -> Option<u32> {
            if self.happened("swap") {
                self.index_formats.1
            } else {
                self.index_formats.0
            }
        }
        fn sweep_stale_staging(&mut self) -> Vec<String> {
            self.events.push("sweep".into());
            Vec::new()
        }
        fn stop_old_connectors(&mut self, version: &str) -> Vec<String> {
            self.events.push(format!("stop-connectors {version}"));
            vec!["stopped 2 session process(es)".into()]
        }
        fn stop_daemon(&mut self) -> anyhow::Result<String> {
            self.events.push("stop-daemon".into());
            self.stop.clone().map_err(|e| anyhow::anyhow!(e))
        }
        fn stage_install(
            &mut self,
            program: &str,
            specs: &[String],
        ) -> anyhow::Result<StageOutcome> {
            self.events
                .push(format!("stage {program} {}", specs.join(" ")));
            Ok(if self.stage_result {
                StageOutcome::Installed
            } else {
                StageOutcome::Failed {
                    output_tail: self.stage_output.clone(),
                }
            })
        }
        fn staged_version(&mut self) -> InstalledProbe {
            self.staged.clone()
        }
        fn swap_staged_into_place(&mut self) -> anyhow::Result<Vec<String>> {
            self.events.push("swap".into());
            if self.swap_fails {
                bail!("moving package.json: the process cannot access the file");
            }
            Ok(Vec::new())
        }
        fn roll_back(&mut self) -> anyhow::Result<()> {
            self.events.push("rollback".into());
            self.roll_back.clone().map_err(|e| anyhow::anyhow!(e))
        }
        fn wrapper_version(&mut self) -> Option<String> {
            self.wrapper.clone()
        }
        fn installed_version(&mut self) -> InstalledProbe {
            self.installed.clone()
        }
        fn latest_version(&mut self) -> Option<String> {
            self.latest.clone()
        }
        fn prune_registry(&mut self) -> Vec<String> {
            self.events.push("prune".into());
            Vec::new()
        }
        fn harness_scan(&mut self) -> HarnessScan {
            let mut scan = scan_of(&self.scan);
            scan.grok_entry = self.grok_entry;
            scan.omp_entry = self.omp_entry;
            scan
        }
        fn reregister(&mut self, target: Target) -> anyhow::Result<()> {
            self.events.push(format!("reregister {}", target.slug));
            if self.reregister_fails.contains(&target.slug) {
                bail!("init exited with 1");
            }
            Ok(())
        }
        fn reconcile_durable(&mut self, reregistered: bool) -> Vec<String> {
            self.reconciled_with = Some(reregistered);
            Vec::new()
        }
        fn shadow_report(&mut self) -> Option<crate::path_shadow::ShadowReport> {
            self.events.push("shadow".into());
            self.shadow.clone()
        }
        fn prefix_mismatch(&mut self) -> Option<PrefixMismatch> {
            self.mismatch.clone()
        }
        fn live_version(&mut self) -> InstalledProbe {
            self.events.push("live-probe".into());
            if self.live.len() > 1 {
                self.live.remove(0)
            } else {
                self.live[0].clone()
            }
        }
        fn restart_daemon(&mut self, version: &str) -> anyhow::Result<InstalledDaemon> {
            self.events.push(format!("daemon {version}"));
            self.daemon.clone().map_err(|e| anyhow::anyhow!(e))
        }
        fn verify_initialize(&mut self) -> anyhow::Result<()> {
            self.events.push("initialize".into());
            self.initialize.clone().map_err(|e| anyhow::anyhow!(e))
        }
    }

    fn scan_of(states: &[(HarnessId, HarnessState)]) -> HarnessScan {
        HarnessScan {
            statuses: states
                .iter()
                .map(|(id, state)| HarnessStatus {
                    id: *id,
                    config_path: PathBuf::from(format!("/home/you/{}.json", id.slug())),
                    format: crate::cli::harness::HarnessFormat::Json,
                    state: state.clone(),
                })
                .collect(),
            grok_entry: EntryKind::Absent,
            omp_entry: EntryKind::Absent,
            antigravity_entry: EntryKind::Absent,
            opencode_entry: EntryKind::Absent,
            kilo_user_entry: EntryKind::Absent,
            copilot_entry: EntryKind::Absent,
            cline_entry: EntryKind::Absent,
            http_attached: Vec::new(),
        }
    }

    #[test]
    fn npm_executable_is_npm_cmd_on_windows_else_npm() {
        assert_eq!(npm_executable_for_os("windows"), "npm.cmd");
        assert_eq!(npm_executable_for_os("linux"), "npm");
        assert_eq!(npm_executable_for_os("macos"), "npm");
    }

    #[test]
    fn install_specs_force_the_os_native_platform_package() {
        assert_eq!(
            install_specs("windows", "x86_64", None),
            vec!["symforge@latest", "symforge-windows-x64@latest"]
        );
        assert_eq!(
            install_specs("linux", "x86_64", None),
            vec!["symforge@latest", "symforge-linux-x64@latest"]
        );
        assert_eq!(
            install_specs("macos", "aarch64", None),
            vec!["symforge@latest", "symforge-macos-arm64@latest"]
        );
    }

    #[test]
    fn install_specs_pin_both_packages_to_a_known_latest() {
        assert_eq!(
            install_specs("windows", "x86_64", Some("11.18.2")),
            vec!["symforge@11.18.2", "symforge-windows-x64@11.18.2"]
        );
    }

    #[test]
    fn strict_semver_accepts_versions_and_refuses_anything_npm_could_misread() {
        for ok in [
            "11.18.2",
            "0.0.1",
            "1.2.3-rc.1",
            "1.2.3+build.5",
            "1.2.3-beta-1+x",
        ] {
            assert!(is_strict_semver(ok), "{ok}");
        }
        for bad in [
            "",
            "latest",
            "1.2",
            "1.2.3.4",
            "--foo",
            "^1.2.3",
            "1.2.3 ",
            "1.2.3-",
            "1.2.3;rm",
            "1.2.x",
            "v1.2.3",
            "1.2.3-a b",
            "1.2.3\n",
        ] {
            assert!(!is_strict_semver(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_malformed_registry_version_is_not_passed_to_npm() {
        let mut ops = FakeOps {
            latest: Some("--registry=http://evil".to_string()),
            ..Default::default()
        };
        let _ = orchestrate_update("linux", "x86_64", &mut ops);
        assert!(ops.happened("stage npm symforge@latest symforge-linux-x64@latest"));
        assert!(
            !ops.events.iter().any(|e| e.contains("evil")),
            "{:?}",
            ops.events
        );
    }

    #[test]
    fn a_stale_npm_resolution_names_both_versions() {
        let mut ops = FakeOps {
            latest: Some("11.18.2".to_string()),
            staged: InstalledProbe::Version("11.18.1".to_string()),
            ..Default::default()
        };
        let msg = orchestrate_update("linux", "x86_64", &mut ops)
            .expect_err("a stale staged binary is refused")
            .to_string();
        assert!(
            msg.contains(
                "npm was asked to stage exactly 11.18.2 and delivered 11.18.1; the registry may \
                 still be publishing it, so try again in a few minutes."
            ),
            "{msg}"
        );
        assert!(msg.contains("The live install was NOT touched."), "{msg}");
    }

    #[test]
    fn install_specs_falls_back_to_wrapper_only_for_unknown_target() {
        assert_eq!(
            install_specs("linux", "riscv64", None),
            vec!["symforge@latest"]
        );
        assert_eq!(
            install_specs("plan9", "x86_64", None),
            vec!["symforge@latest"]
        );
    }

    #[test]
    fn parse_symforge_version_scans_all_lines_past_leading_banner() {
        assert_eq!(
            parse_symforge_version("symforge 7.15.4\nUpdate available: 7.16.0"),
            Some("7.15.4".to_string())
        );
        // A leading banner/notice line must not hide the version.
        assert_eq!(
            parse_symforge_version("(node:1) ExperimentalWarning: blah\nsymforge 7.15.4"),
            Some("7.15.4".to_string())
        );
        assert_eq!(parse_symforge_version("no version here"), None);
        assert_eq!(parse_symforge_version(""), None);
    }

    #[test]
    fn a_rebuild_notice_needs_two_differing_index_formats() {
        for (index_formats, expected) in [
            ((Some(14), Some(15)), true),
            ((Some(15), Some(15)), false),
            ((None, Some(15)), false),
            ((Some(14), None), false),
        ] {
            let mut ops = FakeOps {
                index_formats,
                ..FakeOps::default()
            };
            let mut summary = UpdateSummary::default();
            update_steps("linux", "x86_64", &mut ops, &mut summary).expect("update succeeds");
            assert_eq!(
                summary.render().contains("indexes will be rebuilt"),
                expected,
                "{index_formats:?}"
            );
        }
    }

    #[test]
    fn orchestrate_update_runs_full_sequence_on_success() {
        let mut ops = FakeOps::default();
        orchestrate_update("linux", "x86_64", &mut ops).expect("update should succeed");

        let stage = ops.position("stage npm symforge@7.15.4 symforge-linux-x64@7.15.4");
        let stop = ops.position("stop-daemon");
        let swap = ops.position("swap");
        let daemon = ops.position("daemon 7.15.4");
        let initialize = ops.position("initialize");
        let reregister = ops.position("reregister claude");
        assert!(ops.position("prune") < stage, "cruft is pruned first");
        assert!(
            stage < stop && stop + 1 == swap,
            "the daemon stops only once the staged binary is verified, right before the swap: {:?}",
            ops.events
        );
        assert!(swap < daemon && daemon < initialize && initialize < reregister);
        assert_eq!(ops.reconciled_with, Some(true));
        let stops: Vec<_> = ops
            .events
            .iter()
            .filter(|e| e.contains("stop") || e.contains("kill"))
            .collect();
        assert_eq!(
            stops,
            ["stop-daemon", "stop-connectors 7.15.4"],
            "{:?}",
            ops.events
        );
    }

    #[test]
    fn orchestrate_update_warns_but_succeeds_when_a_same_version_shadow_wins() {
        let mut ops = FakeOps {
            shadow: Some(crate::path_shadow::ShadowReport {
                our_path: PathBuf::from("/home/you/.npm-global/bin/symforge"),
                our_version: Some("7.15.4".to_string()),
                shadow_path: PathBuf::from("/usr/local/bin/symforge"),
                shadow_version: Some("7.15.4".to_string()),
                kind: crate::path_shadow::ShadowKind::RootSystem,
            }),
            ..Default::default()
        };
        orchestrate_update("linux", "x86_64", &mut ops)
            .expect("a same-version shadow is advisory, not fatal");
        assert!(ops.position("swap") < ops.position("shadow"));
        assert!(ops.happened("reregister claude"));
    }

    #[test]
    fn launcher_path_in_prefix_maps_per_os_layout() {
        // Windows: npm places the shim at the prefix root.
        assert_eq!(
            launcher_path_in_prefix(std::path::Path::new("C:/npm-prefix"), "windows"),
            std::path::Path::new("C:/npm-prefix").join("symforge.cmd")
        );
        // Unix: conventional <prefix>/bin/<name>.
        assert_eq!(
            launcher_path_in_prefix(std::path::Path::new("/home/you/.npm-global"), "linux"),
            std::path::Path::new("/home/you/.npm-global/bin/symforge")
        );
    }

    #[test]
    fn npm_prefix_of_exe_reads_the_unix_global_layout() {
        let wrapper_nested = Path::new(
            "/home/box/.npm-global/lib/node_modules/symforge/node_modules/symforge-linux-x64/bin/symforge",
        );
        let platform_beside =
            Path::new("/home/box/.npm-global/lib/node_modules/symforge-linux-x64/bin/symforge");
        for exe in [wrapper_nested, platform_beside] {
            assert_eq!(
                npm_prefix_of_exe(exe, "linux"),
                Some(PathBuf::from("/home/box/.npm-global")),
                "{exe:?}"
            );
        }
    }

    #[test]
    fn npm_prefix_of_exe_reads_the_windows_global_layout() {
        let exe = Path::new(
            "C:/Users/me/AppData/Roaming/npm/node_modules/symforge/node_modules/symforge-windows-x64/bin/symforge.exe",
        );
        assert_eq!(
            npm_prefix_of_exe(exe, "windows"),
            Some(PathBuf::from("C:/Users/me/AppData/Roaming/npm"))
        );
    }

    #[test]
    fn npm_prefix_of_exe_ignores_trees_that_are_not_a_global_npm_install() {
        for (exe, os) in [
            ("/home/box/.cargo/bin/symforge", "linux"),
            ("/usr/local/bin/symforge", "linux"),
            // A project-local package is not a prefix to update on Unix.
            ("/work/app/node_modules/symforge/bin/symforge", "linux"),
            // An unrelated package under a global tree.
            (
                "/home/box/.npm-global/lib/node_modules/other/bin/symforge",
                "linux",
            ),
            ("C:/tools/symforge/symforge.exe", "windows"),
        ] {
            assert_eq!(npm_prefix_of_exe(Path::new(exe), os), None, "{exe}");
        }
    }

    #[test]
    fn update_prefix_follows_the_running_copy_and_names_npm_config_prefix() {
        let running = PathBuf::from("/home/box/.npm-global");
        let global = PathBuf::from("/home/box/.local");
        let (chosen, mismatch) = choose_update_prefix(
            Some(running.clone()),
            Some(global),
            Some("/home/box/.local"),
        )
        .expect("a prefix is chosen");
        assert_eq!(chosen, running);
        let mismatch = mismatch.expect("differing prefixes are reported");
        assert_eq!(mismatch.install_prefix, running);
        let msg = mismatch.message;
        assert!(
            msg.contains("/home/box/.npm-global") && msg.contains("/home/box/.local"),
            "{msg}"
        );
        assert!(msg.contains("NPM_CONFIG_PREFIX"), "{msg}");

        let (_, without_env) =
            choose_update_prefix(Some(PathBuf::from("/a")), Some(PathBuf::from("/b")), None)
                .expect("a prefix is chosen");
        let msg = without_env.expect("reported").message;
        assert!(
            msg.contains("npmrc") && !msg.contains("NPM_CONFIG_PREFIX"),
            "{msg}"
        );
    }

    #[test]
    fn update_prefix_keeps_todays_behaviour_outside_an_npm_tree() {
        let global = PathBuf::from("/home/box/.local");
        assert_eq!(
            choose_update_prefix(None, Some(global.clone()), None),
            Some((global.clone(), None))
        );
        assert_eq!(
            choose_update_prefix(Some(global.clone()), Some(global.clone()), None),
            Some((global, None))
        );
        assert_eq!(choose_update_prefix(None, None, None), None);
    }

    #[test]
    fn orchestrate_update_leads_a_stale_failure_with_the_prefix_mismatch() {
        let mut ops = FakeOps {
            installed: InstalledProbe::Version("7.15.2".to_string()),
            mismatch: choose_update_prefix(
                Some(PathBuf::from("/home/box/.npm-global")),
                Some(PathBuf::from("/home/box/.local")),
                Some("/home/box/.local"),
            )
            .and_then(|(_, m)| m),
            ..Default::default()
        };
        let err = orchestrate_update("linux", "x86_64", &mut ops)
            .expect_err("a stale resolved version must fail");
        let msg = err.to_string();
        assert!(
            msg.starts_with("symforge update incomplete: prefix mismatch:"),
            "{msg}"
        );
        assert!(msg.contains("NPM_CONFIG_PREFIX"), "{msg}");
    }

    #[test]
    fn a_failed_staging_install_advises_the_running_prefix_when_it_differs() {
        let mut ops = FakeOps {
            stage_result: false,
            mismatch: choose_update_prefix(
                Some(PathBuf::from("/home/box/.npm-global")),
                Some(PathBuf::from("/home/box/.local")),
                None,
            )
            .and_then(|(_, m)| m),
            ..Default::default()
        };
        let msg = orchestrate_update("linux", "x86_64", &mut ops)
            .expect_err("staging failed")
            .to_string();
        assert!(
            msg.contains("npm install -g --prefix /home/box/.npm-global symforge@7.15.4"),
            "{msg}"
        );
    }

    #[test]
    fn orchestrate_update_uses_npm_cmd_and_windows_package_on_windows() {
        let mut ops = FakeOps::default();
        orchestrate_update("windows", "x86_64", &mut ops).expect("update should succeed");

        assert!(ops.happened("stage npm.cmd symforge@7.15.4 symforge-windows-x64@7.15.4"));
    }

    #[test]
    fn orchestrate_update_reports_failed_npm_without_reregistering() {
        let mut ops = FakeOps {
            stage_result: false,
            ..Default::default()
        };
        let err = orchestrate_update("windows", "x86_64", &mut ops)
            .expect_err("a failed staging install is reported");
        let msg = err.to_string();
        assert!(msg.contains("NOT touched"), "{msg}");
        assert!(msg.contains("npm install -g symforge@7.15.4"), "{msg}");
        assert!(
            !msg.contains("-g symforge@7.15.4 symforge-windows"),
            "{msg}"
        );
        assert!(ops.happened("prune"), "prune runs even when staging fails");
        assert!(!ops.happened("swap") && !ops.happened("stop-daemon"));
        assert!(!ops.events.iter().any(|e| e.starts_with("daemon")));
        assert!(!ops.events.iter().any(|e| e.starts_with("reregister")));
        assert_eq!(ops.reconciled_with, None);
    }

    fn failed_stage_message(output: &str) -> String {
        let mut ops = FakeOps {
            stage_result: false,
            stage_output: output.to_string(),
            ..Default::default()
        };
        orchestrate_update("windows", "x86_64", &mut ops)
            .expect_err("a failed staging install is reported")
            .to_string()
    }

    const RETRY_SENTENCE: &str = "retry in a few minutes";

    #[test]
    fn a_failed_stage_shows_npm_404_and_the_retry_hint() {
        let msg = failed_stage_message(
            "npm error code E404\n\
             npm error 404 Not Found - GET https://registry.npmjs.org/symforge-windows-x64/-/symforge-windows-x64-7.15.4.tgz",
        );
        assert!(msg.contains("npm said:"), "{msg}");
        assert!(msg.contains("npm error code E404"), "{msg}");
        assert!(
            msg.contains("404 Not Found - GET https://registry.npmjs.org/symforge-windows-x64/-/"),
            "{msg}"
        );
        assert!(msg.contains(RETRY_SENTENCE), "{msg}");
        assert!(msg.contains("NOT touched"), "{msg}");
    }

    #[test]
    fn a_failed_stage_with_another_error_shows_it_without_the_retry_hint() {
        let msg = failed_stage_message("npm error code EACCES");
        assert!(msg.contains("npm error code EACCES"), "{msg}");
        assert!(!msg.contains(RETRY_SENTENCE), "{msg}");
    }

    #[test]
    fn a_failed_stage_with_no_output_says_npm_printed_nothing() {
        let msg = failed_stage_message("");
        assert!(msg.contains("No npm output was captured"), "{msg}");
        assert!(!msg.contains("npm said:"), "{msg}");
        assert!(!msg.contains(RETRY_SENTENCE), "{msg}");
    }

    #[test]
    fn run_staged_install_captures_stderr_of_a_failing_child() {
        #[cfg(windows)]
        let (program, args) = ("cmd", ["/C", "echo marker 1>&2 & exit /b 3"]);
        #[cfg(not(windows))]
        let (program, args) = ("sh", ["-c", "echo marker >&2; exit 3"]);
        let outcome = run_staged_install(
            program,
            &args,
            Instant::now() + Duration::from_secs(30),
            Duration::from_millis(10),
        )
        .expect("the child spawns");
        match outcome {
            StageOutcome::Failed { output_tail } => {
                assert!(output_tail.contains("marker"), "{output_tail:?}")
            }
            StageOutcome::Installed => panic!("a non-zero exit must be Failed"),
        }
    }

    #[test]
    fn run_staged_install_does_not_wait_on_a_grandchild_holding_the_pipes() {
        // The child exits at once; its background grandchild keeps the output
        // pipes open for ~20 s. Joining the readers would block that long.
        #[cfg(windows)]
        let (program, args) = ("cmd", ["/C", "start /b ping -n 20 127.0.0.1 & exit /b 1"]);
        #[cfg(not(windows))]
        let (program, args) = ("sh", ["-c", "sleep 20 & exit 1"]);
        let started = Instant::now();
        let outcome = run_staged_install(
            program,
            &args,
            Instant::now() + Duration::from_secs(30),
            Duration::from_millis(10),
        )
        .expect("the child spawns");
        assert!(matches!(outcome, StageOutcome::Failed { .. }));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "returned after {:?}; the readers must be detached, not joined",
            started.elapsed()
        );
    }

    #[test]
    fn orchestrate_update_prunes_registry_before_install_on_success() {
        let mut ops = FakeOps::default();

        orchestrate_update("linux", "x86_64", &mut ops).expect("update should succeed");

        let prunes = ops.events.iter().filter(|e| *e == "prune").count();
        assert_eq!(prunes, 1, "prune runs exactly once");
        assert!(
            ops.position("prune")
                < ops.position("stage npm symforge@7.15.4 symforge-linux-x64@7.15.4"),
            "prune precedes the npm swap"
        );
    }

    #[test]
    fn orchestrate_update_fails_loudly_when_resolved_version_stays_stale() {
        let mut ops = FakeOps {
            installed: InstalledProbe::Version("7.15.2".to_string()),
            ..Default::default()
        };
        let err = orchestrate_update("linux", "x86_64", &mut ops)
            .expect_err("stale resolved version must fail loudly");
        let msg = err.to_string();
        assert!(msg.contains("incomplete"), "{msg}");
        assert!(msg.contains("7.15.2") && msg.contains("7.15.4"), "{msg}");
        assert!(msg.contains("PATH-shadowing"), "{msg}");
        assert!(
            ops.happened("reregister claude"),
            "the PATH launcher is not what harnesses spawn; it must not block them: {:?}",
            ops.events
        );
    }

    #[test]
    fn orchestrate_update_bails_on_launcher_failure_surfacing_stderr() {
        let mut ops = FakeOps {
            installed: InstalledProbe::LauncherFailed(
                "symforge: platform package symforge-linux-x64 not found".to_string(),
            ),
            ..Default::default()
        };
        let err = orchestrate_update("linux", "x86_64", &mut ops)
            .expect_err("a launcher that cannot resolve a binary must fail loudly");
        let msg = err.to_string();
        assert!(msg.contains("could not resolve a native binary"), "{msg}");
        assert!(msg.contains("symforge-linux-x64 not found"), "{msg}");
        assert!(ops.happened("daemon 7.15.4") && ops.happened("reregister claude"));
    }

    #[test]
    fn orchestrate_update_floors_against_running_version_when_registry_offline() {
        let mut ops = FakeOps {
            latest: None,
            live: vec![
                InstalledProbe::Unprobeable,
                InstalledProbe::Version("0.0.1".to_string()),
            ],
            staged: InstalledProbe::Version("0.0.1".to_string()),
            installed: InstalledProbe::Version("0.0.1".to_string()),
            ..Default::default()
        };
        let err = orchestrate_update("linux", "x86_64", &mut ops)
            .expect_err("a binary older than the running update binary must fail even offline");
        assert!(err.to_string().contains("incomplete"), "{err:?}");
    }

    #[test]
    fn orchestrate_update_warns_but_succeeds_when_probe_is_unavailable() {
        let mut ops = FakeOps {
            installed: InstalledProbe::Unprobeable,
            ..Default::default()
        };
        orchestrate_update("linux", "x86_64", &mut ops)
            .expect("an unprobeable launcher must not fail an otherwise-verified update");
        assert!(ops.happened("reregister claude"));
        assert_eq!(ops.reconciled_with, Some(true));
    }

    #[test]
    fn orchestrate_update_does_not_remove_orphan_when_reregistration_fails() {
        let mut ops = FakeOps {
            reregister_fails: vec!["claude"],
            ..Default::default()
        };
        orchestrate_update("linux", "x86_64", &mut ops).expect("update should still succeed");
        assert_eq!(
            ops.reconciled_with,
            Some(false),
            "failed re-registration must prevent orphan removal"
        );
    }

    #[test]
    fn install_invocation_uses_no_shell_wrappers() {
        let args = staging_install_args(
            Path::new("C:/npm/.symforge-update-staging"),
            &install_specs("windows", "x86_64", None),
        );
        let text = invocation_text(
            npm_executable_for_os("windows"),
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .to_ascii_lowercase();
        assert!(!text.contains("powershell"));
        assert!(!text.contains("cmd /c"));
        assert!(!text.contains("executionpolicy"));
    }

    #[test]
    fn a_failed_daemon_stop_is_reported_and_the_restart_still_runs() {
        let mut ops = FakeOps {
            stop: Err("reading daemon port file: access denied".to_string()),
            ..Default::default()
        };
        orchestrate_update("linux", "x86_64", &mut ops).expect("update should succeed");
        assert!(ops.position("swap") < ops.position("daemon 7.15.4"));
    }

    #[test]
    fn orchestrate_update_skips_the_swap_when_the_live_binary_is_latest_but_still_verifies() {
        let mut ops = FakeOps {
            live: vec![InstalledProbe::Version("7.15.4".to_string())],
            wrapper: Some("7.15.4".to_string()),
            ..Default::default()
        };
        orchestrate_update("windows", "x86_64", &mut ops).expect("an up-to-date update succeeds");

        assert!(
            !ops.events.iter().any(|e| e.starts_with("stage")),
            "{:?}",
            ops.events
        );
        assert!(!ops.happened("swap"));
        assert!(
            !ops.happened("stop-daemon"),
            "nothing is stopped when nothing is swapped"
        );
        assert!(
            ops.happened("daemon 7.15.4"),
            "post-verify still restarts/ensures the daemon"
        );
        assert!(
            ops.happened("initialize"),
            "post-verify still replays initialize"
        );
    }

    #[test]
    fn orchestrate_update_never_short_circuits_without_a_registry_answer() {
        let mut ops = FakeOps {
            latest: None,
            live: vec![InstalledProbe::Version(
                env!("CARGO_PKG_VERSION").to_string(),
            )],
            staged: InstalledProbe::Version(env!("CARGO_PKG_VERSION").to_string()),
            installed: InstalledProbe::Version(env!("CARGO_PKG_VERSION").to_string()),
            ..Default::default()
        };
        orchestrate_update("linux", "x86_64", &mut ops).expect("update should succeed");
        assert!(ops.happened("swap"), "equal-to-unknown is not up to date");
    }

    #[test]
    fn a_staged_binary_behind_the_registry_aborts_before_the_swap() {
        let mut ops = FakeOps {
            staged: InstalledProbe::Version("7.15.2".to_string()),
            ..Default::default()
        };
        let err = orchestrate_update("linux", "x86_64", &mut ops)
            .expect_err("a stale staged binary must not be swapped in");
        assert!(err.to_string().contains("7.15.2"), "{err}");
        assert!(!ops.happened("swap") && !ops.happened("stop-daemon"));
    }

    #[test]
    fn a_silent_new_binary_fails_the_update_loudly_and_skips_reregistration() {
        let mut ops = FakeOps {
            initialize: Err("no `initialize` result within 10s".to_string()),
            ..Default::default()
        };
        let err = orchestrate_update("linux", "x86_64", &mut ops)
            .expect_err("an unanswered initialize must fail the update");
        assert!(format!("{err:#}").contains("initialize"), "{err:#}");
        assert!(!ops.events.iter().any(|e| e.starts_with("reregister")));
        assert_eq!(ops.reconciled_with, None);
        assert!(
            ops.position("initialize") < ops.position("rollback"),
            "{:?}",
            ops.events
        );
        assert_eq!(
            ops.events.iter().filter(|e| *e == "stop-daemon").count(),
            2,
            "the daemon started from the new binary is stopped before the restore: {:?}",
            ops.events
        );
        assert!(format!("{err:#}").contains("was restored"), "{err:#}");
    }

    #[test]
    fn a_daemon_restart_failure_is_reported_not_swallowed() {
        let mut ops = FakeOps {
            live: vec![InstalledProbe::Version("7.15.4".to_string())],
            wrapper: Some("7.15.4".to_string()),
            daemon: Err("auto-spawn disabled".to_string()),
            ..Default::default()
        };
        // Nothing was swapped and clients spawn the daemon on demand, so the
        // update succeeds; the summary carries the failure.
        let mut summary = UpdateSummary::default();
        update_steps("linux", "x86_64", &mut ops, &mut summary).expect("update should succeed");
        assert!(ops.happened("initialize"));
        assert_eq!(summary.daemon, Some(Err("auto-spawn disabled".to_string())));
    }

    #[test]
    fn a_daemon_that_will_not_start_after_a_swap_rolls_the_swap_back() {
        let mut ops = FakeOps {
            daemon: Err("timed out waiting for symforge daemon to become ready".to_string()),
            ..Default::default()
        };
        let mut summary = UpdateSummary::default();
        let err = update_steps("linux", "x86_64", &mut ops, &mut summary)
            .expect_err("a daemon that will not start from the new binary fails the update");
        assert!(ops.position("daemon 7.15.4") < ops.position("rollback"));
        assert!(!ops.happened("initialize") && !ops.happened("reregister claude"));
        assert_eq!(summary.swap, SwapState::RolledBack);
        assert!(
            format!("{err:#}").contains("did not start from the new binary"),
            "{err:#}"
        );
    }

    #[test]
    fn a_daemon_restart_refused_by_policy_after_a_swap_keeps_the_new_binary() {
        let mut ops = FakeOps {
            daemon: Ok(InstalledDaemon::Skipped(
                "SYMFORGE_DAEMON_AUTOSPAWN is off".to_string(),
            )),
            ..Default::default()
        };
        let mut summary = UpdateSummary::default();
        update_steps("linux", "x86_64", &mut ops, &mut summary)
            .expect("a policy refusal is not a broken binary");
        assert!(!ops.happened("rollback"), "{:?}", ops.events);
        assert!(ops.happened("initialize") && ops.happened("reregister claude"));
        assert_eq!(summary.swap, SwapState::Swapped);
        assert!(
            summary
                .render()
                .contains("daemon restarted: no, skipped (SYMFORGE_DAEMON_AUTOSPAWN is off)"),
            "{}",
            summary.render()
        );
    }

    #[test]
    fn offline_a_staged_copy_of_what_is_installed_is_not_swapped() {
        let running = env!("CARGO_PKG_VERSION").to_string();
        let mut ops = FakeOps {
            latest: None,
            live: vec![InstalledProbe::Version(running.clone())],
            wrapper: Some(running.clone()),
            staged: InstalledProbe::Version(running.clone()),
            installed: InstalledProbe::Version(running),
            ..Default::default()
        };
        let mut summary = UpdateSummary::default();
        update_steps("linux", "x86_64", &mut ops, &mut summary)
            .expect("nothing to do is a success");
        assert!(
            !ops.happened("stop-daemon") && !ops.happened("swap"),
            "{:?}",
            ops.events
        );
        assert!(ops.happened("initialize"));
        assert!(
            summary
                .render()
                .contains("npm staged this same version; swap skipped"),
            "{}",
            summary.render()
        );
    }

    #[test]
    fn a_failed_swap_is_rolled_back_and_a_failed_rollback_is_never_reported_unchanged() {
        let mut ops = FakeOps {
            swap_fails: true,
            ..Default::default()
        };
        let mut summary = UpdateSummary::default();
        update_steps("linux", "x86_64", &mut ops, &mut summary).expect_err("the swap failed");
        assert!(ops.position("swap") < ops.position("rollback"));
        assert_eq!(summary.swap, SwapState::RolledBack);
        assert!(!ops.events.iter().any(|e| e.starts_with("daemon ")));

        let mut ops = FakeOps {
            swap_fails: true,
            roll_back: Err(
                "could not restore 1 file(s); the previous version's files are kept in \
                 /npm/.symforge-update-stale"
                    .to_string(),
            ),
            ..Default::default()
        };
        let mut summary = UpdateSummary::default();
        let err =
            update_steps("linux", "x86_64", &mut ops, &mut summary).expect_err("the swap failed");
        assert_eq!(summary.swap, SwapState::Started);
        let text = summary.render();
        assert!(
            text.contains("7.15.3 -> 7.15.4 INCOMPLETE") && !text.contains("unchanged"),
            "{text}"
        );
        assert!(
            format!("{err:#}").contains("/npm/.symforge-update-stale"),
            "the error names where the previous files are: {err:#}"
        );
    }

    #[test]
    fn the_previous_versions_kept_by_a_swap_are_swept_only_after_verification() {
        let mut ops = FakeOps::default();
        orchestrate_update("linux", "x86_64", &mut ops).expect("update should succeed");
        assert!(ops.position("initialize") < ops.position("sweep"));

        let mut ops = FakeOps {
            initialize: Err("no `initialize` result within 10s".to_string()),
            ..Default::default()
        };
        orchestrate_update("linux", "x86_64", &mut ops).expect_err("verification failed");
        assert!(
            !ops.happened("sweep"),
            "the kept copies are what the rollback restores: {:?}",
            ops.events
        );
    }

    #[test]
    fn a_wrapper_behind_the_registry_is_swapped_even_when_the_binary_is_current() {
        let mut ops = FakeOps {
            live: vec![InstalledProbe::Version("7.15.4".to_string())],
            wrapper: Some("7.15.3".to_string()),
            ..Default::default()
        };
        orchestrate_update("linux", "x86_64", &mut ops).expect("update should succeed");
        assert!(ops.happened("swap"), "{:?}", ops.events);
    }

    #[test]
    fn a_live_binary_ahead_of_the_registry_is_never_replaced() {
        let mut ops = FakeOps {
            live: vec![InstalledProbe::Version("7.16.0".to_string())],
            wrapper: Some("7.16.0".to_string()),
            ..Default::default()
        };
        orchestrate_update("linux", "x86_64", &mut ops).expect("nothing to do is a success");
        assert!(!ops.events.iter().any(|e| e.starts_with("stage")));
        assert!(!ops.happened("swap"));
    }

    #[test]
    fn a_staged_binary_older_than_the_live_one_is_refused_when_the_registry_is_unreachable() {
        let mut ops = FakeOps {
            latest: None,
            live: vec![InstalledProbe::Version("7.15.4".to_string())],
            staged: InstalledProbe::Version("7.15.3".to_string()),
            ..Default::default()
        };
        let err = orchestrate_update("linux", "x86_64", &mut ops)
            .expect_err("an older staged binary must not replace a newer live one");
        assert!(err.to_string().contains("does not downgrade"), "{err}");
        assert!(!ops.happened("swap") && !ops.happened("stop-daemon"));
    }

    fn names(targets: &[Target]) -> Vec<&'static str> {
        targets.iter().map(|target| target.slug).collect()
    }

    #[test]
    fn plan_reregistration_skips_http_attached_harnesses() {
        let mut scan = scan_of(&[
            (HarnessId::ClaudeCode, HarnessState::PresentCurrent),
            (
                HarnessId::Cursor,
                HarnessState::PresentStale(crate::cli::harness::StaleFields::Url),
            ),
        ]);
        scan.http_attached = vec![HarnessId::Cursor];

        let (targets, notes) = plan_reregistration(&scan);

        assert_eq!(names(&targets), vec!["claude"]);
        let text = notes.join("\n");
        assert!(text.contains("Cursor (it attaches over HTTP"), "{text}");
    }

    #[test]
    fn plan_reregistration_touches_only_clients_that_already_use_symforge() {
        let mut scan = scan_of(&[
            (HarnessId::ClaudeCode, HarnessState::PresentCurrent),
            (
                HarnessId::Codex,
                HarnessState::PresentStale(crate::cli::harness::StaleFields::Url),
            ),
            (HarnessId::Gemini, HarnessState::NotInstalled),
            (HarnessId::Cursor, HarnessState::Absent),
            (
                HarnessId::ClaudeDesktop,
                HarnessState::Malformed("expected `=`, found `sk-secret`".to_string()),
            ),
            (HarnessId::KiloCode, HarnessState::PresentCurrent),
        ]);
        scan.grok_entry = EntryKind::Stdio;
        scan.omp_entry = EntryKind::Stdio;

        let (targets, skipped) = plan_reregistration(&scan);

        assert_eq!(names(&targets), vec!["claude", "codex", "grok", "omp"]);
        assert_eq!(targets[2].name, "Grok");
        assert_eq!(targets[3].name, "Oh My Pi");
        let text = skipped.join("\n");
        assert!(
            text.contains("Claude Desktop") && text.contains("does not parse"),
            "{text}"
        );
        assert!(
            !text.contains("sk-secret"),
            "a parse error can quote a credential and must not be echoed: {text}"
        );
        assert!(
            text.contains("Kilo Code") && text.contains("project-local"),
            "{text}"
        );
        assert!(
            !text.contains("Gemini")
                && !text.contains("Cursor")
                && !text.contains("Grok")
                && !text.contains("Oh My Pi"),
            "{text}"
        );
    }

    #[test]
    fn plan_reregistration_skips_remote_grok_and_omp_entries_with_a_note() {
        let mut scan = scan_of(&[]);
        scan.grok_entry = EntryKind::Remote;
        scan.omp_entry = EntryKind::Remote;
        let (targets, notes) = plan_reregistration(&scan);
        assert!(targets.is_empty(), "{targets:?}");
        let text = notes.join("\n");
        assert!(text.contains("Grok (it attaches over HTTP"), "{text}");
        assert!(text.contains("Oh My Pi (it attaches over HTTP"), "{text}");
    }

    #[test]
    fn plan_reregistration_without_a_grok_or_omp_entry_is_silent() {
        let (targets, notes) = plan_reregistration(&scan_of(&[]));
        assert!(
            targets.is_empty() && notes.is_empty(),
            "{targets:?} {notes:?}"
        );
    }

    #[test]
    fn orchestrate_update_reregisters_grok_and_omp_and_reports_their_failure() {
        let mut ops = FakeOps {
            reregister_fails: vec!["omp"],
            grok_entry: EntryKind::Stdio,
            omp_entry: EntryKind::Stdio,
            ..Default::default()
        };
        let mut summary = UpdateSummary::default();
        update_steps("linux", "x86_64", &mut ops, &mut summary).expect("update succeeds");
        assert!(ops.happened("reregister grok") && ops.happened("reregister omp"));
        assert!(summary.reregistered.contains(&"Grok"));
        assert!(!summary.reregistered.contains(&"Oh My Pi"));
        assert!(
            summary
                .notes
                .iter()
                .any(|note| note.contains("re-registering Oh My Pi")),
            "{:?}",
            summary.notes
        );
        assert_eq!(ops.reconciled_with, Some(false));
    }

    #[test]
    fn plan_reregistration_includes_antigravity_opencode_kilo_user_copilot_and_cline_stdio_entries()
    {
        let mut scan = scan_of(&[]);
        scan.antigravity_entry = EntryKind::Stdio;
        scan.opencode_entry = EntryKind::Stdio;
        scan.kilo_user_entry = EntryKind::Stdio;
        scan.copilot_entry = EntryKind::Remote;
        scan.cline_entry = EntryKind::Stdio;

        let (targets, notes) = plan_reregistration(&scan);
        assert_eq!(
            names(&targets),
            vec!["antigravity", "opencode", "kilo-user", "cline"]
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("VS Code portable (it attaches over HTTP")),
            "{notes:?}"
        );
    }

    #[test]
    fn summary_renders_versions_harnesses_daemon_initialize_and_skips() {
        let summary = UpdateSummary {
            old_version: "11.2.0".to_string(),
            new_version: "11.3.0".to_string(),
            swap: SwapState::Swapped,
            reregistered: vec!["Claude Code", "Codex"],
            daemon: Some(Ok(InstalledDaemon::Running {
                port: 51234,
                started: true,
            })),
            initialize: Some(Ok(())),
            notes: vec!["skipped: re-registering Cursor: init exited with 1".to_string()],
        };
        assert_eq!(
            summary.render(),
            "symforge update summary:\n  version: 11.2.0 -> 11.3.0\n  re-registered: Claude Code, Codex\n  \
             daemon restarted: yes (port 51234)\n  binary answers initialize: yes\n  \
             skipped: re-registering Cursor: init exited with 1"
        );

        let up_to_date = UpdateSummary {
            old_version: "11.3.0".to_string(),
            new_version: "11.3.0".to_string(),
            swap: SwapState::UpToDate,
            daemon: Some(Err("auto-spawn disabled".to_string())),
            ..Default::default()
        };
        let text = up_to_date.render();
        assert!(
            text.contains("11.3.0 (already the latest; swap skipped)"),
            "{text}"
        );
        assert!(text.contains("re-registered: none"), "{text}");
        assert!(
            text.contains("daemon restarted: no (auto-spawn disabled)"),
            "{text}"
        );
        assert!(
            text.contains("binary answers initialize: no (not attempted)"),
            "{text}"
        );

        // A failure before the swap: the version did not move and nothing
        // after the failure ran.
        let failed = UpdateSummary {
            old_version: "11.2.0".to_string(),
            notes: vec!["skipped: 1 leftover(s) in C:/npm/.symforge-update-stale".to_string()],
            ..Default::default()
        };
        let text = failed.render();
        assert!(text.contains("version: 11.2.0 (unchanged)"), "{text}");
        assert!(
            text.contains("daemon restarted: no (not attempted)"),
            "{text}"
        );
        assert!(text.contains("skipped: 1 leftover(s)"), "{text}");
    }

    #[test]
    fn initialize_result_requires_the_replayed_id_and_a_protocol_version() {
        assert!(is_initialize_result(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{}}}"#
        ));
        assert!(!is_initialize_result(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":"bad"}}"#
        ));
        assert!(!is_initialize_result(
            r#"{"jsonrpc":"2.0","method":"notifications/message"}"#
        ));
        assert!(!is_initialize_result("not json"));
    }

    #[test]
    fn verify_initialize_fails_fast_when_the_binary_cannot_start() {
        let tmp = tempfile::tempdir().unwrap();
        let err = verify_initialize_at(
            &tmp.path().join("missing-symforge"),
            tmp.path(),
            Duration::from_secs(1),
        )
        .expect_err("a missing binary cannot answer");
        assert!(format!("{err:#}").contains("stdio MCP server"), "{err:#}");
    }

    #[test]
    fn staging_install_is_local_to_the_staging_prefix_and_never_global() {
        let staging = Path::new("/npm/.symforge-update-staging");
        let args = staging_install_args(staging, &install_specs("linux", "x86_64", None));
        assert_eq!(
            args,
            vec![
                "install",
                "--prefix",
                &staging.display().to_string(),
                "--no-save",
                "--prefer-online",
                "symforge@latest",
                "symforge-linux-x64@latest",
            ]
        );
        assert!(
            !args.iter().any(|a| a == "-g" || a == "--global"),
            "{args:?}"
        );
    }

    #[test]
    fn install_layout_maps_the_live_and_staged_binary_per_os() {
        let prefix = Path::new("/p");
        assert_eq!(
            native_binary_in(
                &global_modules_dir(prefix, "windows"),
                "symforge-windows-x64",
                "windows"
            ),
            prefix.join("node_modules/symforge-windows-x64/bin/symforge.exe")
        );
        assert_eq!(
            native_binary_in(
                &global_modules_dir(prefix, "linux"),
                "symforge-linux-x64",
                "linux"
            ),
            prefix.join("lib/node_modules/symforge-linux-x64/bin/symforge")
        );
        let staging = update_staging_dir(prefix);
        assert_eq!(staging, prefix.join(".symforge-update-staging"));
        assert!(!staging.starts_with(global_modules_dir(prefix, "windows")));
    }

    // ── Windows self-update robustness: timeout floor, move-aside staging, sweep ──

    struct NeverExits {
        kills: usize,
    }
    impl Waitable for NeverExits {
        fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
            Ok(None)
        }
        fn kill(&mut self) -> std::io::Result<()> {
            self.kills += 1;
            Ok(())
        }
    }

    #[test]
    fn wait_or_kill_times_out_kills_the_child_and_returns_false() {
        // The safety floor: a child that never exits must be killed at the
        // deadline and reported as Ok(false) so the graceful bail fires — never a
        // hang. A deadline already in the past trips on the first poll (no sleep).
        let mut child = NeverExits { kills: 0 };
        let result = wait_or_kill(
            &mut child,
            std::time::Instant::now(),
            std::time::Duration::from_millis(1),
        )
        .expect("a timeout is Ok(false), not an error");
        assert!(!result, "a timed-out swap must return Ok(false)");
        assert_eq!(child.kills, 1, "the hung child must be killed exactly once");
    }

    #[test]
    fn old_connectors_are_stopped_after_verification_and_before_the_sweep() {
        let mut swapped = FakeOps::default();
        orchestrate_update("linux", "x64", &mut swapped).unwrap();
        let stop = swapped.position("stop-connectors 7.15.4");
        assert!(swapped.position("initialize") < stop);
        assert!(stop < swapped.position("sweep"));

        let mut current = FakeOps {
            live: vec![InstalledProbe::Version("7.15.4".to_string()); 2],
            wrapper: Some("7.15.4".to_string()),
            ..FakeOps::default()
        };
        orchestrate_update("linux", "x64", &mut current).unwrap();
        assert!(!current.happened("swap"));
        assert!(current.happened("stop-connectors 7.15.4"));

        let mut broken = FakeOps {
            initialize: Err("no answer".to_string()),
            ..FakeOps::default()
        };
        orchestrate_update("linux", "x64", &mut broken).unwrap_err();
        assert!(!broken.happened("stop-connectors 7.15.4"));
    }

    #[test]
    fn only_older_connectors_of_this_installation_are_stopped() {
        struct Running(std::process::Child);
        impl Drop for Running {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let modules = root.join("node_modules");
        let aside = root.join(".symforge-update-stale");
        let other = root.join("other");
        let live = modules
            .join("symforge")
            .join(native_binary_name(std::env::consts::OS));
        for dir in [live.parent().unwrap(), &aside, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let home = crate::domain::ControlStateDir::new(root.join("home"));
        let start = |program: &Path, version: Option<&str>, recorded_before_it: bool| {
            let child = spawn_holder(program);
            let dir = crate::sidecar::port_file::ensure_symforge_dir(&home).unwrap();
            crate::sidecar::port_file::write_descriptor_for_pid_at(
                &dir,
                child.id(),
                1,
                None,
                None,
                None,
            )
            .unwrap();
            let record = std::fs::read_dir(dir.join("sessions"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.to_string_lossy()
                        .contains(&format!(".{}.", child.id()))
                })
                .unwrap();
            let mut value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
            value["version"] = version.into();
            value["hands_over"] = (version == Some("1.5.0")).into();
            if recorded_before_it {
                value["updated_at_unix_secs"] = 1.into();
            }
            std::fs::write(&record, value.to_string()).unwrap();
            Running(child)
        };
        let alive =
            |running: &Running| crate::sidecar::port_file::process_may_be_alive(running.0.id());

        let staged = root.join("staged");
        let foreign_program = other.join("symforge.exe");
        for program in [&live, &staged, &foreign_program] {
            std::fs::copy(HOLDER.0, program).unwrap();
        }
        let old = start(&live, Some("1.0.0"), false);
        let unversioned = start(&live, None, false);
        let newer = start(&live, Some("3.0.0"), false);
        let capable = start(&live, Some("1.5.0"), false);
        replace_file(&staged, &live, &aside, &mut Vec::new(), |src, dst| {
            std::fs::rename(src, dst)
        })
        .unwrap();
        let reused_pid = start(&live, Some("1.0.0"), true);
        let reused_pid_unversioned = start(&live, None, true);
        let foreign = start(&foreign_program, Some("1.0.0"), false);

        let notes = stop_old_connectors_at(
            &home,
            &[&modules, &aside],
            std::slice::from_ref(&live),
            "2.0.0",
        );

        let skipped = |running: &Running| {
            notes.iter().any(|note| {
                note.starts_with("skipped") && note.contains(&format!(" {} ", running.0.id()))
            })
        };
        for left in [&reused_pid, &reused_pid_unversioned] {
            assert!(alive(left) && skipped(left), "{notes:?}");
        }
        assert!(alive(&newer) && alive(&foreign));
        assert!(alive(&capable) && !skipped(&capable), "{notes:?}");
        assert!(
            notes.iter().any(|note| note.starts_with("left 1 session")),
            "{notes:?}"
        );
        assert!(!skipped(&newer) && !skipped(&foreign), "{notes:?}");
        // macOS may not tell a replaced program from the installed one; such a
        // connector is left running and named.
        let stopped = [&old, &unversioned]
            .iter()
            .filter(|running| !alive(running))
            .count();
        for running in [&old, &unversioned] {
            assert_ne!(alive(running), !skipped(running), "{notes:?}");
        }
        if !cfg!(target_os = "macos") {
            assert_eq!(stopped, 2, "{notes:?}");
        }
        if stopped > 0 {
            assert!(
                notes[0].starts_with(&format!("stopped {stopped} "))
                    && notes[0].contains("reconnect"),
                "{notes:?}"
            );
        }
        assert_eq!(
            crate::sidecar::port_file::live_connectors(&home).len(),
            7 - stopped,
            "only the stopped connectors lose their record"
        );
    }

    /// The child holds the pipe, so end-of-file means it is gone too. It ends
    /// by itself after its last ping.
    #[cfg(windows)]
    #[test]
    fn stopping_an_old_connector_leaves_its_child_running() {
        use std::io::Read;
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let program = root.join("symforge.exe");
        std::fs::copy(r"C:\Windows\System32\cmd.exe", &program).unwrap();
        let mut connector = crate::process_util::hidden_command(&program)
            .args(["/d", "/c", r"C:\Windows\System32\ping.exe -n 15 127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut output = connector.stdout.take().unwrap();
        output
            .read_exact(&mut [0u8; 8])
            .expect("the child is running");
        let (ended, child_ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut output, &mut std::io::sink());
            let _ = ended.send(());
        });
        let home = crate::domain::ControlStateDir::new(root.join("home"));
        let dir = crate::sidecar::port_file::ensure_symforge_dir(&home).unwrap();
        crate::sidecar::port_file::write_descriptor_for_pid_at(
            &dir,
            connector.id(),
            1,
            None,
            None,
            None,
        )
        .unwrap();

        let notes = stop_old_connectors_at(&home, &[&root], &[], "99.0.0");

        assert!(notes[0].starts_with("stopped 1 "), "{notes:?}");
        connector.wait().unwrap();
        assert!(
            child_ended.recv_timeout(Duration::from_secs(2)).is_err(),
            "the connector's child was stopped with it"
        );
        let _ = child_ended.recv_timeout(Duration::from_secs(30));
    }

    #[test]
    fn stale_staging_dir_is_the_global_prefix_sibling_not_inside_a_wrapper() {
        // Derived from the npm GLOBAL prefix (npm prefix -g), so even a deeply
        // nested install
        // (.../node_modules/symforge/node_modules/symforge-windows-x64/bin/...)
        // stages beside the GLOBAL node_modules — never inside the wrapper package
        // npm rimrafs. The dir depends ONLY on the prefix, not on exe nesting, so
        // the old "walk to innermost node_modules ancestor" brick is gone.
        // Forward slashes so components parse identically on Windows and Unix.
        let prefix = std::path::Path::new("C:/Users/me/AppData/Roaming/npm");
        let dir = stale_staging_dir(prefix);
        assert_eq!(
            dir,
            std::path::Path::new("C:/Users/me/AppData/Roaming/npm/.symforge-update-stale"),
            "staging dir is the global prefix's .symforge-update-stale"
        );
        assert!(
            !dir.starts_with("C:/Users/me/AppData/Roaming/npm/node_modules"),
            "staging dir must be a global-prefix sibling, outside node_modules: {dir:?}"
        );
    }

    #[test]
    fn sweep_removes_only_set_aside_files_and_a_later_start_removes_the_held_one() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let write = |name: &str| std::fs::write(dir.join(name), b"x").unwrap();
        write("symforge.exe.old-1-2");
        write("package.json.new-1-2-0");
        write("notes.txt");
        write("symforge.exe.old-backup");
        // A directory stands in for a running program: remove_file refuses both.
        let held = dir.join("symforge.exe.old-7-5000000000-1");
        std::fs::create_dir(&held).unwrap();

        let lines = sweep_stale_dir(dir, |set_aside_at| {
            assert_eq!(set_aside_at, 5);
            vec![4242]
        });

        assert!(!dir.join("symforge.exe.old-1-2").exists());
        assert!(!dir.join("package.json.new-1-2-0").exists());
        assert!(dir.join("notes.txt").exists());
        assert!(dir.join("symforge.exe.old-backup").exists());
        assert!(lines[0].contains("swept 2"), "{lines:?}");
        assert!(lines[1].starts_with("skipped: 1 leftover"), "{lines:?}");
        assert!(lines[1].contains("process(es) 4242"), "{lines:?}");

        std::fs::remove_dir(&held).unwrap();
        write("symforge.exe.old-7-5000000000-1");
        write("symforge.exe.old-8-1-0");
        remove_listed_leftovers(dir);
        assert!(!held.exists());
        assert!(
            dir.join("symforge.exe.old-8-1-0").exists(),
            "an unlisted file may still be needed for a rollback"
        );

        assert!(sweep_stale_dir(&dir.join("nope"), |_| Vec::new()).is_empty());
    }

    /// A benign long-lived system binary and its arguments.
    #[cfg(windows)]
    const HOLDER: (&str, &[&str]) = (r"C:\Windows\System32\PING.EXE", &["-n", "60", "127.0.0.1"]);
    // Not /bin/sleep: on Ubuntu 26.04 it is rust-coreutils, a multicall
    // binary that dispatches on its file name, so a copy named `symforge`
    // exits at once ("unknown program"). The shell blocks on `read` from
    // the piped stdin, which its Child holds open until it is killed.
    #[cfg(not(windows))]
    const HOLDER: (&str, &[&str]) = (
        // On macOS /bin/sh is a stub that runs another program.
        if cfg!(target_os = "macos") {
            "/bin/bash"
        } else {
            "/bin/sh"
        },
        &["-c", "read x"],
    );

    /// Copy the holder binary to `path` and run it, standing in for a live
    /// harness session executing the installed symforge binary.
    fn spawn_holder_at(path: &Path) -> std::process::Child {
        std::fs::copy(HOLDER.0, path).expect("copy holder binary");
        spawn_holder(path)
    }

    fn spawn_holder(path: &Path) -> std::process::Child {
        crate::process_util::hidden_command(path)
            .args(HOLDER.1)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn holder")
    }

    #[test]
    fn the_swap_replaces_a_running_binary_without_stopping_its_process() {
        let tmp = tempfile::tempdir().unwrap();
        let staged = tmp.path().join("staging/node_modules/pkg");
        let live = tmp.path().join("node_modules/pkg");
        let aside = tmp.path().join(".symforge-update-stale");
        std::fs::create_dir_all(staged.join("bin")).unwrap();
        std::fs::create_dir_all(live.join("bin")).unwrap();
        let live_binary = live
            .join("bin")
            .join(native_binary_name(std::env::consts::OS));
        std::fs::write(
            staged
                .join("bin")
                .join(native_binary_name(std::env::consts::OS)),
            b"new-binary",
        )
        .unwrap();
        std::fs::write(staged.join("package.json"), b"{\"version\":\"2\"}").unwrap();
        std::fs::write(live.join("package.json"), b"{\"version\":\"1\"}").unwrap();
        std::fs::write(live.join("only-in-old.txt"), b"kept").unwrap();
        let mut holder = spawn_holder_at(&live_binary);
        let old_bytes = std::fs::read(&live_binary).unwrap();

        // Probe the path the whole time the swap runs. The swap starts only once
        // the prober has checked at least once: on a runner with few cores the
        // whole swap can otherwise finish before the prober is first scheduled.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let prober = {
            let (stop, probing) = (
                std::sync::Arc::clone(&stop),
                std::sync::Arc::clone(&probing),
            );
            let path = live_binary.clone();
            std::thread::spawn(move || {
                let (mut checks, mut misses) = (0u64, 0u64);
                loop {
                    checks += 1;
                    if std::fs::metadata(&path).is_err() {
                        misses += 1;
                    }
                    probing.store(true, std::sync::atomic::Ordering::Release);
                    if stop.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                }
                (checks, misses)
            })
        };
        while !probing.load(std::sync::atomic::Ordering::Acquire) {
            std::thread::yield_now();
        }
        let mut journal = Vec::new();
        let swapped = overlay_package(&staged, &live, &aside, false, &mut journal);
        stop.store(true, std::sync::atomic::Ordering::Release);
        let (checks, misses) = prober.join().unwrap();
        let still_running = holder.try_wait().unwrap().is_none();
        holder.kill().unwrap();
        holder.wait().unwrap();

        swapped.expect("the overlay succeeds over a running binary");
        assert!(still_running, "the running session must survive the swap");
        assert_eq!(std::fs::read(&live_binary).unwrap(), b"new-binary");
        assert_eq!(
            std::fs::read(live.join("package.json")).unwrap(),
            b"{\"version\":\"2\"}"
        );
        assert!(live.join("only-in-old.txt").exists());
        assert!(checks > 0);
        // Every replaced file kept a copy of its previous version for a rollback.
        let kept = journal
            .iter()
            .find(|(path, _)| *path == live_binary)
            .and_then(|(_, previous)| previous.clone())
            .expect("the binary's previous version is kept");
        assert_eq!(std::fs::read(&kept).unwrap(), old_bytes);
        if cfg!(windows) {
            // The running image was refused as a rename target, so it went
            // aside too; everything there is a previous version.
            for entry in std::fs::read_dir(&aside).unwrap().flatten() {
                let bytes = std::fs::read(entry.path()).unwrap();
                assert!(
                    bytes == old_bytes || bytes == b"{\"version\":\"1\"}",
                    "{entry:?}"
                );
            }
        } else {
            // rename(2) replaces a running binary atomically: never absent.
            assert_eq!(misses, 0, "the path was absent in {misses}/{checks} probes");
        }
    }

    #[test]
    fn replace_file_moves_the_old_file_back_when_the_new_one_cannot_follow() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("staged.bin");
        let dst = tmp.path().join("symforge.bin");
        let aside = tmp.path().join("aside");
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();

        // Every rename of the staged file is refused the way Windows refuses a
        // running image; the aside and move-back renames are real.
        let err = put_in_place(&src, &dst, &aside, |from, to| {
            if from == src.as_path() {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            } else {
                std::fs::rename(from, to)
            }
        })
        .expect_err("the staged file never landed");

        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            b"old",
            "the old file is back in place"
        );
        assert_eq!(std::fs::read_dir(&aside).unwrap().count(), 0);
        assert_eq!(std::fs::read(&src).unwrap(), b"new");
    }

    #[test]
    fn replace_file_does_not_touch_the_target_for_other_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("symforge.bin");
        std::fs::write(&dst, b"old").unwrap();
        let err = put_in_place(
            &tmp.path().join("missing"),
            &dst,
            &tmp.path().join("aside"),
            |a, b| std::fs::rename(a, b),
        )
        .expect_err("a missing staged file is an error");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(std::fs::read(&dst).unwrap(), b"old");
        assert!(!tmp.path().join("aside").exists());
    }

    #[test]
    fn replace_file_keeps_the_previous_file_for_a_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let aside = tmp.path().join("aside");
        let rename = |from: &Path, to: &Path| std::fs::rename(from, to);
        let (src, dst) = (
            tmp.path().join("staged.bin"),
            tmp.path().join("symforge.bin"),
        );
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();

        let mut journal = Vec::new();
        replace_file(&src, &dst, &aside, &mut journal, rename).unwrap();
        let previous = journal[0]
            .1
            .clone()
            .expect("the replaced file keeps a copy");
        assert_eq!(journal[0].0, dst);
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        assert_eq!(std::fs::read(&previous).unwrap(), b"old");

        let fresh_src = tmp.path().join("staged-2.bin");
        std::fs::write(&fresh_src, b"new").unwrap();
        replace_file(
            &fresh_src,
            &tmp.path().join("fresh.bin"),
            &aside,
            &mut journal,
            rename,
        )
        .unwrap();
        assert_eq!(journal[1].1, None, "a new file has no previous version");
    }

    #[test]
    fn a_replacement_that_fails_midway_is_still_journaled_for_the_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let aside = tmp.path().join("aside");
        let (src, dst) = (
            tmp.path().join("staged.bin"),
            tmp.path().join("symforge.bin"),
        );
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();
        let mut journal = Vec::new();

        // The staged file never lands, the way Windows refuses a running image.
        replace_file(&src, &dst, &aside, &mut journal, |from, to| {
            if from == src.as_path() {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            } else {
                std::fs::rename(from, to)
            }
        })
        .expect_err("the staged file never landed");

        assert_eq!(journal.len(), 1, "a failed move must still be journaled");
        let previous = journal[0].1.as_ref().expect("the previous copy was kept");
        assert_eq!(std::fs::read(previous).unwrap(), b"old");
    }

    /// A directory symlink, or on Windows without the symlink privilege a
    /// junction (same resolution through `canonicalize`).
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("symlink");
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(target, link).is_err() {
            let status = crate::process_util::hidden_command("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .stdout(Stdio::null())
                .status()
                .expect("run mklink");
            assert!(status.success(), "mklink /J failed");
        }
    }

    #[test]
    fn a_linked_npm_prefix_resolves_to_its_real_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("nvm").join("v22.20.0");
        std::fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("nodejs");
        link_dir(&real, &link);

        assert_eq!(
            resolve_prefix(&link.display().to_string()),
            Some(dunce::canonicalize(&real).unwrap()),
            "harness registrations and the daemon name the real path, so update must too"
        );
        assert_eq!(resolve_prefix(""), None);
        assert_eq!(
            resolve_prefix(&tmp.path().join("missing").display().to_string()),
            None
        );
    }

    fn write_file(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    const TEST_PACKAGE: &str = "symforge-test-x64";

    /// A fake npm global prefix whose staging install holds `new-binary` and a
    /// 2.0.0 wrapper, with a 1.0.0 wrapper installed. Returns (prefix, modules).
    fn fake_install() -> (tempfile::TempDir, PathBuf) {
        let os = std::env::consts::OS;
        let prefix = tempfile::tempdir().unwrap();
        let modules = global_modules_dir(prefix.path(), os);
        let staged = update_staging_dir(prefix.path()).join("node_modules");
        write_file(
            &staged
                .join(TEST_PACKAGE)
                .join("bin")
                .join(native_binary_name(os)),
            "new-binary",
        );
        write_file(
            &staged.join("symforge").join("package.json"),
            r#"{"version":"2.0.0"}"#,
        );
        write_file(
            &modules.join("symforge").join("package.json"),
            r#"{"version":"1.0.0"}"#,
        );
        (prefix, modules)
    }

    fn installed_binary(package_dir: &Path) -> PathBuf {
        package_dir
            .join("bin")
            .join(native_binary_name(std::env::consts::OS))
    }

    #[test]
    fn the_swap_updates_the_nested_platform_package_the_launcher_resolves_first() {
        // `npm install -g symforge` nests the platform package under the wrapper.
        let (prefix, modules) = fake_install();
        let [nested, top] = platform_package_dirs(&modules, TEST_PACKAGE);
        write_file(&installed_binary(&nested), "old-binary");
        let mut ops = RealUpdateOps::new(
            std::env::consts::OS,
            TEST_PACKAGE,
            prefix.path().to_path_buf(),
            prefix.path().to_path_buf(),
        );
        assert_eq!(ops.live_binary, installed_binary(&nested));

        ops.swap_staged_into_place().unwrap();

        assert_eq!(
            std::fs::read_to_string(installed_binary(&nested)).unwrap(),
            "new-binary"
        );
        assert!(
            !top.exists(),
            "no top-level copy is invented beside the nested one"
        );
        assert_eq!(ops.wrapper_version().as_deref(), Some("2.0.0"));
    }

    #[test]
    fn the_swap_updates_every_installed_copy_of_the_platform_package() {
        let (prefix, modules) = fake_install();
        let dirs = platform_package_dirs(&modules, TEST_PACKAGE);
        for dir in &dirs {
            write_file(&installed_binary(dir), "old-binary");
        }
        let mut ops = RealUpdateOps::new(
            std::env::consts::OS,
            TEST_PACKAGE,
            prefix.path().to_path_buf(),
            prefix.path().to_path_buf(),
        );

        ops.swap_staged_into_place().unwrap();

        for dir in &dirs {
            assert_eq!(
                std::fs::read_to_string(installed_binary(dir)).unwrap(),
                "new-binary",
                "{}",
                dir.display()
            );
        }
    }

    #[test]
    fn roll_back_restores_every_file_the_swap_replaced() {
        let (prefix, modules) = fake_install();
        let top = modules.join(TEST_PACKAGE);
        write_file(&installed_binary(&top), "old-binary");
        let mut ops = RealUpdateOps::new(
            std::env::consts::OS,
            TEST_PACKAGE,
            prefix.path().to_path_buf(),
            prefix.path().to_path_buf(),
        );
        ops.swap_staged_into_place().unwrap();
        assert_eq!(ops.wrapper_version().as_deref(), Some("2.0.0"));

        ops.roll_back().expect("every previous file is restored");

        assert_eq!(
            std::fs::read_to_string(installed_binary(&top)).unwrap(),
            "old-binary"
        );
        assert_eq!(ops.wrapper_version().as_deref(), Some("1.0.0"));
    }

    #[test]
    fn harness_scan_reregisters_every_stdio_harness_even_when_it_runs_the_live_binary() {
        let (prefix, modules) = fake_install();
        write_file(&installed_binary(&modules.join(TEST_PACKAGE)), "old-binary");
        let home = tempfile::tempdir().unwrap();
        let mut ops = RealUpdateOps::new(
            std::env::consts::OS,
            TEST_PACKAGE,
            prefix.path().to_path_buf(),
            home.path().to_path_buf(),
        );
        let live = ops.live_binary.display().to_string();
        let entry = |server: serde_json::Value| {
            serde_json::json!({ "mcpServers": { "symforge": server } }).to_string()
        };
        write_file(
            &home.path().join(".claude.json"),
            &entry(serde_json::json!({ "command": &live })),
        );
        write_file(
            &home.path().join(".cursor").join("mcp.json"),
            &entry(serde_json::json!({ "command": "/elsewhere/symforge" })),
        );
        write_file(
            &home.path().join(".gemini").join("settings.json"),
            &entry(serde_json::json!({ "url": "http://127.0.0.1:8787/mcp" })),
        );
        write_file(
            &home.path().join(".codex").join("config.toml"),
            &format!("[mcp_servers.symforge]\ncommand = {live:?}\nargs = []\n"),
        );

        let scan = ops.harness_scan();

        assert_eq!(scan.http_attached, vec![HarnessId::Gemini]);
        let (targets, _) = plan_reregistration(&scan);
        assert_eq!(names(&targets), vec!["claude", "codex", "cursor"]);
    }

    #[test]
    fn harness_scan_finds_grok_and_omp_only_when_they_hold_a_symforge_entry() {
        let (prefix, _modules) = fake_install();
        let home = tempfile::tempdir().unwrap();
        let mut ops = RealUpdateOps::new(
            std::env::consts::OS,
            TEST_PACKAGE,
            prefix.path().to_path_buf(),
            home.path().to_path_buf(),
        );
        let omp = home.path().join(".omp").join("agent").join("mcp.json");
        let grok = home.path().join(".grok").join("config.toml");

        let scan = ops.harness_scan();
        assert!(
            scan.grok_entry == EntryKind::Absent && scan.omp_entry == EntryKind::Absent,
            "no files"
        );

        write_file(&grok, "[mcp_servers.other]\ncommand = \"x\"\n");
        write_file(&omp, "{\"mcpServers\": {\"other\": {}}}");
        let scan = ops.harness_scan();
        assert!(
            scan.grok_entry == EntryKind::Absent && scan.omp_entry == EntryKind::Absent,
            "no entry"
        );

        write_file(&grok, "[mcp_servers.symforge]\ncommand = \"x\"\n");
        write_file(
            &omp,
            "{\"mcpServers\": {\"symforge\": {\"command\": \"x\"}}}",
        );
        let scan = ops.harness_scan();
        assert!(
            scan.grok_entry == EntryKind::Stdio && scan.omp_entry == EntryKind::Stdio,
            "entry present"
        );

        write_file(&grok, "[mcp_servers.symforge\nbad = LEAKMARKER");
        write_file(&omp, "{ not json LEAKMARKER");
        let scan = ops.harness_scan();
        assert!(
            scan.grok_entry == EntryKind::Absent && scan.omp_entry == EntryKind::Absent,
            "unparsable"
        );
        assert_eq!(
            std::fs::read_to_string(&grok).unwrap(),
            "[mcp_servers.symforge\nbad = LEAKMARKER",
            "an unparsable config is never written"
        );
    }

    #[test]
    fn a_remote_grok_or_omp_entry_is_skipped_with_a_note_not_reregistered() {
        let (prefix, _modules) = fake_install();
        let home = tempfile::tempdir().unwrap();
        let mut ops = RealUpdateOps::new(
            std::env::consts::OS,
            TEST_PACKAGE,
            prefix.path().to_path_buf(),
            home.path().to_path_buf(),
        );
        write_file(
            &home.path().join(".grok").join("config.toml"),
            "[mcp_servers.symforge]\nurl = \"http://127.0.0.1:8787/mcp\"\n",
        );
        write_file(
            &home.path().join(".omp").join("agent").join("mcp.json"),
            r#"{"mcpServers":{"symforge":{"type":"http","url":"http://127.0.0.1:8787/mcp"}}}"#,
        );

        let (targets, notes) = plan_reregistration(&ops.harness_scan());

        assert!(targets.is_empty(), "{targets:?}");
        let text = notes.join("\n");
        assert!(text.contains("Grok (it attaches over HTTP"), "{text}");
        assert!(text.contains("Oh My Pi (it attaches over HTTP"), "{text}");
    }

    #[test]
    fn a_second_update_is_refused_while_the_first_holds_the_lock() {
        let prefix = tempfile::tempdir().unwrap();
        let held = lock_update(prefix.path()).expect("the first update takes the lock");
        let err = lock_update(prefix.path()).expect_err("a second update must not run");
        assert!(err.to_string().contains("already running"), "{err}");
        drop(held);
        lock_update(prefix.path()).expect("the lock is free once the first update ends");
    }

    #[test]
    #[cfg(windows)]
    fn move_file_replace_existing_ffi_moves_a_plain_file() {
        // Exercises the load-bearing unsafe on a NON-running file (a live-binary
        // swap can't be unit-tested; see the module SAFETY notes).
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src.bin");
        let dst = tmp.path().join("staged.old-42");
        std::fs::write(&src, b"payload").unwrap();
        windows_native::move_file_replace_existing(&src, &dst).expect("FFI move succeeds");
        assert!(!src.exists(), "the source path is freed after the move");
        assert_eq!(std::fs::read(&dst).unwrap(), b"payload");
    }

    #[test]
    #[cfg(windows)]
    fn move_path_aside_frees_the_source_path() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("symforge.exe");
        let staged = tmp
            .path()
            .join(".symforge-update-stale")
            .join("symforge.exe.old-1");
        std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
        std::fs::write(&src, b"binary").unwrap();
        move_path_aside(&src, &staged).expect("move aside succeeds");
        assert!(!src.exists(), "the install path is freed for npm");
        assert!(staged.exists());
    }

    // Tests that mutate `SYMFORGE_HOME` serialize on this lock and rely on
    // `--test-threads=1`, so no concurrent env reader observes the transition.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// RAII guard: set `SYMFORGE_HOME` for the body's duration and restore the
    /// prior value (set or unset) on drop, so the env mutation never leaks to
    /// other tests even on panic.
    struct SymforgeHomeGuard {
        prev: Option<std::ffi::OsString>,
    }

    impl SymforgeHomeGuard {
        #[allow(unsafe_code)] // test-only env mutation under ENV_LOCK + --test-threads=1.
        fn set(value: &std::path::Path) -> Self {
            let prev = std::env::var_os("SYMFORGE_HOME");
            // SAFETY: the caller holds ENV_LOCK and the suite runs single-threaded,
            // so no other thread can read or write the environment concurrently.
            unsafe { std::env::set_var("SYMFORGE_HOME", value) };
            Self { prev }
        }
    }

    impl Drop for SymforgeHomeGuard {
        #[allow(unsafe_code)] // test-only env restore under ENV_LOCK + --test-threads=1.
        fn drop(&mut self) {
            // SAFETY: see `SymforgeHomeGuard::set`.
            match &self.prev {
                Some(prev) => unsafe { std::env::set_var("SYMFORGE_HOME", prev) },
                None => unsafe { std::env::remove_var("SYMFORGE_HOME") },
            }
        }
    }

    #[test]
    fn remove_orphan_durable_bin_cleans_under_symforge_home_and_spares_self_exe() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::TempDir::new().unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        // A retired durable leftover that is NOT the running process binary.
        let leftover = bin.join("symforge.exe");
        std::fs::write(&leftover, b"old-7.14.4-binary").unwrap();
        // An unrelated file that is not in the watched set must be left untouched.
        let bystander = bin.join("notes.txt");
        std::fs::write(&bystander, b"keep me").unwrap();

        // Point SYMFORGE_HOME at this temp home: Bug 2 is that the cleanup used to
        // bail entirely whenever SYMFORGE_HOME was set. It must now run.
        let _home_guard = SymforgeHomeGuard::set(home.path());

        // Sanity: the running test binary is a real, canonicalizable path and is
        // NOT inside this temp bin, so the self-exe guard must never delete it.
        let self_exe = std::env::current_exe().unwrap();
        assert!(self_exe.exists(), "precondition: running exe exists");

        let summary = remove_orphan_durable_bin_at(&crate::domain::ControlStateDir::new(
            home.path().to_path_buf(),
        ));

        assert!(
            !leftover.exists(),
            "the retired durable leftover under $SYMFORGE_HOME/bin must be removed"
        );
        assert_eq!(summary.len(), 1, "exactly one summary line: {summary:?}");
        assert!(
            summary[0].contains("symforge.exe"),
            "summary names what was removed: {summary:?}"
        );
        assert!(bystander.exists(), "an unwatched file must be left alone");
        // The self-exe guard's invariant: the running process binary still exists.
        assert!(
            self_exe.exists(),
            "the binary backing the running process must never be deleted"
        );
    }

    #[test]
    fn remove_orphan_durable_bin_skips_the_running_binary_when_it_lives_in_the_bin_dir() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Directly exercise the self-exe guard's `continue` branch: place the
        // running test binary INTO `$SYMFORGE_HOME/bin` under a watched name via a
        // symlink (so canonicalization resolves it back to the same file, matching
        // the guard's canonical-path identity check). A plain copy would have a
        // distinct canonical path and would not be a fair test of the guard.
        let self_exe = match std::env::current_exe()
            .ok()
            .and_then(|p| std::fs::canonicalize(p).ok())
        {
            Some(p) => p,
            None => return, // no canonicalizable current exe — nothing to assert
        };

        let home = tempfile::TempDir::new().unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let watched = bin.join("symforge.exe");

        if make_symlink(&self_exe, &watched).is_err() {
            // Symlink creation may require privilege (Windows) — skip rather than
            // fail; the other durable test still covers the spare-self invariant.
            return;
        }
        // Confirm the link resolves to the running binary, so the guard must skip it.
        let resolves_to_self =
            std::fs::canonicalize(&watched).ok().as_deref() == Some(self_exe.as_path());
        if !resolves_to_self {
            return;
        }

        let _home_guard = SymforgeHomeGuard::set(home.path());
        let summary = remove_orphan_durable_bin();

        assert!(
            watched.exists() || std::fs::symlink_metadata(&watched).is_ok(),
            "the entry resolving to the running binary must NOT be removed"
        );
        assert!(self_exe.exists(), "the running binary itself must survive");
        assert!(
            summary.is_empty(),
            "nothing should be reported removed: {summary:?}"
        );
    }

    #[cfg(unix)]
    fn make_symlink(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(src, dst)
    }

    #[cfg(windows)]
    fn make_symlink(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(src, dst)
    }
}

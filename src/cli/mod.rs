//! CLI module — clap Parser types and subcommand dispatch for the `symforge` binary.
//!
//! Subcommands:
//!   `symforge init`               — configure Claude, Codex, or both
//!   `symforge analytics <cmd>`     — inspect or reset local analytics storage
//!   `symforge hook <subcommand>`  — hook scripts called by Claude Code
//!   `symforge daemon`             — shared project/session backend
//!   `symforge trust project-config` — audit, accept, or revoke project-config trust
//!   `symforge update`             — update the npm-managed SymForge install
//!
//! Plan 03 wires these into main.rs and handles the top-level dispatch.

pub mod admin;
pub mod analytics;
pub mod browser;
pub mod code;
pub mod entry;
pub mod harness;
pub mod harness_apply;
pub mod harness_command;
pub mod hook;
pub mod init;
pub mod onboarding;
pub mod operator_profile;
pub mod serve;
pub mod setup;
pub mod trust;
pub mod update;
pub mod version;

use clap::{Parser, Subcommand, ValueEnum};

/// Top-level CLI parser for the `symforge` binary.
#[derive(Parser)]
#[command(
    name = "symforge",
    about = "SymForge MCP server and hook system",
    version
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

/// Top-level subcommands.
#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Inspect, export, or reset local analytics storage
    Analytics {
        #[command(subcommand)]
        command: analytics::AnalyticsCommand,
    },
    /// Install SymForge integration for one MCP harness, or all installed harnesses
    Init {
        /// Client to configure
        #[arg(long, value_enum, default_value_t = InitClient::All)]
        client: InitClient,

        /// Scan known MCP harness configs and report per-client SymForge attach
        /// status instead of running the stdio install. Non-destructive: with
        /// `--scan` alone (no `--apply`) nothing is written.
        #[arg(long)]
        scan: bool,

        /// With `--scan`, write/refresh the SymForge HTTP attach entry into each
        /// discovered config (backup-then-atomic-write). Requires
        /// `--serve-url`. Without `--apply`, `--scan` is a dry-run preview.
        #[arg(long, requires = "scan")]
        apply: bool,

        /// The `symforge serve` attach URL to write (e.g. `http://127.0.0.1:8787/mcp`).
        #[arg(long, requires = "scan")]
        serve_url: Option<String>,

        /// The Bearer key for the attach URL (omit for a keyless loopback serve).
        #[arg(long, requires = "serve_url")]
        serve_key: Option<String>,

        /// Write the opt-in `symforge-code` SKILL.md for shell-capable coding harnesses
        /// (Claude Code, Codex, OMP), teaching `symforge code idioms|stubs|run` and `symforge q`.
        #[arg(long)]
        code_skill: bool,

        /// Write ONLY `SKILL.md` for `--client` without modifying MCP configs, hooks, or guidance files.
        #[arg(long, conflicts_with = "scan")]
        skill_only: bool,

        /// Surface to configure: `code` (default), `mcp-full`, or `mcp-compact`. Without it,
        /// an interactive terminal is asked; otherwise each harness keeps its current
        /// surface (new entries get `code`).
        #[arg(long, value_enum, conflicts_with = "scan")]
        surface: Option<InitSurface>,

        /// Internal: write only user-profile harness files; never treat the current
        /// folder as a project or write project-local files.
        #[arg(long, hide = true, conflicts_with = "scan")]
        user_scope: bool,
    },
    /// Run the shared local daemon that tracks project and session state
    Daemon,
    /// Internal: print the saved-index format, read by `symforge update`
    #[command(hide = true)]
    IndexFormat,
    /// Serve the MCP surface over Streamable HTTP at `/mcp` (operator server)
    Serve(serve::ServeCliArgs),
    /// Guided operator setup wizard: scan harnesses, configure, start the dashboard
    Setup(setup::SetupCliArgs),
    /// Open (or start + open) the running operator dashboard
    Admin(admin::AdminCliArgs),
    /// Hook subcommands called by Claude Code (PostToolUse / SessionStart / UserPromptSubmit)
    Hook {
        /// Accepted so hook commands written by older versions still parse; has no effect.
        #[arg(long, value_enum, global = true)]
        surface: Option<InitSurface>,

        /// Set by init on the after-tool entry it writes with `async: true`; allows the longer
        /// network budgets, which only a hook that cannot delay the tool call may spend.
        #[arg(long, global = true)]
        background: bool,

        #[command(subcommand)]
        subcommand: Option<HookSubcommand>,
    },
    /// Trust-control commands for project-local SymForge configuration
    Trust {
        #[command(subcommand)]
        subcommand: trust::TrustSubcommand,
    },
    /// Update the npm-managed SymForge install
    Update {
        /// Surface to configure for re-registered harnesses: `code`, `mcp-full`, or `mcp-compact`.
        /// Without it, an interactive terminal is asked; otherwise each keeps its current surface.
        #[arg(long, value_enum)]
        surface: Option<InitSurface>,
    },
    /// Execute zero-egress Python 3.14-subset Code Mode scripts or inspect typed stubs/idioms
    Code(code::CodeCliArgs),
    /// Run a single structured read-only query and print pure JSON to stdout (alias `query`)
    #[command(name = "q", visible_alias = "query")]
    Query(code::QueryCliArgs),
}

/// Supported `symforge init` targets.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum InitClient {
    Claude,
    #[value(name = "claude-desktop", alias = "desktop")]
    ClaudeDesktop,
    Codex,
    Gemini,
    Grok,
    #[value(name = "kilo-code", alias = "kilo")]
    KiloCode,
    Cursor,
    /// Oh My Pi (`omp`). User config is `~/.omp/agent/mcp.json`.
    #[value(name = "omp", alias = "oh-my-pi")]
    Omp,
    /// Cline CLI `~/.cline/mcp.json`. The IDE globalStorage path is UNVERIFIED.
    #[value(name = "cline")]
    Cline,
    /// Roo Code project `.roo/mcp.json`. The global `mcp_settings.json` path is UNVERIFIED.
    #[value(name = "roo")]
    Roo,
    /// VS Code native `.vscode/mcp.json` (`servers`).
    #[value(name = "vscode")]
    VsCode,
    /// VS Code portable user file `~/.copilot/mcp-config.json` (`mcpServers`).
    #[value(name = "copilot", alias = "vscode-portable")]
    Copilot,
    /// Continue drop file `.continue/mcpServers/symforge.json`.
    #[value(name = "continue")]
    Continue,
    /// Google Antigravity `~/.gemini/antigravity/mcp_config.json` (`mcpServers`).
    #[value(name = "antigravity")]
    Antigravity,
    /// OpenCode v2 `~/.config/opencode/opencode.json` (`mcp`).
    #[value(name = "opencode")]
    OpenCode,
    /// Internal user-scope Kilo repair target invoked by `symforge update`.
    #[value(name = "kilo-user", hide = true)]
    KiloUser,
    All,
}

/// Which SymForge surface a harness serves (`SYMFORGE_SURFACE`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum InitSurface {
    /// Code Mode: `code_search`, `code_execute`, `symforge_edit`, `status`.
    #[default]
    Code,
    /// Every granular MCP tool.
    #[value(name = "mcp-full", alias = "full")]
    Full,
    /// The 3-tool facade: `symforge`, `symforge_edit`, `status`.
    #[value(name = "mcp-compact", alias = "compact")]
    Compact,
}

impl InitSurface {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Full => "full",
            Self::Compact => "compact",
        }
    }

    /// Parse a `SYMFORGE_SURFACE` value; other profiles (`core`, `meta`) are not pickable.
    pub fn from_env_value(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "code" => Some(Self::Code),
            "full" => Some(Self::Full),
            "compact" => Some(Self::Compact),
            _ => None,
        }
    }
}

/// Hook subcommands — one per Claude Code tool event type.
#[derive(Subcommand, Debug, Clone)]
pub enum HookSubcommand {
    /// PostToolUse hook for the Read tool — returns outline for the read file
    Read,
    /// PostToolUse hook for Edit/Write tools — returns impact (dependents) for the edited file
    Edit,
    /// PostToolUse hook for the Write tool — confirms indexing of new file
    Write,
    /// PostToolUse hook for the Grep tool — returns symbol-context for the search query
    Grep,
    /// SessionStart hook — returns repo map for the project
    #[command(name = "session-start")]
    SessionStart,
    /// UserPromptSubmit hook — injects targeted context from file/symbol hints in the prompt
    #[command(name = "prompt-submit")]
    PromptSubmit,
    /// Retired PreToolUse hook: returns at once with no output; kept so installed entries do not error
    #[command(name = "pre-tool")]
    PreTool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_init_defaults_to_all_clients() {
        let cli = Cli::parse_from(["symforge", "init"]);

        match cli.command {
            Some(Commands::Init { client, .. }) => assert_eq!(client, InitClient::All),
            _ => panic!("expected init command"),
        }
    }

    #[test]
    fn test_init_accepts_codex_client() {
        let cli = Cli::parse_from(["symforge", "init", "--client", "codex"]);

        match cli.command {
            Some(Commands::Init { client, .. }) => assert_eq!(client, InitClient::Codex),
            _ => panic!("expected init command"),
        }
    }

    #[test]
    fn test_init_accepts_gemini_client() {
        let cli = Cli::parse_from(["symforge", "init", "--client", "gemini"]);

        match cli.command {
            Some(Commands::Init { client, .. }) => assert_eq!(client, InitClient::Gemini),
            _ => panic!("expected init command"),
        }
    }

    #[test]
    fn test_init_accepts_grok_client() {
        let cli = Cli::try_parse_from(["symforge", "init", "--client", "grok"])
            .expect("grok must be a supported init client");

        match cli.command {
            Some(Commands::Init { client, .. }) => assert_eq!(format!("{client:?}"), "Grok"),
            _ => panic!("expected init command"),
        }
    }

    #[test]
    fn test_init_accepts_kilo_code_client() {
        let cli = Cli::parse_from(["symforge", "init", "--client", "kilo-code"]);

        match cli.command {
            Some(Commands::Init { client, .. }) => assert_eq!(client, InitClient::KiloCode),
            _ => panic!("expected init command"),
        }
    }

    #[test]
    fn test_init_accepts_omp_client() {
        let cli = Cli::parse_from(["symforge", "init", "--client", "omp"]);
        match cli.command {
            Some(Commands::Init { client, .. }) => assert_eq!(client, InitClient::Omp),
            _ => panic!("expected init command"),
        }

        let alias = Cli::parse_from(["symforge", "init", "--client", "oh-my-pi"]);
        match alias.command {
            Some(Commands::Init { client, .. }) => assert_eq!(client, InitClient::Omp),
            _ => panic!("expected init command"),
        }
    }

    #[test]
    fn test_init_accepts_matrix_client_names() {
        for (name, expected) in [
            ("cline", InitClient::Cline),
            ("roo", InitClient::Roo),
            ("vscode", InitClient::VsCode),
            ("copilot", InitClient::Copilot),
            ("vscode-portable", InitClient::Copilot),
            ("continue", InitClient::Continue),
            ("antigravity", InitClient::Antigravity),
            ("opencode", InitClient::OpenCode),
        ] {
            let cli = Cli::parse_from(["symforge", "init", "--client", name]);
            match cli.command {
                Some(Commands::Init { client, .. }) => assert_eq!(client, expected, "{name}"),
                _ => panic!("expected init command"),
            }
        }
    }

    #[test]
    fn test_init_accepts_kilo_alias() {
        let cli = Cli::parse_from(["symforge", "init", "--client", "kilo"]);

        match cli.command {
            Some(Commands::Init { client, .. }) => assert_eq!(client, InitClient::KiloCode),
            _ => panic!("expected init command"),
        }
    }

    #[test]
    fn the_index_format_command_the_updater_asks_for_parses() {
        let cli = Cli::parse_from(["symforge", "index-format"]);
        assert!(matches!(cli.command, Some(Commands::IndexFormat)));
    }

    #[test]
    fn test_daemon_command_parses() {
        let cli = Cli::parse_from(["symforge", "daemon"]);

        match cli.command {
            Some(Commands::Daemon) => {}
            _ => panic!("expected daemon command"),
        }
    }

    #[test]
    fn test_serve_command_parses_with_defaults() {
        let cli = Cli::parse_from(["symforge", "serve"]);

        match cli.command {
            Some(Commands::Serve(args)) => {
                // No --listen: `listen` is `None` so the US1 free-port fallback
                // applies (prefer the default, else an OS-assigned free port).
                assert_eq!(args.listen, None);
                assert_eq!(args.api_key, None);
                assert_eq!(args.api_key_env, None);
            }
            _ => panic!("expected serve command"),
        }
    }

    #[test]
    fn test_serve_command_parses_flags() {
        let cli = Cli::parse_from([
            "symforge",
            "serve",
            "--listen",
            "0.0.0.0:9000",
            "--api-key-env",
            "SYMFORGE_KEY",
        ]);

        match cli.command {
            Some(Commands::Serve(args)) => {
                assert_eq!(args.listen.as_deref(), Some("0.0.0.0:9000"));
                assert_eq!(args.api_key, None);
                assert_eq!(args.api_key_env.as_deref(), Some("SYMFORGE_KEY"));
            }
            _ => panic!("expected serve command"),
        }
    }

    #[test]
    fn test_analytics_status_command_parses() {
        let cli = Cli::parse_from([
            "symforge",
            "analytics",
            "status",
            "--db-path",
            ".symforge/analytics.db",
        ]);

        match cli.command {
            Some(Commands::Analytics {
                command:
                    analytics::AnalyticsCommand::Status {
                        db_path: Some(db_path),
                    },
            }) => assert_eq!(db_path, std::path::PathBuf::from(".symforge/analytics.db")),
            _ => panic!("expected analytics status command"),
        }
    }

    #[test]
    fn test_hook_prompt_submit_command_parses() {
        let cli = Cli::parse_from(["symforge", "hook", "prompt-submit"]);

        match cli.command {
            Some(Commands::Hook {
                subcommand: Some(HookSubcommand::PromptSubmit),
                ..
            }) => {}
            _ => panic!("expected prompt-submit hook command"),
        }
    }

    #[test]
    fn test_hook_background_flag_parses_with_and_without_a_subcommand() {
        for (args, expected) in [
            (&["symforge", "hook"][..], false),
            (&["symforge", "hook", "--background"][..], true),
            (&["symforge", "hook", "edit", "--background"][..], true),
        ] {
            match Cli::parse_from(args).command {
                Some(Commands::Hook { background, .. }) => {
                    assert_eq!(background, expected, "{args:?}")
                }
                _ => panic!("expected hook command for {args:?}"),
            }
        }
    }

    #[test]
    fn test_hook_pre_tool_command_parses() {
        let cli = Cli::parse_from(["symforge", "hook", "pre-tool"]);

        match cli.command {
            Some(Commands::Hook {
                subcommand: Some(HookSubcommand::PreTool),
                ..
            }) => {}
            _ => panic!("expected pre-tool hook command"),
        }
    }

    #[test]
    fn test_trust_project_config_status_command_parses() {
        let cli = Cli::parse_from([
            "symforge",
            "trust",
            "project-config",
            "status",
            "--project",
            ".",
        ]);

        match cli.command {
            Some(Commands::Trust {
                subcommand:
                    trust::TrustSubcommand::ProjectConfig {
                        command: trust::ProjectConfigCommand::Status { project },
                    },
            }) => assert_eq!(project, std::path::PathBuf::from(".")),
            _ => panic!("expected trust project-config status command"),
        }
    }

    #[test]
    fn test_trust_project_config_accept_command_parses() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let cli = Cli::parse_from([
            "symforge",
            "trust",
            "project-config",
            "accept",
            "--project",
            ".",
            "--hash",
            hash,
        ]);

        match cli.command {
            Some(Commands::Trust {
                subcommand:
                    trust::TrustSubcommand::ProjectConfig {
                        command:
                            trust::ProjectConfigCommand::Accept {
                                project,
                                hash: parsed_hash,
                            },
                    },
            }) => {
                assert_eq!(project, std::path::PathBuf::from("."));
                assert_eq!(parsed_hash, hash);
            }
            _ => panic!("expected trust project-config accept command"),
        }
    }

    #[test]
    fn test_surface_flag_parses_for_init_update_and_hook() {
        match Cli::parse_from(["symforge", "init", "--surface", "full"]).command {
            Some(Commands::Init { surface, .. }) => assert_eq!(surface, Some(InitSurface::Full)),
            _ => panic!("expected init command"),
        }
        match Cli::parse_from(["symforge", "update", "--surface", "code"]).command {
            Some(Commands::Update { surface }) => assert_eq!(surface, Some(InitSurface::Code)),
            _ => panic!("expected update command"),
        }
        match Cli::parse_from(["symforge", "hook", "pre-tool", "--surface", "compact"]).command {
            Some(Commands::Hook { surface, .. }) => {
                assert_eq!(surface, Some(InitSurface::Compact));
            }
            _ => panic!("expected hook command"),
        }
        assert!(Cli::try_parse_from(["symforge", "init", "--surface", "bogus"]).is_err());
        // The documented names; `full`/`compact` stay accepted for existing hook commands.
        match Cli::parse_from(["symforge", "update", "--surface", "mcp-full"]).command {
            Some(Commands::Update { surface }) => assert_eq!(surface, Some(InitSurface::Full)),
            _ => panic!("expected update command"),
        }
        match Cli::parse_from(["symforge", "init", "--surface", "mcp-compact"]).command {
            Some(Commands::Init { surface, .. }) => assert_eq!(surface, Some(InitSurface::Compact)),
            _ => panic!("expected init command"),
        }
    }

    #[test]
    fn test_update_command_parses() {
        let cli = Cli::parse_from(["symforge", "update"]);

        match cli.command {
            Some(Commands::Update { surface: None }) => {}
            _ => panic!("expected update command"),
        }
    }

    #[test]
    fn test_setup_command_parses_with_defaults() {
        let cli = Cli::parse_from(["symforge", "setup"]);

        match cli.command {
            Some(Commands::Setup(args)) => {
                assert!(!args.non_interactive);
                assert_eq!(args.installation_type, None);
                assert_eq!(args.port, None);
                assert!(args.harnesses.is_empty());
                assert!(!args.yes);
            }
            _ => panic!("expected setup command"),
        }
    }

    #[test]
    fn test_setup_command_parses_flags() {
        let cli = Cli::parse_from([
            "symforge",
            "setup",
            "--non-interactive",
            "--installation-type",
            "both",
            "--port",
            "8787",
            "--harnesses",
            "claude,codex",
            "--yes",
        ]);

        match cli.command {
            Some(Commands::Setup(args)) => {
                assert!(args.non_interactive);
                assert_eq!(args.installation_type, Some(setup::InstallationType::Both));
                assert_eq!(args.port, Some(8787));
                assert_eq!(args.harnesses, vec!["claude", "codex"]);
                assert!(args.yes);
            }
            _ => panic!("expected setup command"),
        }
    }

    #[test]
    fn test_admin_command_parses_with_defaults() {
        let cli = Cli::parse_from(["symforge", "admin"]);

        match cli.command {
            Some(Commands::Admin(args)) => assert!(!args.no_open),
            _ => panic!("expected admin command"),
        }
    }
}

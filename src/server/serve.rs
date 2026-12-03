//! `symforge serve` async entrypoint and socket binding.
//!
//! [`run`] resolves the API key, computes loopback, enforces the secure-default
//! refuse-to-start rule, binds via [`bind_listener`]/[`probe_free_listener`],
//! then builds the [`ServerRuntime`], mounts the `/mcp` + `/admin`/`/api/v1`
//! routers behind Bearer auth and Origin gating, prints the attach URL, and
//! serves until shutdown.

use std::net::SocketAddr;
use std::sync::Arc;

use parking_lot::Mutex;

use super::api_keys::ApiKeyStore;
use super::auth::{AuthConfig, AuthLayerState};
use super::{ServerRuntime, admin, mcp_http};
use crate::domain::{
    ControlStateDir, RootCandidateSource, RootRequestMode, RootResolution, StatePlacement,
};
use crate::live_index::{LiveIndex, SharedIndex};
use crate::protocol::SymForgeServer;
use crate::sidecar::governor::RequestGovernor;
use crate::stel::ledger_store::StelLedgerStore;
use crate::watcher::WatcherInfo;

/// The default `--listen` bind address (loopback, fixed product port).
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8787";

/// Resolved inputs for the `serve` subcommand.
///
/// Deliberately NOT `Clone`: `bound_addr_tx` is a `sync_channel(1)` rendezvous
/// end. Cloning would let two `run()` calls share one channel — the second
/// `try_send` after the first receiver already consumed its slot would be
/// silently dropped, so the second call's caller would wait out its own
/// deadline for an address that was never coming. One `ServeArgs`, one `run()`.
#[derive(Debug)]
pub struct ServeArgs {
    /// `HOST:PORT` to bind. `PORT=0` requests an OS-assigned port.
    pub listen: String,
    /// Whether the operator explicitly supplied `--listen` (US1, FR-002/003).
    ///
    /// `false` means `listen` is the historical default ([`DEFAULT_LISTEN`]):
    /// serve prefers it but, if occupied, falls back to an OS-assigned free port
    /// rather than failing (no dead second listener). `true` means the operator
    /// chose the address, so it is honored exactly and an occupied port fails
    /// loudly (no silent substitution).
    pub explicit_listen: bool,
    /// Inline API key (`--api-key`).
    pub api_key: Option<String>,
    /// Name of an env var holding the API key (--api-key-env); used only when
    /// `api_key` is `None`.
    pub api_key_env: Option<String>,
    /// Optional one-shot report of the address this run actually bound.
    ///
    /// A background starter otherwise cannot learn the bound address without
    /// pre-binding a port itself, dropping the listener, and asking this run to
    /// re-bind the same number — a gap in which any other process can take it.
    /// Sending the address from inside `run`, once the listener is live, closes
    /// that gap: the caller is TOLD, never guesses. Send failures are ignored
    /// (the caller stopped caring), so this never affects serving.
    ///
    /// `Err` carries a bind failure (rendered, not the typed [`ServeError`] —
    /// keeps this channel `Send`-simple) so a starter with an `explicit_listen`
    /// occupied port learns that immediately instead of waiting out its full
    /// deadline for a report that a bind error already prevented.
    pub bound_addr_tx: Option<std::sync::mpsc::SyncSender<Result<SocketAddr, String>>>,
    /// Explicit workspace root to index and serve, skipping CWD discovery.
    ///
    /// `None` (every production path) keeps [`crate::discovery::find_project_root`]
    /// behaviour: walk up from the process CWD to the containing git root and
    /// index that whole tree. Tests pass a small fixture root here so a bind /
    /// reuse assertion does not pay for a cold scan of the host checkout —
    /// which on a large repository or a slow runner exceeds the start deadline
    /// even though nothing under test involves the index's contents.
    pub workspace_root: Option<std::path::PathBuf>,
    /// `--project ALIAS=PATH` entries (#875), as given; `run` validates them
    /// before binding. Empty keeps the one-repository behaviour above.
    pub projects: Vec<String>,
    /// `--allow-index-folder` (#875): let clients call `index_folder`. Startup
    /// refuses it beside several `--project` entries.
    pub allow_index_folder: bool,
}

impl Default for ServeArgs {
    fn default() -> Self {
        Self {
            listen: DEFAULT_LISTEN.to_string(),
            explicit_listen: false,
            api_key: None,
            api_key_env: None,
            bound_addr_tx: None,
            workspace_root: None,
            projects: Vec::new(),
            allow_index_folder: false,
        }
    }
}

/// Resolve the effective API key: `--api-key` wins, else `--api-key-env` (read
/// from the environment), else `None`.
pub fn resolve_api_key(api_key: Option<&str>, api_key_env: Option<&str>) -> Option<String> {
    if let Some(key) = api_key
        && !key.is_empty()
    {
        return Some(key.to_string());
    }
    if let Some(var) = api_key_env
        && let Ok(value) = std::env::var(var)
        && !value.is_empty()
    {
        return Some(value);
    }
    None
}

/// Enforce the inline-`--api-key` source policy (P2-E).
///
/// An inline `--api-key` is visible in process listings (`ps` / Windows Task
/// Manager / `/proc/<pid>/cmdline`), so it is a secret-leak vector on a routable
/// bind. This applies two rules, mirroring the secure-default refuse-to-start
/// rule but for the *key source* rather than the key's presence:
///
/// 1. **Warn** whenever a non-empty inline `--api-key` is used (any bind),
///    recommending `--api-key-env <VAR>` which keeps the secret out of argv.
/// 2. **Refuse** an inline `--api-key` on a **non-loopback** (network) bind:
///    a routable bind must source the key from the environment. Loopback binds
///    may still accept an inline key for local convenience.
///
/// `is_loopback` is computed by the caller from the parsed bind address. The
/// warning is emitted via `tracing::warn!` AND to stderr so an operator running
/// without a tracing subscriber still sees it. Returns
/// [`super::auth::AuthStartupError::InlineKeyOnNonLoopback`] on a refused config so `run`
/// exits before binding.
pub fn enforce_api_key_source_policy(
    api_key: Option<&str>,
    is_loopback: bool,
) -> Result<(), super::auth::AuthStartupError> {
    let inline_present = matches!(api_key, Some(key) if !key.is_empty());
    if !inline_present {
        return Ok(());
    }

    if !is_loopback {
        // Routable bind + inline key: refuse before binding. The operator must
        // pass --api-key-env so the secret never lands in argv.
        return Err(super::auth::AuthStartupError::InlineKeyOnNonLoopback);
    }

    // Loopback + inline key: allowed, but warn — inline keys are visible in
    // process listings even locally; --api-key-env is the recommended path.
    let msg = "WARNING: --api-key was passed inline; it is visible in process listings \
        (ps / Task Manager). Prefer --api-key-env <VAR> so the secret stays out of argv.";
    tracing::warn!("{msg}");
    eprintln!("{msg}");
    Ok(())
}

/// Whether a parsed bind address is loopback (`127.0.0.0/8` or `::1`).
///
/// P3-D (resolved): an IPv4-mapped IPv6 loopback (`[::ffff:127.0.0.1]`) is
/// normalized to its IPv4 form before the check, so it is correctly treated as
/// loopback (matching operator intent) rather than as a routable bind.
pub fn is_loopback_addr(addr: &SocketAddr) -> bool {
    let ip = match addr.ip() {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(std::net::IpAddr::V4)
            .unwrap_or(std::net::IpAddr::V6(v6)),
        other => other,
    };
    ip.is_loopback()
}

/// Bind a [`tokio::net::TcpListener`] on `addr`.
///
/// Mirrors the socket setup in [`crate::sidecar::server::spawn_sidecar`] except
/// for the platform-specific address-reuse policy: create a `socket2::Socket`,
/// set non-blocking, bind, listen with backlog 1024, then hand the std socket
/// to tokio. `socket2` is kept over `std::net::TcpListener::bind` — which
/// already implements exactly this platform reuse policy — for ONE reason: an
/// explicit 1024 backlog, which std does not expose.
///
/// On LINUX ONLY, `SO_REUSEADDR` is set so a restart on a FIXED serve port is
/// not blocked by a connection the previous process closed first. Measured,
/// that covers `FIN_WAIT_2` (a peer that never closed) as well as `TIME_WAIT`.
/// The flag is NOT self-sufficient: the bind only succeeds when the INCUMBENT
/// socket set it too, so the FIRST restart after upgrading from a build without
/// this flag can still fail `EADDRINUSE`, and only self-heals from the next
/// restart on.
///
/// Linux still refuses a second LIVE listener on the same address — sharing a
/// live port is `SO_REUSEPORT`'s job, not this flag's — so the explicit
/// `--listen` loud-failure contract (FR-002/003) is intact there. Verified for
/// both an identical `127.0.0.1:P` and a `0.0.0.0:P` over a live `127.0.0.1:P`.
///
/// The gate is `target_os = "linux"` and NOT `unix` because macOS/BSD does NOT
/// hold that second guarantee. Measured on `macos-latest` (CI job 89996269731):
/// with the flag set, `bind_listener("0.0.0.0:P")` SUCCEEDS over a live
/// `127.0.0.1:P`, so `explicit_wildcard_over_live_specific_still_fails_loudly`
/// failed there. Classic BSD `SO_REUSEADDR` permits a wildcard/specific overlap
/// even against a `TCP_LISTEN` incumbent. That is the same silent
/// "binds, looks healthy, accepts nothing" shape as the Windows bug below, and
/// it reaches the DEFAULT path — `bind_listener` is also the occupancy probe for
/// [`probe_free_listener`], whose fallback scans common loopback ports.
///
/// Accepted consequence: macOS/BSD keeps the fixed-port restart limitation the
/// flag would have fixed (`EADDRINUSE` until the remnant drains). That is a
/// known gap, not an oversight; it matches `main`'s behavior on every platform
/// before this change.
///
/// On Windows, `SO_REUSEADDR` is deliberately NOT set: there it lets two
/// listening sockets share one address when both sides opt in. That was a real,
/// shipped bug — a second `symforge serve --listen <occupied>` bound
/// successfully, printed a healthy attach URL, and then accepted ZERO
/// connections, with every request still going to the first server and no error
/// anywhere to explain it.
pub fn bind_listener(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    let domain = if addr.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let socket = socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
    #[cfg(target_os = "linux")]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    let std_listener: std::net::TcpListener = socket.into();
    tokio::net::TcpListener::from_std(std_listener)
}

/// Operator-friendly listen ports, in selection order. Corporate networks
/// routinely permit the 8000/5000 ranges but block ephemeral high ports, so a
/// no-explicit-port serve/admin start MUST resolve here and never drift to an
/// OS-assigned `:0` port (the 61850 problem). A short curated spread comes
/// first (memorable, non-adjacent), then the full 8000-8999 and 5000-5999
/// ranges guarantee a free port if one exists.
/// ponytail: ~2000 candidates; widen the ranges only if both ever fill.
pub(crate) fn operator_port_candidates() -> impl Iterator<Item = u16> {
    const SPREAD: [u16; 6] = [8080, 8088, 8181, 8585, 8686, 8989];
    SPREAD
        .into_iter()
        .chain(8000u16..=8999)
        .chain(5000u16..=5999)
}

/// Bind a verified-free listener, preferring `preferred` (US1, D1).
///
/// The race-free free-port primitive: when `preferred` is `Some` and non-zero,
/// attempt to bind it via [`bind_listener`]; on success return that live
/// listener. On a bind failure (the port is occupied), or when `preferred` is
/// `None`, bind the first free [`operator_port_candidates`] port (8000-8999 then
/// 5000-5999) — never an OS-assigned ephemeral port, which corporate networks
/// routinely block (the 61850 problem). An explicit `:0` `preferred` is honored
/// verbatim (callers/tests that truly want an OS port). Each candidate bind is
/// atomic, so the returned listener is guaranteed-free with no check-then-bind
/// TOCTOU gap; the caller serves directly on it, so reported URL == bound URL
/// (FR-020).
///
/// This is the production path: it never drops and rebinds, so there is no
/// window for another process to steal the chosen port. The thin
/// [`probe_free_port`] wrapper exists for the decision-logic unit tests and
/// callers that only need the resolved address.
pub fn probe_free_listener(
    preferred: Option<SocketAddr>,
) -> std::io::Result<tokio::net::TcpListener> {
    if let Some(addr) = preferred {
        // Explicit ephemeral (`:0`) is honored verbatim.
        if addr.port() == 0 {
            return bind_listener(addr);
        }
        if let Ok(listener) = bind_listener(addr) {
            return Ok(listener);
        }
    }
    // No preference, or the preferred port was occupied: bind the first free
    // operator port in the corporate-friendly ranges. NEVER an OS ephemeral port.
    for port in operator_port_candidates() {
        let addr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port);
        if let Ok(listener) = bind_listener(addr) {
            return Ok(listener);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        "no free operator port available in 8000-8999 or 5000-5999",
    ))
}

/// Resolve a verified-free [`SocketAddr`], preferring `preferred` (US1, D1).
///
/// Wraps [`probe_free_listener`]: tries `preferred` via a real bind, else falls
/// back to the first free operator-range port (never an OS ephemeral port —
/// see [`operator_port_candidates`]), and returns the listener's
/// `local_addr()`. The probe listener is dropped before returning, leaving a
/// small rebind window — a second process could, in principle, grab the freed
/// port between this call and the caller's rebind. Production serve uses
/// [`probe_free_listener`] (which threads the live listener through, eliminating
/// the window); this address-returning form is for callers that only need the
/// decision (e.g. a "suggested free port" in the setup wizard) and the unit
/// tests asserting the selection logic without holding a listener.
///
/// Signature per `contracts/free-port.md` / T005.
pub fn probe_free_port(preferred: Option<SocketAddr>) -> std::io::Result<SocketAddr> {
    let listener = probe_free_listener(preferred)?;
    listener.local_addr()
}

/// Error returned by [`run`] before/while binding the operator server.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// `--listen` could not be parsed as a `HOST:PORT` socket address.
    #[error("invalid --listen address {addr:?}: {source}")]
    InvalidListen {
        addr: String,
        #[source]
        source: std::net::AddrParseError,
    },
    /// Secure-default policy refused the requested bind (non-loopback, no key).
    #[error(transparent)]
    Startup(#[from] super::auth::AuthStartupError),
    /// The tool allow-list (`SYMFORGE_TOOLS` / `--tools`) names something that
    /// is not available, or conflicts with `SYMFORGE_SURFACE` (#874).
    #[error("{0}")]
    ToolAllowList(String),
    /// A `--project` entry (or `--allow-index-folder` beside several) is invalid
    /// (#875). Refused before binding, never served as an empty index.
    #[error("{0}")]
    Projects(String),
    /// The socket could not be bound (e.g. address already in use).
    #[error("failed to bind {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    /// The project index could not be loaded for serving.
    #[error("failed to load project index for serving: {source}")]
    IndexLoad {
        #[source]
        source: anyhow::Error,
    },
    /// The axum server returned an error while serving.
    #[error("operator server error: {source}")]
    Serve {
        #[source]
        source: std::io::Error,
    },
}

/// Build the in-process [`SharedIndex`] for serving.
///
/// Resolves the project root (`discovery::find_project_root`) and loads it —
/// snapshot-first, exactly like the stdio local path (spec 026): a fresh
/// `.symforge/index.bin` rehydrates in well under a second (no re-parsing),
/// with the SAME staleness gate `persist::load_snapshot` applies everywhere
/// and a background verification pass reconciling against current disk state.
/// Only when no usable snapshot exists does serve pay the synchronous cold
/// `LiveIndex::load` it always paid. When no safe root is found, serves over
/// an empty index — `tools/list` still responds; a client may `index_folder`
/// after attaching only when the operator passed `--allow-index-folder` (#875).
/// An explicit `--project` root never takes this path: it refuses instead.
///
/// The fourth tuple element carries the snapshot's mtime map when the fast
/// path was taken; the caller spawns `persist::background_verify` with it
/// (this function is sync — it cannot spawn).
type LoadedServeIndex = (
    SharedIndex,
    Option<std::path::PathBuf>,
    Option<StatePlacement>,
    Option<std::collections::HashMap<String, u64>>,
    Option<Arc<crate::live_index::index_lifecycle::activation::ProjectSourceAuthority>>,
);

fn load_serve_index(
    workspace_root: Option<&std::path::Path>,
) -> Result<LoadedServeIndex, ServeError> {
    // An explicit root answers the same question CWD discovery does — "which
    // tree does this launch serve?" — so it is resolved through the SAME guard
    // and binding path, never trusted blindly.
    let discovered = match workspace_root {
        Some(root) => Some(root.to_path_buf()),
        None => crate::discovery::find_project_root(),
    };
    let Some(root) = discovered else {
        return Ok((LiveIndex::empty(), None, None, None, None));
    };
    let RootResolution::Bound(binding) = crate::discovery::resolve_root_candidate(
        &root,
        RootCandidateSource::LaunchCwd,
        RootRequestMode::Automatic,
    ) else {
        return Ok((LiveIndex::empty(), None, None, None, None));
    };
    load_bound_serve_index(binding)
}

/// Load one already-bound root for serving (snapshot first, else cold).
fn load_bound_serve_index(
    binding: crate::domain::RootBinding,
) -> Result<LoadedServeIndex, ServeError> {
    let state_placement = crate::discovery::resolve_state_placement(&binding);
    let root = binding.canonical_root;
    let admission = crate::live_index::index_lifecycle::activation::admit_project(
        crate::live_index::index_lifecycle::process_runtime::SurfaceKind::Serve,
        &root,
        &binding.root_id.0,
        binding.access_mode,
        &state_placement,
    )
    .map_err(|refusal| ServeError::IndexLoad {
        source: anyhow::anyhow!("project admission refused: {refusal:?}"),
    })?;
    let source_authority =
        crate::live_index::index_lifecycle::activation::project_source_authority(&root);
    let admitted_physical_root = admission
        .binding()
        .map_err(|refusal| ServeError::IndexLoad {
            source: anyhow::anyhow!("project admission retired: {refusal:?}"),
        })?
        .physical_root();
    if source_authority.admission_binding().physical_root() != admitted_physical_root {
        return Err(ServeError::IndexLoad {
            source: anyhow::anyhow!("admitted serve source changed before snapshot restore"),
        });
    }

    // Fast path: rehydrate the persisted snapshot (staleness-gated
    // inside `load_snapshot`) instead of re-parsing the tree.
    if let Some(snapshot) =
        crate::live_index::persist::load_snapshot_bound(&root, &state_placement, &source_authority)
            .map_err(|refusal| ServeError::IndexLoad {
                source: anyhow::anyhow!("admitted snapshot load refused: {refusal:?}"),
            })?
    {
        let file_count = snapshot.files.len();
        let snapshot_mtimes: std::collections::HashMap<String, u64> = snapshot
            .files
            .iter()
            .map(|(path, file)| (path.clone(), file.mtime_secs))
            .collect();
        let (live, code_signals) =
            crate::live_index::persist::snapshot_to_live_index_with_code_signals_bound(
                snapshot,
                &root,
                &source_authority,
            )
            .map_err(|refusal| ServeError::IndexLoad {
                source: anyhow::anyhow!("admitted snapshot source refused: {refusal:?}"),
            })?;
        tracing::info!(
            files = file_count,
            load_source = ?live.load_source(),
            snapshot_verify_state = ?live.snapshot_verify_state(),
            "serve: loaded serialized index from .symforge/index.bin"
        );
        let shared = crate::live_index::SharedIndexHandle::shared_restored_for_state_placement_with_code_signals(
            live,
            &root,
            &state_placement,
            code_signals,
        );
        return Ok((
            shared,
            Some(root),
            Some(state_placement),
            Some(snapshot_mtimes),
            Some(source_authority),
        ));
    }

    let index = LiveIndex::load_for_state_placement(&root, &state_placement)
        .map_err(|source| ServeError::IndexLoad { source })?;
    Ok((
        index,
        Some(root),
        Some(state_placement),
        None,
        Some(source_authority),
    ))
}

/// One validated `--project ALIAS=PATH` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSpec {
    pub alias: String,
    pub path: std::path::PathBuf,
}

/// Parse one `--project` value. The alias ends at the FIRST `=`, so a path may
/// itself contain `=` (and a Windows drive colon). The alias follows the
/// daemon's selector rules: a name, never a path and never the `*` wildcard.
pub fn parse_project_spec(raw: &str) -> Result<ProjectSpec, String> {
    let Some((alias, path)) = raw.split_once('=') else {
        return Err(format!("--project {raw:?}: expected ALIAS=PATH"));
    };
    let alias_problem = if alias.is_empty() {
        Some("must not be empty")
    } else if alias.chars().any(char::is_whitespace) {
        Some("must not contain whitespace")
    } else if alias.contains(',') {
        Some("must not contain a comma (aliases are listed comma-separated)")
    } else if alias.contains('/') || alias.contains('\\') {
        Some("must not contain / or \\ (an alias is a name, not a path)")
    } else if alias == "*" {
        Some("must not be * (it selects every project)")
    } else if alias.chars().any(char::is_control) {
        Some("must not contain control characters")
    } else {
        None
    };
    if let Some(problem) = alias_problem {
        return Err(format!("--project {raw:?}: the alias {problem}"));
    }
    if path.is_empty() {
        return Err(format!(
            "--project {raw:?}: expected ALIAS=PATH, PATH is empty"
        ));
    }
    Ok(ProjectSpec {
        alias: alias.to_string(),
        path: std::path::PathBuf::from(path),
    })
}

/// Validate the whole `--project` list: every entry parses, aliases are unique
/// case-insensitively, and `--allow-index-folder` stays single-repository.
pub fn parse_project_specs(
    raw: &[String],
    allow_index_folder: bool,
) -> Result<Vec<ProjectSpec>, String> {
    let specs = raw
        .iter()
        .map(|entry| parse_project_spec(entry))
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = std::collections::HashSet::new();
    if let Some(duplicate) = specs
        .iter()
        .find(|spec| !seen.insert(spec.alias.to_lowercase()))
    {
        return Err(format!(
            "--project: duplicate alias {:?} (aliases are compared case-insensitively)",
            duplicate.alias
        ));
    }
    if allow_index_folder && specs.len() > 1 {
        return Err(
            "--allow-index-folder lets a client replace the served repository, so it is only \
             accepted with at most one --project entry"
                .to_string(),
        );
    }
    Ok(specs)
}

/// Refuse two `--project` roots that are equal (one state directory written
/// twice) or nested (one repository reachable through another's alias).
fn refuse_overlapping_roots(
    bindings: &[(String, crate::domain::RootBinding)],
) -> Result<(), ServeError> {
    for (index, (alias, binding)) in bindings.iter().enumerate() {
        for (other_alias, other) in &bindings[index + 1..] {
            let (root, other_root) = (&binding.canonical_root, &other.canonical_root);
            let problem = if root == other_root {
                format!(
                    "--project {alias} and {other_alias} name the same repository ({})",
                    root.display()
                )
            } else if other_root.starts_with(root) {
                format!(
                    "--project {other_alias} ({}) is inside --project {alias} ({})",
                    other_root.display(),
                    root.display()
                )
            } else if root.starts_with(other_root) {
                format!(
                    "--project {alias} ({}) is inside --project {other_alias} ({})",
                    root.display(),
                    other_root.display()
                )
            } else {
                continue;
            };
            return Err(ServeError::Projects(format!(
                "{problem}; list repositories that neither equal nor contain each other"
            )));
        }
    }
    Ok(())
}

/// Bind one `--project` path through the same authority `index_folder` uses
/// (protected roots need operator configuration). Refuses, never empties.
fn bind_project_spec(spec: &ProjectSpec) -> Result<crate::domain::RootBinding, ServeError> {
    let refuse = |why: String| {
        ServeError::Projects(format!(
            "--project {}={}: {why}",
            spec.alias,
            spec.path.display()
        ))
    };
    match crate::protocol::tools::resolve_explicit_index_folder_root(&spec.path) {
        RootResolution::Bound(binding) => Ok(binding),
        RootResolution::Unbound { reason, .. } => Err(refuse(match reason {
            crate::domain::UnboundReason::Refused(_) if !spec.path.exists() => {
                "the path does not exist".to_string()
            }
            crate::domain::UnboundReason::Refused(reason) => {
                format!("the path cannot be served ({})", reason.code())
            }
            other => format!("the path cannot be served ({other:?})"),
        })),
    }
}

/// Construct the [`ServerRuntime`] over every loaded repository (#875).
///
/// Builds one [`SymForgeServer`] per repository through [`build_repo_server`]
/// (the same dispatcher stdio constructs, no logic fork), puts them in the
/// `/mcp` routing registry, and adds a default [`RequestGovernor`]. The runtime
/// ledger summary and the API-key store belong to the first listed repository.
fn build_serve_runtime(
    repos: Vec<LoadedRepo>,
    allow_index_folder: bool,
    fixed_roots: Option<crate::worktree::ServeRoots>,
    auth: AuthConfig,
) -> ServerRuntime {
    // #875: the first listed repository also owns the process-level stores: the
    // runtime's ledger summary and the hashed API-key store open under ITS
    // state dir. Every repository keeps its own index, watcher, ledger and
    // knowledge state; nothing below is shared between entries.
    let first_index = Arc::clone(&repos[0].index);
    let first_state_dir = repos[0]
        .state_placement
        .as_ref()
        .and_then(|placement| placement.directory())
        .cloned();
    let mut served = Vec::with_capacity(repos.len());
    let mut first_ledger = None;
    for repo in repos {
        let (server, ledger) = build_repo_server(repo);
        if first_ledger.is_none() {
            first_ledger = Some(ledger);
        }
        served.push(server);
    }

    // 006 G-039: the hashed product API-key store shares the exact same typed
    // project state owner. It cannot reconstruct placement from the source root.
    let phase = std::time::Instant::now();
    let key_store: Option<Arc<ApiKeyStore>> = first_state_dir
        .as_ref()
        .map(|state_dir| Arc::new(ApiKeyStore::open(state_dir)));
    tracing::info!("serve: runtime/key store in {:?}", phase.elapsed());

    // `/mcp` dispatches through a clone of the first repository's server that
    // carries the registry; clones share every `Arc`, so a one-repository serve
    // answers exactly as it did before routing existed.
    let mut front = served[0].server.clone();
    front.serve_projects = Some(Arc::new(
        crate::protocol::serve_projects::ServeProjects::new(
            served,
            allow_index_folder,
            fixed_roots,
        ),
    ));
    let protocol = Arc::new(front);
    // P2-F (resolved): the governor is now consulted on the `/mcp` HTTP path.
    // `mcp_http::build_mcp_router` wraps the route with `apply_governor`, which
    // acquires one concurrency permit per request from this shared governor and
    // releases it on completion — bounding concurrent operator clients to
    // `max_concurrency` (queued/shed with 503 beyond that). No longer dead.
    let governor = Arc::new(RequestGovernor::new());

    // The runtime holds a clone of the same underlying store (the `Sqlite`
    // variant shares its `Arc<Mutex<Connection>>`), so `status`'s `summary()`
    // observes exactly the rows the dispatcher wrote — surviving restart.
    let runtime_store = first_ledger.flatten().map(|store| (*store).clone());

    let phase = std::time::Instant::now();
    let mut runtime =
        ServerRuntime::build_runtime(first_index, protocol, governor, auth, runtime_store);
    if let Some(store) = key_store {
        runtime = runtime.with_key_store(store);
    }
    tracing::info!("serve: runtime/server runtime in {:?}", phase.elapsed());
    runtime
}

/// One loaded repository, before its server is built.
struct LoadedRepo {
    alias: String,
    index: SharedIndex,
    repo_root: Option<std::path::PathBuf>,
    state_placement: Option<StatePlacement>,
}

/// Build one repository's [`SymForgeServer`] — the same dispatcher stdio uses —
/// with its own durable ledger, and start its file watcher.
///
/// US3/T028+T029: the durable store is opened **before** the protocol
/// dispatcher so the same `Arc<StelLedgerStore>` is shared into both the
/// dispatcher (write-through on each `symforge`/`symforge_edit` invocation via
/// `finalize_symforge_with_ledger`) and the [`ServerRuntime`] (read path for
/// the `status` summary). One physical store = one durable ledger path, so no
/// economics row is counted twice across the in-memory and durable sinks. A
/// store that cannot open degrades to `Disabled` inside `open` (FR-011).
///
/// #875: a client can no longer start a watcher through `index_folder`, so
/// serve starts one per bound repository here. A watch that cannot register is
/// latched `Degraded` by the watcher task and `health` for that repository
/// reports it; a repository with no root has none and reports `off`.
fn build_repo_server(
    repo: LoadedRepo,
) -> (
    crate::protocol::serve_projects::ServedRepo,
    Option<Arc<StelLedgerStore>>,
) {
    let project_state_dir = repo
        .state_placement
        .as_ref()
        .and_then(|placement| placement.directory());
    // Sub-phase timings. `serve: runtime built in` measures 2.8s on a
    // genuinely-cold index but only ~22ms when the index came from a snapshot
    // restore — a ~126x gap for what should be identical work. Two plausible
    // causes were measured and REFUTED: it is not a concurrent snapshot write
    // (the cold path spawns no background_verify at all), and it is not
    // first-time sqlite creation (a second cold start with the databases
    // already present still took 2.798s). Schema generation cannot explain it
    // either, being byte-identical on both paths. Name each sub-phase so the
    // next measurement points at the culprit instead of guessing again.
    let phase = std::time::Instant::now();
    let ledger_store: Option<Arc<StelLedgerStore>> = project_state_dir.map(|state_dir| {
        Arc::new(StelLedgerStore::open(
            state_dir,
            format!("serve-{}", std::process::id()),
        ))
    });
    tracing::info!("serve: runtime/ledger store in {:?}", phase.elapsed());

    let watcher_info = Arc::new(Mutex::new(WatcherInfo::default()));
    let phase = std::time::Instant::now();
    let mut server = SymForgeServer::new_with_state_placement(
        Arc::clone(&repo.index),
        repo.alias.clone(),
        Arc::clone(&watcher_info),
        repo.repo_root.clone(),
        repo.state_placement,
        None,
    );
    tracing::info!("serve: runtime/protocol server in {:?}", phase.elapsed());
    // Share the SAME store allocation with the dispatcher so durable
    // write-through (T028) and the runtime summary read (T029) use one path.
    if let Some(store) = ledger_store.as_ref() {
        server = server.with_stel_ledger_store(Arc::clone(store));
    }
    if let Some(root) = repo.repo_root {
        let handle = crate::watcher::restart_watcher(root, repo.index, watcher_info, None);
        // Held where `index_folder` looks for it, so an allowed replace stops it.
        server.watcher_handle.lock().replace(handle);
    }
    (
        crate::protocol::serve_projects::ServedRepo {
            alias: repo.alias,
            server,
        },
        ledger_store,
    )
}

/// `symforge serve` entrypoint (US1 — `/mcp` over Streamable HTTP).
///
/// Resolves the key, parses `--listen`, computes loopback, and enforces the
/// refuse-to-start rule **before** opening any socket. On a permitted config it
/// loads the project index, builds the [`ServerRuntime`] (the same shared
/// `SymForgeServer` stdio uses — no logic fork), mounts the `/mcp` Streamable
/// HTTP router with the Bearer auth layer in front, prints the attach URL to
/// stdout, and runs one long-lived server until a shutdown signal arrives with
/// graceful drain: SIGINT (Ctrl+C) on all platforms, plus SIGTERM on Unix so the
/// server drains under Docker/K8s/systemd (P2-B).
pub async fn run(args: ServeArgs) -> Result<(), ServeError> {
    // V11 bootstrap (Feature 020 Slice 4, T030, C4b): the serve surface runs
    // the process activation ceremony before any socket opens.
    crate::live_index::index_lifecycle::activation::activate_surface(
        crate::live_index::index_lifecycle::process_runtime::SurfaceKind::Serve,
    );
    // #874: serve refuses any allow-list problem before binding; stdio, whose
    // stderr is usually hidden, warns and reports it in `status` instead.
    match crate::protocol::surface_probe::check_tool_allow_list() {
        Ok(problems) if problems.is_empty() => {}
        Ok(problems) => return Err(ServeError::ToolAllowList(problems.join("; "))),
        Err(fatal) => return Err(ServeError::ToolAllowList(fatal)),
    }
    let api_key = resolve_api_key(args.api_key.as_deref(), args.api_key_env.as_deref());
    let auth = AuthConfig::new(api_key);

    let addr: SocketAddr = args
        .listen
        .parse()
        .map_err(|source| ServeError::InvalidListen {
            addr: args.listen.clone(),
            source,
        })?;
    let is_loopback = is_loopback_addr(&addr);

    // P2-E: enforce the inline-key source policy before binding — warn on any
    // inline --api-key (recommend --api-key-env), and refuse an inline key on a
    // non-loopback bind (the secret would be visible in process listings).
    enforce_api_key_source_policy(args.api_key.as_deref(), is_loopback)?;

    // Secure default (G-033): refuse a routable bind with no key before binding.
    auth.refuse_to_start(is_loopback)?;

    // Load the shared index, then bind. Load before bind so an index failure does
    // not leave a half-open listener. Both startup phases log their span: the
    // gap between "LiveIndex loaded" and "listening" was measured at more than
    // the load itself on this repo, and an unattributed slow phase is exactly
    // what let the load-duration under-report go unnoticed.
    // #875: every `--project` entry is validated and bound before anything
    // loads; a bad entry refuses the start instead of serving an empty index.
    let specs = parse_project_specs(&args.projects, args.allow_index_folder)
        .map_err(ServeError::Projects)?;
    let bindings = specs
        .iter()
        .map(|spec| bind_project_spec(spec).map(|binding| (spec.alias.clone(), binding)))
        .collect::<Result<Vec<_>, _>>()?;
    refuse_overlapping_roots(&bindings)?;
    // Worktree rerouting on edit tools may not leave the listed roots; the
    // registry carries them, so each serve enforces its own set.
    let fixed_roots = (!bindings.is_empty()).then(|| {
        Arc::new(
            bindings
                .iter()
                .map(|(alias, binding)| (alias.clone(), binding.canonical_root.clone()))
                .collect::<Vec<_>>(),
        )
    });

    let phase = std::time::Instant::now();
    let loaded = if bindings.is_empty() {
        let loaded = load_serve_index(args.workspace_root.as_deref())?;
        let alias = loaded
            .1
            .as_ref()
            .and_then(|root| root.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or("project")
            .to_string();
        vec![(alias, loaded)]
    } else {
        bindings
            .into_iter()
            .map(|(alias, binding)| load_bound_serve_index(binding).map(|loaded| (alias, loaded)))
            .collect::<Result<Vec<_>, _>>()?
    };
    tracing::info!("serve: index ready in {:?}", phase.elapsed());
    let mut repos = Vec::with_capacity(loaded.len());
    for (alias, (index, repo_root, state_placement, snapshot_mtimes, source_authority)) in loaded {
        // `load_serve_index` admitted the resolved binding before any source proof.
        // Spec 026: a snapshot-restored index reconciles against current disk
        // state in the background (same verify pass the stdio path spawns); tools
        // serve immediately with the honest SnapshotRestore/Pending trust labels.
        if let (Some(mtimes), Some(root), Some(authority)) =
            (snapshot_mtimes, repo_root.clone(), source_authority)
        {
            let bg_index = index.clone();
            tokio::spawn(async move {
                crate::live_index::persist::background_verify_cancellable_bound(
                    bg_index,
                    root,
                    mtimes,
                    authority,
                    || false,
                )
                .await;
            });
        }
        repos.push(LoadedRepo {
            alias,
            index,
            repo_root,
            state_placement,
        });
    }
    let control_state_dir: Option<ControlStateDir> =
        crate::paths::process_control_state_placement()
            .directory()
            .cloned();
    let phase = std::time::Instant::now();
    let runtime = build_serve_runtime(repos, args.allow_index_folder, fixed_roots, auth.clone());
    tracing::info!("serve: runtime built in {:?}", phase.elapsed());

    // US1 (FR-001/002/003): an explicit operator-chosen `--listen` is honored
    // exactly — an occupied port fails loudly (no substitution). The default
    // address (no `--listen`) prefers `DEFAULT_LISTEN` but, if occupied, falls
    // back to an OS-assigned free port via `probe_free_listener` (which threads
    // the live listener through — no rebind window, no dead second listener).
    let bind_result = if args.explicit_listen {
        bind_listener(addr)
    } else {
        probe_free_listener(Some(addr))
    }
    .and_then(|listener| {
        listener
            .local_addr()
            .map(|local_addr| (listener, local_addr))
    });

    // Report the outcome to a background starter, if one asked, BEFORE
    // propagating a bind error with `?`. Without this, a starter waiting on
    // `bound_addr_tx` for an occupied explicit `--listen` would see no send at
    // all and sit out its full deadline, then report a misleading "did not
    // report a bound address" timeout instead of the real "port occupied"
    // error. A closed receiver (no starter waiting) is not an error either way.
    let (listener, local_addr) = match bind_result {
        Ok(pair) => pair,
        Err(source) => {
            if let Some(tx) = args.bound_addr_tx.as_ref() {
                let _ = tx.try_send(Err(format!("failed to bind {addr}: {source}")));
            }
            return Err(ServeError::Bind { addr, source });
        }
    };
    if let Some(tx) = args.bound_addr_tx.as_ref() {
        let _ = tx.try_send(Ok(local_addr));
    }

    // All merged routes share the same Bearer, Origin, and open-loopback authority gates.
    let mcp_router = mcp_http::build_mcp_router(&runtime, local_addr);
    let admin_router = admin::build_admin_router(&runtime);
    let merged = mcp_router.merge(admin_router);
    let mut auth_state = AuthLayerState::new(auth, is_loopback);
    if let Some(store) = runtime.key_store() {
        auth_state = auth_state.with_key_store(Arc::clone(store));
    }
    let app = super::auth::apply_http_gates(merged, local_addr, auth_state);

    // Attach URL to stdout (the operator copies this into a second client).
    let attach_url = format!(
        "http://{host}:{port}{path}",
        host = local_addr.ip(),
        port = local_addr.port(),
        path = mcp_http::MCP_PATH,
    );
    println!("{attach_url}");

    // First-run / post-update onboarding banner (FR-009). Best-effort: a state
    // read/write failure never affects serve. Shows once per build version, and
    // only when anchored to a project data dir (no root => skip silently).
    //
    // When a sibling AAP checkout is detected (008 US3 / FR-006), the banner also
    // surfaces the operator `/admin` panel URL and the AAP embed path dependency
    // (the AAP-native integration route). Detection is read-only.
    if let Some(control_state_dir) = control_state_dir.as_ref() {
        let state_path = crate::cli::onboarding::state_path(control_state_dir);
        let mut sink = crate::cli::onboarding::StderrSink;
        let detection = crate::server::aap::AapDetection::resolve();
        let aap_banner = detection.detected.then(|| {
            let admin_url = format!(
                "http://{host}:{port}{path}",
                host = local_addr.ip(),
                port = local_addr.port(),
                path = crate::server::admin::ADMIN_PATH,
            );
            crate::cli::onboarding::AapBanner {
                admin_url,
                embed_path_dep: crate::server::aap::embed_cargo_snippet(),
            }
        });
        crate::cli::onboarding::maybe_show_banner_with_aap(
            &state_path,
            env!("CARGO_PKG_VERSION"),
            &attach_url,
            aap_banner.as_ref(),
            &mut sink,
        );
    }

    tracing::info!(
        addr = %local_addr,
        auth = if runtime.auth().requires_auth(is_loopback) { "required" } else { "loopback-open" },
        "operator server listening; MCP surface mounted at {}",
        mcp_http::MCP_PATH
    );

    // Graceful shutdown (P2-B). On Unix, drain on either SIGINT (Ctrl+C) or
    // SIGTERM (the signal Docker/K8s/systemd send to stop a container/unit) so
    // the server actually drains under orchestration instead of being killed.
    // On Windows, only Ctrl+C is available.
    let shutdown = async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            // If SIGTERM cannot be registered, fall back to Ctrl+C only rather
            // than failing the serve loop.
            let mut sigterm = signal(SignalKind::terminate()).ok();
            match sigterm.as_mut() {
                Some(term) => {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = term.recv() => {}
                    }
                }
                None => {
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        tracing::info!("shutdown signal received, stopping operator server");
    };

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|source| ServeError::Serve { source })?;

    // P2-3: after the HTTP server drains, wait (bounded) for any durable ledger
    // writes scheduled via `spawn_blocking` just before shutdown to finish, so
    // the economics ledger does not lose events accepted at the very end. A
    // stuck DB cannot hang shutdown — the drain times out and logs the residual.
    if let Some(projects) = runtime.protocol().serve_projects.as_ref() {
        for repo in projects.repos() {
            repo.server
                .ledger_write_tracker()
                .drain(std::time::Duration::from_secs(5))
                .await;
        }
    }

    tracing::info!("operator server shut down cleanly");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::sync::Mutex;

    /// Serializes process-env mutation across the env-dependent tests in this
    /// module (in addition to the suite-wide `--test-threads=1`).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Spec 026: serve restores from a fresh `.symforge/index.bin` instead of
    /// re-parsing — the fast path returns a SnapshotRestore-labeled index plus
    /// the mtime map the caller hands to `background_verify`. Without a
    /// snapshot the cold path still loads (and returns no mtime map).
    #[test]
    fn load_serve_index_restores_snapshot_when_present() {
        let dir = tempfile::TempDir::new().expect("fixture root");
        std::fs::create_dir(dir.path().join(".git")).expect("plant .git");
        std::fs::write(dir.path().join("lib.rs"), "pub fn seeded() {}\n").expect("seed file");

        // Cold path first: no snapshot on disk yet.
        let (cold, root, placement, mtimes, _) =
            load_serve_index(Some(dir.path())).expect("cold load");
        assert!(mtimes.is_none(), "no snapshot => no verify map");
        let root = root.expect("root bound");
        let placement = placement.expect("state placement resolved");
        assert_eq!(cold.read().file_count(), 1);

        // Persist the checkpoint the daemon/stdio paths write.
        crate::live_index::persist::checkpoint_shared_index(&cold, &root, &placement)
            .expect("write snapshot");

        // Warm path: the snapshot must be restored, not re-parsed.
        let (warm, _, _, mtimes, _) = load_serve_index(Some(dir.path())).expect("warm load");
        assert_eq!(
            warm.read().load_source(),
            crate::live_index::store::IndexLoadSource::SnapshotRestore,
            "serve must rehydrate a fresh snapshot"
        );
        assert_eq!(warm.read().file_count(), 1);
        let mtimes = mtimes.expect("snapshot restore returns the verify map");
        assert!(mtimes.contains_key("lib.rs"), "mtime map keys: {mtimes:?}");
    }

    #[test]
    fn resolve_api_key_prefers_inline_over_env() {
        let _guard = ENV_LOCK.lock().unwrap();
        let var = "SYMFORGE_TEST_SERVE_KEY_PREFER";
        #[allow(unsafe_code)] // test-only env mutation under ENV_LOCK + --test-threads=1.
        // SAFETY: serialized by ENV_LOCK; suite runs single-threaded.
        unsafe {
            std::env::set_var(var, "from_env")
        };
        let resolved = resolve_api_key(Some("from_inline"), Some(var));
        assert_eq!(resolved.as_deref(), Some("from_inline"));
        #[allow(unsafe_code)] // test-only env restore under ENV_LOCK + --test-threads=1.
        unsafe {
            std::env::remove_var(var)
        };
    }

    #[test]
    fn resolve_api_key_falls_back_to_env() {
        let _guard = ENV_LOCK.lock().unwrap();
        let var = "SYMFORGE_TEST_SERVE_KEY_FALLBACK";
        #[allow(unsafe_code)] // test-only env mutation under ENV_LOCK + --test-threads=1.
        unsafe {
            std::env::set_var(var, "from_env")
        };
        let resolved = resolve_api_key(None, Some(var));
        assert_eq!(resolved.as_deref(), Some("from_env"));
        #[allow(unsafe_code)] // test-only env restore under ENV_LOCK + --test-threads=1.
        unsafe {
            std::env::remove_var(var)
        };
    }

    #[test]
    fn resolve_api_key_none_when_unset() {
        let _guard = ENV_LOCK.lock().unwrap();
        let var = "SYMFORGE_TEST_SERVE_KEY_UNSET";
        #[allow(unsafe_code)] // test-only env restore under ENV_LOCK + --test-threads=1.
        unsafe {
            std::env::remove_var(var)
        };
        assert_eq!(resolve_api_key(None, Some(var)), None);
        assert_eq!(resolve_api_key(None, None), None);
        // Empty inline key is treated as unset.
        assert_eq!(resolve_api_key(Some(""), None), None);
    }

    #[test]
    fn inline_key_on_loopback_is_allowed_with_warning() {
        // P2-E: an inline key on loopback is permitted (warns, does not refuse).
        assert!(enforce_api_key_source_policy(Some("k"), true).is_ok());
    }

    #[test]
    fn inline_key_on_non_loopback_is_refused() {
        // P2-E: an inline key on a routable bind is refused (argv leak vector).
        let err = enforce_api_key_source_policy(Some("k"), false)
            .expect_err("inline key on non-loopback must refuse");
        assert_eq!(
            err,
            super::super::auth::AuthStartupError::InlineKeyOnNonLoopback
        );
    }

    #[test]
    fn no_inline_key_passes_policy_on_any_bind() {
        // No inline key: policy is a no-op regardless of bind (env/none handled
        // by the secure-default refuse-to-start rule, not this source policy).
        assert!(enforce_api_key_source_policy(None, true).is_ok());
        assert!(enforce_api_key_source_policy(None, false).is_ok());
        // Empty inline key is treated as "not provided".
        assert!(enforce_api_key_source_policy(Some(""), false).is_ok());
    }

    #[tokio::test]
    async fn run_refuses_inline_key_on_non_loopback() {
        // P2-E end-to-end: a routable bind WITH an inline key still refuses to
        // start (before binding) because the key would leak via argv.
        let args = ServeArgs {
            listen: "0.0.0.0:8787".to_string(),
            explicit_listen: true,
            api_key: Some("inline-secret".to_string()),
            api_key_env: None,
            bound_addr_tx: None,
            workspace_root: None,
            ..ServeArgs::default()
        };
        let err = run(args)
            .await
            .expect_err("non-loopback + inline key must refuse");
        assert!(matches!(
            err,
            ServeError::Startup(super::super::auth::AuthStartupError::InlineKeyOnNonLoopback)
        ));
    }

    #[test]
    fn is_loopback_addr_classifies_v4_and_v6() {
        assert!(is_loopback_addr(&SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            8787
        )));
        assert!(is_loopback_addr(&SocketAddr::new(
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            8787
        )));
        // P3-D: an IPv4-mapped IPv6 loopback is normalized and treated as loopback.
        assert!(is_loopback_addr(
            &"[::ffff:127.0.0.1]:8787"
                .parse()
                .expect("v4-mapped loopback parses")
        ));
        assert!(!is_loopback_addr(&SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
            8787
        )));
        assert!(!is_loopback_addr(&SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
            8787
        )));
    }

    #[tokio::test]
    async fn run_refuses_non_loopback_without_key() {
        let args = ServeArgs {
            listen: "0.0.0.0:8787".to_string(),
            explicit_listen: true,
            api_key: None,
            api_key_env: None,
            bound_addr_tx: None,
            workspace_root: None,
            ..ServeArgs::default()
        };
        let err = run(args)
            .await
            .expect_err("non-loopback + no key must refuse");
        assert!(matches!(err, ServeError::Startup(_)));
    }

    /// #874: an unknown `SYMFORGE_TOOLS` name refuses serve before any bind,
    /// even when a valid name remains (stdio would warn instead).
    #[tokio::test]
    async fn run_refuses_an_unknown_tool_allow_list_name() {
        use crate::protocol::surface_probe::SurfaceEnvVarGuard;
        let _tools = SurfaceEnvVarGuard::set("SYMFORGE_TOOLS", Some("status,bogus"));
        let _surface = SurfaceEnvVarGuard::set("SYMFORGE_SURFACE", None);
        let args = ServeArgs {
            listen: "127.0.0.1:0".to_string(),
            explicit_listen: true,
            api_key: None,
            api_key_env: None,
            bound_addr_tx: None,
            workspace_root: None,
            ..ServeArgs::default()
        };
        let err = run(args).await.expect_err("unknown name must refuse");
        assert!(
            matches!(&err, ServeError::ToolAllowList(text) if text.contains("bogus")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn run_rejects_unparseable_listen() {
        let args = ServeArgs {
            listen: "not-an-address".to_string(),
            explicit_listen: true,
            api_key: Some("k".to_string()),
            api_key_env: None,
            bound_addr_tx: None,
            workspace_root: None,
            ..ServeArgs::default()
        };
        let err = run(args).await.expect_err("bad --listen must error");
        assert!(matches!(err, ServeError::InvalidListen { .. }));
    }

    #[test]
    fn parse_project_spec_splits_at_the_first_equals() {
        let spec = parse_project_spec(r"a=C:\work\x=y").expect("drive colon and = in the path");
        assert_eq!(spec.alias, "a");
        assert_eq!(spec.path, std::path::PathBuf::from(r"C:\work\x=y"));
        assert!(
            parse_project_spec(r"C:\work")
                .expect_err("no =")
                .contains("ALIAS=PATH")
        );
        for bad in [
            "=p",
            " a=p",
            "a =p",
            "my repo=p",
            "a,b=p",
            "a/b=p",
            r"a\b=p",
            "*=p",
            "a=",
            "a\tb=p",
        ] {
            assert!(parse_project_spec(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn parse_project_specs_refuses_duplicates_and_allow_with_several() {
        let list = |entries: &[&str]| entries.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        let duplicate = parse_project_specs(&list(&["Repo=/a", "repo=/b"]), false)
            .expect_err("case-insensitive duplicate");
        assert!(duplicate.contains("duplicate"), "{duplicate}");
        let allow = parse_project_specs(&list(&["a=/a", "b=/b"]), true).expect_err("allow + two");
        assert!(allow.contains("--allow-index-folder"), "{allow}");
        assert_eq!(
            parse_project_specs(&list(&["a=/a"]), true)
                .expect("allow + one")
                .len(),
            1
        );
        assert!(
            parse_project_specs(&[], true)
                .expect("allow + none")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn bind_listener_binds_ephemeral_loopback_port() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let listener = bind_listener(addr).expect("bind ephemeral loopback");
        let local = listener.local_addr().expect("local_addr");
        assert!(local.ip().is_loopback());
        assert_ne!(local.port(), 0, "OS must assign a concrete port");
    }

    #[tokio::test]
    async fn probe_free_port_uses_preferred_when_free() {
        // Reserve an OS-assigned port, then free it, so we have a known-free
        // address to prefer. probe_free_port must return exactly that port.
        let scratch = bind_listener("127.0.0.1:0".parse().unwrap()).expect("scratch bind");
        let preferred = scratch.local_addr().expect("local_addr");
        drop(scratch);

        let chosen = probe_free_port(Some(preferred)).expect("probe a free preferred port");
        assert_eq!(
            chosen, preferred,
            "a free preferred port is honored exactly"
        );
    }

    /// Occupy a loopback port with an **exclusive** listener (plain `std` bind)
    /// — the honest reproduction of a real squatter (`wslrelay`/another
    /// service). What makes it exclusive is that it is actively LISTENING, not
    /// its reuse flag: on Unix `std::net::TcpListener::bind` sets
    /// `SO_REUSEADDR` itself, and a second bind of a live listening address is
    /// refused there regardless (sharing a live port is `SO_REUSEPORT`'s job);
    /// on Windows two sockets share a port only if BOTH set `SO_REUSEADDR`, and
    /// [`bind_listener`] does not set it there. Either way the probe must fall
    /// back rather than share.
    fn occupy_exclusive() -> (std::net::TcpListener, SocketAddr) {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("exclusive occupy a loopback port");
        let addr = listener.local_addr().expect("local_addr");
        (listener, addr)
    }

    /// True when `port` is in the operator-friendly ranges (8000-8999 /
    /// 5000-5999) that `operator_port_candidates` scans — never an OS ephemeral
    /// high port that a corporate network would block (the 61850 problem).
    fn in_operator_range(port: u16) -> bool {
        (8000..=8999).contains(&port) || (5000..=5999).contains(&port)
    }

    #[tokio::test]
    async fn probe_free_port_falls_back_to_operator_range_when_preferred_occupied() {
        // Occupy a port exclusively, then prefer it: probe must fall back to a
        // DIFFERENT free loopback port IN THE OPERATOR RANGES (never the occupied
        // port, never an OS ephemeral high port).
        let (occupied_listener, occupied) = occupy_exclusive();

        let chosen = probe_free_port(Some(occupied)).expect("probe falls back to a free port");
        assert_ne!(
            chosen.port(),
            occupied.port(),
            "must not pick the occupied port"
        );
        assert!(chosen.ip().is_loopback(), "fallback stays on loopback");
        assert!(
            in_operator_range(chosen.port()),
            "fallback must be an operator-range port (8000-8999/5000-5999), not ephemeral: {}",
            chosen.port()
        );

        // The fallback address is genuinely bindable (verified-free).
        let rebind = bind_listener(chosen).expect("the chosen fallback port is free");
        drop(rebind);
        drop(occupied_listener);
    }

    #[tokio::test]
    async fn probe_free_listener_threads_a_live_listener() {
        // The production primitive returns a live, serving-capable listener with
        // no rebind window. Occupy the preferred port exclusively and confirm the
        // returned listener is on a different, concrete port.
        let (occupied_listener, occupied) = occupy_exclusive();

        let listener = probe_free_listener(Some(occupied)).expect("probe a live fallback listener");
        let local = listener.local_addr().expect("local_addr");
        assert_ne!(
            local.port(),
            occupied.port(),
            "fell back off the occupied port"
        );
        assert!(
            in_operator_range(local.port()),
            "fallback must be an operator-range port, not ephemeral: {}",
            local.port()
        );
        drop(listener);
        drop(occupied_listener);
    }

    #[tokio::test]
    async fn probe_free_port_none_preference_uses_operator_range() {
        // No preference: bind the first free OPERATOR-RANGE loopback port
        // (8000-8999/5000-5999), never an OS ephemeral high port that corporate
        // networks block (the 61850 problem).
        let chosen = probe_free_port(None).expect("probe with no preference");
        assert!(chosen.ip().is_loopback());
        assert!(
            in_operator_range(chosen.port()),
            "no-preference bind must be in the operator ranges, not ephemeral: {}",
            chosen.port()
        );
    }

    /// One `/mcp` request at `version`; 2026-07-28 also carries its required
    /// per-request `_meta` and method headers.
    async fn serve_rpc(
        url: &str,
        version: &str,
        method: &str,
        mut params: serde_json::Value,
    ) -> serde_json::Value {
        let modern = version == "2026-07-28";
        if modern {
            params["_meta"] = serde_json::json!({
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientCapabilities": {},
            });
        }
        let mut request = reqwest::Client::new()
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("Authorization", "Bearer sf_serve_view_key")
            .header("MCP-Protocol-Version", version);
        if modern {
            request = request.header("Mcp-Method", method);
            if let Some(name) = params["name"].as_str() {
                request = request.header("Mcp-Name", name.to_string());
            }
        }
        let body = request
            .json(&serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
            }))
            .send()
            .await
            .expect("request sent")
            .json::<serde_json::Value>()
            .await
            .expect("JSON-RPC body");
        assert!(body.get("error").is_none(), "{method} at {version}: {body}");
        body["result"].clone()
    }

    #[tokio::test]
    async fn multi_repo_server_view_returns_structured_content_where_schema_listed() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        ); // these tests exercise the granular tools
        let loaded = |alias: &str| LoadedRepo {
            alias: alias.to_string(),
            index: LiveIndex::empty(),
            repo_root: None,
            state_placement: None,
        };
        let runtime = build_serve_runtime(
            vec![loaded("a"), loaded("b")],
            false,
            None,
            AuthConfig::new(Some("sf_serve_view_key".to_string())),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = super::super::apply_bearer_auth(
            mcp_http::build_mcp_router(&runtime, addr),
            AuthLayerState::new(runtime.auth().clone(), true),
        );
        let join = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}/mcp");

        let mut texts = Vec::new();
        for version in ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"] {
            let structured = version >= "2025-06-18";
            let listed = serve_rpc(&url, version, "tools/list", serde_json::json!({})).await;
            let tools = listed["tools"].as_array().expect("tools array");
            let status = tools
                .iter()
                .find(|tool| tool["name"] == "status")
                .unwrap_or_else(|| panic!("status listed at {version}"));
            let expected_schema = structured.then(|| serde_json::json!({"type": "object"}));
            assert_eq!(
                status.get("outputSchema"),
                expected_schema.as_ref(),
                "{version}"
            );
            assert!(
                tools.iter().all(|tool| tool["name"] != "health"),
                "{version}"
            );
            for tool in ["status", "health"] {
                let result = serve_rpc(
                    &url,
                    version,
                    "tools/call",
                    serde_json::json!({"name": tool, "arguments": {}}),
                )
                .await;
                assert_ne!(result["isError"], true, "{tool} at {version}: {result}");
                let rows = result.get("structuredContent");
                if structured {
                    let rows = rows.unwrap_or_else(|| panic!("{tool} at {version}: {result}"));
                    let aliases: Vec<_> = rows["repositories"]
                        .as_array()
                        .expect("object with repositories rows")
                        .iter()
                        .map(|row| row["name"].clone())
                        .collect();
                    assert_eq!(aliases, ["a", "b"], "{tool} at {version}");
                } else {
                    assert!(rows.is_none(), "{tool} at {version}: {result}");
                }
                texts.push(result["content"][0]["text"].as_str().map(str::to_string));
            }
        }
        assert!(
            texts[0]
                .as_deref()
                .is_some_and(|t| t.contains("── served repositories ──"))
        );
        assert!(
            texts.windows(2).all(|pair| pair[0] == pair[1]),
            "text is byte-identical on every revision: {texts:?}"
        );
        join.abort();
    }
}

//! The binary's whole dispatcher, hoisted from `src/main.rs` (Feature 020
//! Slice 4, C5 prep): the exposure flip retired the raw `symforge::*`
//! module surface the binary consumed, so the dispatch logic lives in the
//! crate and the binary is a shim over `server_api::run`, which wires here.

use parking_lot::Mutex;
use std::sync::Arc;

use crate::live_index::persist;
use crate::{
    cli, daemon, discovery, live_index, observability, protocol, server, sidecar, version_registry,
    watcher,
};
use clap::Parser;
use rmcp::serve_server;
use std::ffi::OsString;

/// How a completed dispatch ended, for the `server_api::run` mapping. The
/// serve refusal is a DISTINCT success-shaped exit (the cli-serve contract
/// maps it to process exit code 2), not an error: the server declined to
/// come up and reported that as its outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainExit {
    /// The dispatched command completed successfully.
    Success,
    /// `symforge serve` refused to start (secure-default startup checks).
    ServeRefusedToStart,
    /// `symforge code run` or `symforge q` emitted a structured `"status": "error"` JSON body to stdout.
    JsonCommandError,
}

/// Run the symforge CLI with `args` (`argv\[0\]` included), exactly as the
/// binary's `main` always has.
pub fn run_main(args: Vec<OsString>) -> anyhow::Result<MainExit> {
    // Record this binary's path+version so a stale durable binary can be
    // detected later (see `version_registry`). Best-effort and read-mostly;
    // runs before the `--version` fast path so the npm-installed binary
    // registers itself when the user verifies an update with `symforge --version`.
    version_registry::record_self_default();

    if cli::version::is_version_request(&args) {
        return cli::version::run_version().map(|()| MainExit::Success);
    }

    let cli = cli::Cli::parse_from(args);
    let completed = match cli.command {
        Some(cli::Commands::Analytics { command }) => cli::analytics::run_analytics(&command),
        Some(cli::Commands::Init {
            client,
            scan,
            apply,
            serve_url,
            serve_key,
            code_skill,
            skill_only,
            surface,
            user_scope,
        }) => {
            if scan {
                cli::init::run_scan(apply, serve_url, serve_key)
            } else {
                cli::init::run_init_with_options_scoped(
                    client, code_skill, skill_only, surface, user_scope,
                )
            }
        }
        Some(cli::Commands::Daemon) => run_daemon(),
        Some(cli::Commands::IndexFormat) => {
            println!("{}", crate::live_index::persist::SNAPSHOT_FORMAT_VERSION);
            Ok(())
        }
        Some(cli::Commands::Serve(args)) => return run_serve(args),
        Some(cli::Commands::Setup(args)) => cli::setup::run(args),
        Some(cli::Commands::Admin(args)) => cli::admin::run(args),
        Some(cli::Commands::Hook {
            subcommand,
            background,
            ..
        }) => cli::hook::run_hook(subcommand.as_ref(), background),
        Some(cli::Commands::Trust { subcommand }) => cli::trust::run_trust(&subcommand),
        Some(cli::Commands::Update { surface }) => cli::update::run_update(surface),
        Some(cli::Commands::Code(args)) => return cli::code::run_code_cli(args),
        Some(cli::Commands::Query(args)) => return cli::code::run_query_cli(args),
        None => run_mcp_server(),
    };
    completed.map(|()| MainExit::Success)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StartupPlan {
    Daemon { root: std::path::PathBuf },
    LocalAutoIndex { root: std::path::PathBuf },
    LocalEmpty { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StartupIndexLogView {
    Ready {
        file_count: usize,
        symbol_count: usize,
        parsed_count: usize,
        partial_parse_count: usize,
        failed_count: usize,
        duration_ms: u64,
    },
    Degraded {
        summary: String,
    },
}

fn startup_index_log_view(
    published: &live_index::PublishedIndexState,
) -> Option<StartupIndexLogView> {
    match published.status {
        live_index::PublishedIndexStatus::Ready => Some(StartupIndexLogView::Ready {
            file_count: published.file_count,
            symbol_count: published.symbol_count,
            parsed_count: published.parsed_count,
            partial_parse_count: published.partial_parse_count,
            failed_count: published.failed_count,
            duration_ms: published.load_duration.as_millis() as u64,
        }),
        live_index::PublishedIndexStatus::Degraded => Some(StartupIndexLogView::Degraded {
            summary: published
                .degraded_summary
                .clone()
                .unwrap_or_else(|| "circuit breaker tripped".to_string()),
        }),
        live_index::PublishedIndexStatus::Empty | live_index::PublishedIndexStatus::Loading => None,
    }
}

pub(crate) const NO_SAFE_ROOT_REASON: &str =
    "no safe project root found: launch cwd is not a git checkout root — starting with empty index";

fn local_empty_reason(should_auto_index: bool) -> &'static str {
    if !should_auto_index {
        "SYMFORGE_AUTO_INDEX=false — starting with empty index"
    } else {
        NO_SAFE_ROOT_REASON
    }
}

fn startup_plan(
    should_auto_index: bool,
    resolved_root: Option<std::path::PathBuf>,
    daemon_available: bool,
) -> StartupPlan {
    match (resolved_root, daemon_available) {
        (Some(root), true) => StartupPlan::Daemon { root },
        (Some(root), false) => StartupPlan::LocalAutoIndex { root },
        (None, _) => StartupPlan::LocalEmpty {
            reason: local_empty_reason(should_auto_index).to_string(),
        },
    }
}

// V11 callbacks census (Feature 020 Slice 4, C3b): ProjectStateDir checkpoint
// writes only (permit-free StateWriteAuthorized per the frozen contract) — it
// snapshots the published index and mutates no repository-source bytes, so it
// holds no source-observation or publication authority.
fn spawn_periodic_checkpoint(
    server: protocol::SymForgeServer,
    interval: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            run_periodic_checkpoint(&server, interval).await;
        }
    })
}

async fn acquire_activation(
    lane: &Arc<tokio::sync::Mutex<()>>,
    interval: std::time::Duration,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    if let Ok(guard) = Arc::clone(lane).try_lock_owned() {
        return Some(guard);
    }
    if interval.is_zero() {
        return None;
    }
    // Tokio's mutex is fair: queueing lets a periodic capture take its turn
    // after the current guarded nested call instead of timing out behind a
    // holder that outlasts one shortened checkpoint interval.
    Some(Arc::clone(lane).lock_owned().await)
}

#[cfg(debug_assertions)]
async fn checkpoint_test_barrier(stage: &str) {
    let Ok(dir) = std::env::var("SYMFORGE_TEST_CHECKPOINT_BARRIER_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let _ = std::fs::write(dir.join(format!("{stage}.ready")), b"");
    let release = dir.join(format!("{stage}.release"));
    while !release.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

async fn run_periodic_checkpoint(server: &protocol::SymForgeServer, interval: std::time::Duration) {
    use crate::domain::{CapabilityStatus, CapabilityUnavailableReason};

    let lane = Arc::clone(&server.code_mode_activation_lane);
    let Some(first_activation) = acquire_activation(&lane, interval).await else {
        return;
    };
    let Some(root) = server.capture_repo_root() else {
        return;
    };
    let Some(placement) = server.capture_state_placement() else {
        return;
    };
    let index = server.index.shared();
    let generation = index.current_project_generation();
    drop(first_activation);

    let reconcile_root = root.clone();
    let reconcile_placement = placement.clone();
    let reconcile_index = Arc::clone(&index);
    let prepared = tokio::task::spawn_blocking(move || {
        let capture = persist::begin_periodic_checkpoint(&reconcile_root, &reconcile_placement)?;
        persist::reconcile_periodic_checkpoint_dismissals(
            &reconcile_index,
            &reconcile_root,
            generation,
        );
        anyhow::Ok(capture)
    })
    .await;
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(join_error) => {
            tracing::warn!(
                interval_secs = interval.as_secs(),
                "periodic checkpoint task panicked: {join_error}"
            );
            return;
        }
    };
    let result = match prepared {
        Ok(capture) => {
            #[cfg(debug_assertions)]
            checkpoint_test_barrier("recheck").await;
            let Some(second_activation) = acquire_activation(&lane, interval).await else {
                return;
            };
            if server.capture_repo_root().as_ref() != Some(&root)
                || server.capture_state_placement().as_ref() != Some(&placement)
                || server.index.shared().current_project_generation() != generation
            {
                return;
            }
            let input = persist::capture_periodic_checkpoint(&index, &root, capture);
            drop(second_activation);
            #[cfg(debug_assertions)]
            checkpoint_test_barrier("before_write").await;
            let write_root = root.clone();
            let write_placement = placement.clone();
            let written = tokio::task::spawn_blocking(move || {
                input.and_then(|input| {
                    let Some(input) = input else {
                        return Ok(None);
                    };
                    persist::write_periodic_checkpoint(input, &write_root, &write_placement)
                })
            })
            .await;
            match written {
                Ok(result) => result,
                Err(join_error) => {
                    tracing::warn!(
                        interval_secs = interval.as_secs(),
                        "periodic checkpoint task panicked: {join_error}"
                    );
                    return;
                }
            }
        }
        Err(error) => Err(error),
    };
    let Some(result) = result.transpose() else {
        return;
    };
    {
        let _activation = server.code_mode_activation_lane.lock().await;
        if server.capture_repo_root().as_ref() == Some(&root)
            && server.capture_state_placement().as_ref() == Some(&placement)
            && server.index.shared().current_project_generation() == generation
        {
            *server.persistence_health.write() = if result.is_ok() {
                CapabilityStatus::Available
            } else {
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::PersistentStateUnavailable,
                }
            };
        }
    }
    match result {
        Ok(report) => tracing::info!(
            bytes = report.bytes,
            files = report.files,
            path = %report.path.display(),
            "periodic checkpoint wrote .symforge/index.bin"
        ),
        Err(error) => tracing::warn!(
            interval_secs = interval.as_secs(),
            "periodic checkpoint failed: {error:#}"
        ),
    }
}

fn run_daemon() -> anyhow::Result<()> {
    #[cfg(windows)]
    if std::env::var_os(daemon::DAEMON_SPAWN_RELAY_ENV).is_some() {
        return daemon::spawn_daemon_from_relay();
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        // Default worker_threads = num_cpus. Tool handlers that acquire
        // std::sync::RwLock are wrapped in spawn_blocking (see daemon.rs
        // call_tool_handler), so they run on the blocking thread pool
        // (up to 512 threads) and don't starve async workers.
        .build()?
        .block_on(async {
            let daemon_log = daemon::open_daemon_log();
            observability::init_daemon_tracing(daemon_log)?;
            daemon::run_daemon_until_shutdown("127.0.0.1").await
        })
}

fn run_serve(args: cli::serve::ServeCliArgs) -> anyhow::Result<MainExit> {
    // `--tools` sets this process's allow-list, ahead of `SYMFORGE_TOOLS`;
    // `server::serve::run` validates it before binding.
    if let Some(tools) = args.tools.clone() {
        protocol::surface_probe::set_tools_override(tools);
    }
    if let Some(surface) = args.surface {
        protocol::surface_probe::set_surface_override(surface.into_profile());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        observability::init_tracing()?;
        // Secure-startup checks (key resolution, loopback, refuse-to-start) run
        // inside `server::serve::run` before any bind; on a permitted config it
        // mounts `/mcp` and runs until shutdown. Map only the tracing-init error
        // to anyhow here; the serve result stays a typed `ServeError` so
        // refuse-to-start can map to exit code 2 in the shim.
        Ok::<Result<(), server::serve::ServeError>, anyhow::Error>(
            server::serve::run(args.into_serve_args()).await,
        )
    })?;

    match result {
        Ok(()) => Ok(MainExit::Success),
        // Secure-default refuse-to-start is exit code 2 (cli-serve contract):
        // distinct from a generic failure so operators/CI can detect a refused
        // bind specifically. Print the cause; the typed exit carries the code
        // through server_api::run to the binary shim (C5: the lib no longer
        // exits the process itself).
        Err(server::serve::ServeError::Startup(err)) => {
            eprintln!("error: {err}");
            Ok(MainExit::ServeRefusedToStart)
        }
        Err(
            server::serve::ServeError::ToolAllowList(problem)
            | server::serve::ServeError::Projects(problem),
        ) => {
            eprintln!("error: {problem}");
            Ok(MainExit::ServeRefusedToStart)
        }
        Err(other) => Err(anyhow::Error::from(other)),
    }
}

fn run_mcp_server() -> anyhow::Result<()> {
    std::thread::spawn(cli::update::remove_update_leftovers);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    protocol::stdio_relay::remember_executable();
    let (served, relayed) = runtime.block_on(async {
        let served = run_mcp_server_async().await;
        (served, protocol::stdio_relay::finished().await)
    });
    if relayed || protocol::stale_connector::is_stale() {
        // The client still holds stdin open, and dropping the runtime would wait
        // for that read.
        runtime.shutdown_background();
    }
    served
}

async fn run_mcp_server_async() -> anyhow::Result<()> {
    observability::init_tracing()?;

    // #874: an allow-list with no available tool would serve nothing, so stdio
    // refuses to start. Other problems are warned once here and, because stderr
    // is usually hidden from the agent, also shown in `status` and in the
    // instructions.
    for problem in protocol::surface_probe::check_tool_allow_list().map_err(anyhow::Error::msg)? {
        tracing::warn!("{problem}");
    }

    // V11 bootstrap (Feature 020 Slice 4, T030, C4b): the stdio surface runs
    // the process activation ceremony before the transport comes up — both
    // the daemon-proxied and local paths below serve only afterwards.
    live_index::index_lifecycle::activation::activate_surface(
        live_index::index_lifecycle::process_runtime::SurfaceKind::Stdio,
    );

    // INFR-02: Auto-index on startup (configurable via SYMFORGE_AUTO_INDEX)
    let should_auto_index = std::env::var("SYMFORGE_AUTO_INDEX")
        .map(|v| v != "false")
        .unwrap_or(true);

    let resolved_root = if should_auto_index {
        discovery::find_project_root()
    } else {
        None
    };

    let use_daemon = std::env::var("SYMFORGE_NO_DAEMON")
        .map(|v| v == "0" || v.is_empty())
        .unwrap_or(true);
    if use_daemon {
        protocol::stale_connector::watch();
    }

    // 012 D4-B (defer launch pin): the launch-CWD bind fires ONLY when
    // `find_project_root()` resolved a usable root (env override or a safe CWD
    // walk). That is the single-harness happy path — a found root pins the
    // daemon session, which now opens BEHIND the transport: the deferred front
    // answers the handshake while the session (or the local fallback index) is
    // built, because building it can take minutes on a large repository.
    //
    // When `resolved_root` is `None` (home-CWD launchers such as Cursor, or a
    // forbidden/too-broad CWD) we deliberately do NOT pin anything: we fall
    // through to the local empty-index startup. A legacy-lifecycle client's
    // declared `roots` then bind the workspace at `on_initialized`
    // (`bind_workspace_from_client_roots`); a modern 2026-07-28
    // discover-lifecycle client never sends `notifications/initialized`, so it
    // binds via `index_folder` instead, with the residual unbound case
    // disclosed through `_meta` project evidence (spec 025 FR-319). Eagerly
    // pinning a home/forbidden CWD is exactly the wrong-repo binding C4 fixes,
    // so deferring on `None` is the fix, not a regression.
    match startup_plan(should_auto_index, resolved_root, use_daemon) {
        StartupPlan::Daemon { root } => {
            run_deferred_mcp_server_async(root, true, should_auto_index).await
        }
        StartupPlan::LocalAutoIndex { root } => {
            run_deferred_mcp_server_async(root, false, should_auto_index).await
        }
        StartupPlan::LocalEmpty { .. } => {
            if use_daemon {
                tokio::spawn(async {
                    if let Err(error) = daemon::ensure_daemon_running_for_unbound_connector().await
                    {
                        tracing::warn!(
                            %error,
                            "daemon startup from an unbound connector failed"
                        );
                    }
                });
            }
            run_local_mcp_server_async(should_auto_index, None, StdioServe::Direct).await
        }
    }
}

/// Where a built stdio server goes.
enum StdioServe {
    /// Straight onto the stdio transport, served until the client leaves.
    Direct,
    /// Into the deferred front that is already serving stdio; returns once the
    /// front has shut down.
    Deferred {
        startup: Arc<tokio::sync::watch::Sender<protocol::deferred_stdio::StdioStartup>>,
        shutdown: tokio::sync::watch::Receiver<bool>,
    },
}

/// End the stdio service once a stale connector has answered its last open call.
/// The service sends the answers still in progress before it closes.
fn end_when_stale(service: rmcp::service::RunningServiceCancellationToken) {
    if protocol::stdio_relay::is_relayed() {
        return;
    }
    tokio::spawn(async move {
        protocol::stale_connector::leave().await;
        service.cancel();
    });
}

async fn serve_stdio(server: protocol::SymForgeServer, serve: StdioServe) -> anyhow::Result<()> {
    match serve {
        StdioServe::Direct => {
            // Boxed: rustc cannot prove a task holding the transport's trait
            // objects `Send` through this call.
            let serving: std::pin::Pin<Box<dyn Future<Output = _> + Send>> =
                Box::pin(serve_server(server, protocol::stdio_relay::transport()));
            let service = serving.await?;
            end_when_stale(service.cancellation_token());
            // Wait for either MCP server shutdown (stdin EOF) or Ctrl+C/SIGTERM.
            tokio::select! {
                result = service.waiting() => { result?; }
                _ = tokio::signal::ctrl_c() => {
                    tracing::info!("Ctrl+C received, shutting down");
                }
            }
        }
        StdioServe::Deferred {
            startup,
            mut shutdown,
        } => {
            startup.send_replace(protocol::deferred_stdio::StdioStartup::Ready(Arc::new(
                server,
            )));
            // An error means the front dropped its sender: it is gone either way.
            let _ = shutdown.wait_for(|stop| *stop).await;
        }
    }
    Ok(())
}

/// Serve stdio on the deferred front handler while the project runtime is
/// built behind it: a daemon session when `use_daemon`, else (or when the
/// daemon cannot be reached) the local index. `initialize` never waits on it.
async fn run_deferred_mcp_server_async(
    root: std::path::PathBuf,
    use_daemon: bool,
    should_auto_index: bool,
) -> anyhow::Result<()> {
    let (front, startup) = protocol::deferred_stdio::DeferredStdioServer::new(&root);
    let publish = Arc::new(startup);
    let mut started = publish.subscribe();
    let (shutdown, shutdown_signal) = tokio::sync::watch::channel(false);
    let runtime = tokio::spawn(async move {
        let _unpublished =
            protocol::deferred_stdio::StartupGuard(Arc::clone(&publish), shutdown_signal.clone());
        let mut client_left = shutdown_signal.clone();
        let serve = StdioServe::Deferred {
            startup: Arc::clone(&publish),
            shutdown: shutdown_signal,
        };
        let result = if use_daemon {
            // The daemon may take minutes to open the project; a client that
            // leaves meanwhile must not hold this process open for it.
            let connected = tokio::select! {
                connected = daemon::connect_or_spawn_session(
                    &root,
                    "mcp-stdio",
                    Some(std::process::id()),
                ) => connected,
                _ = client_left.wait_for(|stop| *stop) => return Ok(()),
            };
            match connected {
                Ok(session) => match tokio::select! {
                    restored = daemon::restore_handed_over(session) => restored,
                    _ = client_left.wait_for(|stop| *stop) => return Ok(()),
                } {
                    Ok(session) => {
                        // From here on an update can hand this session over.
                        session.save_handover();
                        daemon::run_then_close_session(session.clone(), async |slot| {
                            run_remote_mcp_server_async(session, serve, slot).await
                        })
                        .await
                    }
                    Err(error) => Err(error),
                },
                Err(_)
                    if !protocol::stdio_relay::is_relayed()
                        && protocol::stale_connector::refusal(None).await.is_some() =>
                {
                    Ok(())
                }
                // The local index would not hold the projects handed over.
                Err(error)
                    if protocol::stdio_relay::is_relayed()
                        && daemon::handover_file().is_some_and(|path| path.exists()) =>
                {
                    Err(error)
                }
                Err(error) => {
                    tracing::warn!(
                        root = %root.display(),
                        "daemon-backed startup failed, falling back to local mode: {error}"
                    );
                    run_local_mcp_server_async(should_auto_index, Some(root), serve).await
                }
            }
        } else {
            run_local_mcp_server_async(should_auto_index, Some(root), serve).await
        };
        if let Err(error) = &result
            && protocol::stdio_relay::is_relayed()
        {
            // Before `initialize` the relay keeps the old service; after it, the
            // relay answers what is open. Staying would fail every later call.
            tracing::error!("the server started by the relay cannot serve: {error:#}");
            std::process::exit(1);
        }
        // A runtime that never came up must say so; one that was already
        // serving keeps its Ready state for the rest of the shutdown.
        if let Err(error) = &result {
            publish.send_if_modified(|state| {
                let starting = matches!(state, protocol::deferred_stdio::StdioStartup::Starting);
                if starting {
                    *state =
                        protocol::deferred_stdio::StdioStartup::Failed(format!("{error:#}").into());
                }
                starting
            });
        }
        result
    });

    // A server the relay started answers `initialize` only once it holds its
    // session: failing before that leaves the relay with the old service.
    if protocol::stdio_relay::is_relayed() {
        let _ = tokio::time::timeout(
            protocol::stdio_relay::RESTORE_WAIT,
            started.wait_for(|state| {
                !matches!(state, protocol::deferred_stdio::StdioStartup::Starting)
            }),
        )
        .await;
    }

    tracing::info!("serving MCP on stdio while the project runtime starts");
    let service = match serve_server(front, protocol::stdio_relay::transport()).await {
        Ok(service) => service,
        Err(error) => {
            // The runtime task may already hold a daemon session; let it
            // close that before the process goes, exactly as on a normal exit.
            let _ = shutdown.send(true);
            let _ = runtime.await;
            return Err(error.into());
        }
    };
    end_when_stale(service.cancellation_token());
    let served = tokio::select! {
        result = service.waiting() => result.map(|_| ()).map_err(anyhow::Error::from),
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("Ctrl+C received, shutting down");
            Ok(())
        }
    };
    // The runtime tears down (daemon session close, index snapshot, sidecar)
    // only after the front is done with it.
    let _ = shutdown.send(true);
    let runtime = runtime.await;
    served?;
    runtime?
}

/// Serves one daemon-backed stdio session. Closing that session is the
/// caller's job (`daemon::run_then_close_session`), so it happens on every
/// exit path, `?` returns included; this fn only publishes the slot the
/// current session lives in.
async fn run_remote_mcp_server_async(
    session: daemon::DaemonSessionClient,
    serve: StdioServe,
    current_session: &mut Option<daemon::SessionSlot>,
) -> anyhow::Result<()> {
    let control_state_dir = crate::paths::process_control_state_placement()
        .directory()
        .cloned();
    if let (Some(port), Some(state_dir)) = (session.port(), control_state_dir.as_ref()) {
        // Task 8: one atomic per-adapter descriptor instead of the fixed
        // port/pid/session files — a second adapter on the same root can no
        // longer be overwritten or deleted by this one.
        sidecar::port_file::write_session_descriptor(
            state_dir,
            port,
            Some(session.session_id()),
            session.project_root(),
            session.daemon_started_at(),
        )?;
    }

    let state_placement = session.project_root().and_then(|root| {
        match discovery::resolve_root_candidate(
            root,
            crate::domain::RootCandidateSource::LaunchCwd,
            crate::domain::RootRequestMode::Automatic,
        ) {
            crate::domain::RootResolution::Bound(binding) => {
                Some(discovery::resolve_state_placement(&binding))
            }
            crate::domain::RootResolution::Unbound { .. } => None,
        }
    });
    let project_state_dir = state_placement
        .as_ref()
        .and_then(|placement| placement.directory())
        .cloned();
    let mut server = protocol::SymForgeServer::new_daemon_proxy_with_state_placement(
        session.clone(),
        state_placement,
    );
    // Reconnect lifecycle fence: the heartbeat must beat the CURRENT session
    // (read from the server's shared slot each tick), not a stale clone of the
    // original — otherwise the old session is kept alive while the NEW session
    // is never heartbeated and eventually reaped. The descriptor context lets
    // the proxy republish this adapter's descriptor with the new session id
    // after a reconnect.
    if let Some(state_dir) = control_state_dir.as_ref() {
        server.set_descriptor_state_dir(state_dir.clone());
    }
    let heartbeat_slot = server.daemon_client_slot();
    *current_session = heartbeat_slot.clone();
    let heartbeat_task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            let Some(slot) = heartbeat_slot.as_ref() else {
                continue;
            };
            let current = slot.read().await.clone();
            let _ = current.heartbeat().await;
        }
    });

    // Feature 013 US1 (T021): the DEFAULT operator stdio is daemon-backed, and
    // the `symforge` compact tool — the ONLY tool that records STEL economics
    // ledger events (via `finalize_symforge_with_ledger`) — executes on THIS
    // proxy server, NOT on the daemon worker. The daemon worker's
    // `execute_tool_call` (daemon.rs) dispatches only the primitive tools +
    // `status`; it has no `symforge` arm. The proxy fetches served data FROM the
    // daemon (each primitive proxies via `proxy_tool_call`), but the economics
    // capture + durable write-through stays on the proxy. So durable accumulation
    // in the daemon-default deployment requires attaching the durable store
    // HERE, on the proxy — mirroring the local-stdio attach (T020) and serve.rs.
    // The proxy and its durable ledger share one already-resolved typed project
    // state owner. A dir/open failure degrades to `Disabled` inside `open`
    // (logged, in-memory, FR-003). This deliberately does not touch the
    // privileged daemon worker.
    //
    // Observability (D2-ROOT): `status` IS proxied to the daemon worker, which
    // owns the index but has an empty ledger + no durable store — but the proxy
    // OWNS the ledger + this store, so `status_stel_tool` overlays ALL of the
    // proxy's OWN ledger/store-derived lines (`ledger_events`, `last_ledger_*`,
    // `durable_ledger`, the `calibration` section) onto the proxied body
    // (`overlay_proxy_status_lines`). The operator therefore sees this proxy's
    // real accumulation + calibration verdict, not the worker's blind
    // `0`/`none`/`unavailable`/`deferred`. If the proxy ALSO has no store /
    // empty ledger, the lines stay truthfully `0`/`none`/`unavailable`/`deferred`.
    if let Some(state_dir) = project_state_dir.as_ref() {
        let store = crate::stel::ledger_store::StelLedgerStore::open(
            state_dir,
            format!("stdio-daemon-{}", std::process::id()),
        );
        server = server.with_stel_ledger_store(Arc::new(store));
    }

    tracing::info!(
        project_id = %session.project_id(),
        session_id = %session.session_id(),
        "starting daemon-backed MCP server on stdio transport"
    );
    // Feature 032 (F3): stdio serves exactly one client per process, so this
    // server instance IS the session — the one lane the repeat tracker may
    // attribute a run to. Declared here, at the transport, so a lane that does
    // not say so stays inert instead of sharing a count across clients.
    let served = serve_stdio(server.with_stdio_transport_lane(), serve).await;

    heartbeat_task.abort();
    // Task 8: remove ONLY this adapter's descriptor; sibling adapters on the
    // same root keep theirs.
    if let Some(state_dir) = control_state_dir.as_ref() {
        sidecar::port_file::cleanup_own_descriptor(state_dir);
    }
    served?;
    tracing::info!("daemon-backed MCP server shut down cleanly");
    Ok(())
}

/// Build the local cold-start index into its `Loading` placeholder in the
/// background. However the load ends, a panic included, the placeholder is
/// settled by the daemon lane's rule and leaves `Loading`.
fn spawn_local_cold_load(
    index: live_index::SharedIndex,
    root: std::path::PathBuf,
    placement: crate::domain::StatePlacement,
) -> tokio::task::JoinHandle<()> {
    index.arm_deferred_cold_knowledge();
    tokio::task::spawn_blocking(move || {
        tracing::info!("cold-start indexing in background");
        let result =
            daemon::load_catching_panic(|| index.reload_for_state_placement(&root, &placement));
        if daemon::settle_background_cold_load(&index, &root, result) {
            tracing::info!("background cold-start indexing complete");
        }
    })
}

async fn run_local_mcp_server_async(
    should_auto_index: bool,
    resolved_root: Option<std::path::PathBuf>,
    serve: StdioServe,
) -> anyhow::Result<()> {
    let (index, project_name, watcher_root, state_placement) = if let Some(root) = resolved_root {
        tracing::info!(root = %root.display(), "auto-indexing from project root");

        let binding = match discovery::resolve_root_candidate(
            &root,
            crate::domain::RootCandidateSource::LaunchCwd,
            crate::domain::RootRequestMode::Automatic,
        ) {
            crate::domain::RootResolution::Bound(binding) => binding,
            resolution => anyhow::bail!(
                "resolved local project root no longer satisfies the canonical source guard: {resolution:?}"
            ),
        };
        let state_placement = discovery::resolve_state_placement(&binding);

        // V11 bootstrap (C4b): the local stdio project admits through the
        // process registry before its index is built; a refusal fails the
        // startup honestly.
        let admission = live_index::index_lifecycle::activation::admit_project(
            live_index::index_lifecycle::process_runtime::SurfaceKind::Stdio,
            &binding.canonical_root,
            &binding.root_id.0,
            binding.access_mode,
            &state_placement,
        )
        .map_err(|refusal| {
            anyhow::anyhow!(
                "project admission refused for '{}': {refusal:?}",
                binding.root_id.0
            )
        })?;
        let source_authority =
            live_index::index_lifecycle::activation::project_source_authority(&root);
        let admitted_physical_root = admission
            .binding()
            .map_err(|refusal| anyhow::anyhow!("project admission retired: {refusal:?}"))?
            .physical_root();
        if source_authority.admission_binding().physical_root() != admitted_physical_root {
            anyhow::bail!("admitted local source changed before snapshot restore");
        }

        // Try loading from persisted snapshot first (fast path: no re-parsing).
        let index = if let Some(snapshot) =
            persist::load_snapshot_bound(&root, &state_placement, &source_authority)
                .map_err(|refusal| anyhow::anyhow!("admitted snapshot load refused: {refusal:?}"))?
        {
            let file_count = snapshot.files.len();
            // Extract mtime map before consuming snapshot
            let snapshot_mtimes: std::collections::HashMap<String, u64> = snapshot
                .files
                .iter()
                .map(|(k, v)| (k.clone(), v.mtime_secs))
                .collect();

            let (live, code_signals) = persist::snapshot_to_live_index_with_code_signals_bound(
                snapshot,
                &root,
                &source_authority,
            )
            .map_err(|refusal| anyhow::anyhow!("admitted snapshot source refused: {refusal:?}"))?;
            tracing::info!(
                files = file_count,
                load_source = ?live.load_source(),
                snapshot_verify_state = ?live.snapshot_verify_state(),
                "loaded serialized index from .symforge/index.bin"
            );
            let shared: live_index::SharedIndex =
                live_index::SharedIndexHandle::shared_restored_for_state_placement_with_code_signals(
                    live,
                    &root,
                    &state_placement,
                    code_signals,
                );

            // Spawn background verification to reconcile against current disk state.
            let bg_index = shared.clone();
            let bg_root = root.clone();
            // V11 callbacks census (C3b): carry the observer incarnation
            // current at spawn; a later watcher registration makes it stale
            // and the lane refuses its observations.
            let bg_authority = source_authority.clone();
            tokio::spawn(async move {
                persist::background_verify_cancellable_bound(
                    bg_index,
                    bg_root,
                    snapshot_mtimes,
                    bg_authority,
                    || false,
                )
                .await;
            });

            shared
        } else {
            // No snapshot — start with empty index and re-index in background
            // so the MCP server can respond to initialize/tools/list immediately.
            let shared = live_index::LiveIndex::empty();
            shared.mark_bootstrap_loading();
            spawn_local_cold_load(shared.clone(), root.clone(), state_placement.clone());
            shared
        };

        let published = index.published_state();
        match startup_index_log_view(&published) {
            Some(StartupIndexLogView::Ready {
                file_count,
                symbol_count,
                parsed_count,
                partial_parse_count,
                failed_count,
                duration_ms,
            }) => {
                tracing::info!(
                    files = file_count,
                    symbols = symbol_count,
                    parsed = parsed_count,
                    partial = partial_parse_count,
                    failed = failed_count,
                    duration_ms,
                    "LiveIndex ready"
                );
            }
            Some(StartupIndexLogView::Degraded { summary }) => {
                tracing::error!(%summary, "circuit breaker tripped — index degraded");
            }
            None => {}
        }

        let name = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project")
            .to_string();

        (index, name, Some(root), Some(state_placement))
    } else {
        tracing::info!("{}", local_empty_reason(should_auto_index));
        let live = live_index::LiveIndex::empty();
        live.set_local_empty_reason(Some(local_empty_reason(should_auto_index).to_string()));
        (live, "project".to_string(), None, None)
    };

    // Spawn file watcher after initial load (only when auto-index is enabled).
    let watcher_info = Arc::new(Mutex::new(watcher::WatcherInfo::default()));

    if let Some(ref root) = watcher_root {
        let watcher_index = Arc::clone(&index);
        let watcher_root_clone = root.clone();
        let watcher_info_clone = Arc::clone(&watcher_info);
        tokio::spawn(async move {
            watcher::run_watcher(watcher_root_clone, watcher_index, watcher_info_clone).await;
        });
        tracing::info!("file watcher started");
    }

    // Kick off background git temporal analysis (non-blocking).
    if let Some(ref root) = watcher_root {
        let expected_gen = index.current_project_generation();
        live_index::git_temporal::spawn_git_temporal_computation(
            Arc::clone(&index),
            root.clone(),
            expected_gen,
        );
    }

    // Spawn HTTP sidecar after watcher, before MCP serve.
    // The sidecar shares the same Arc<LiveIndex> so mutations are immediately visible.
    let bind_host =
        std::env::var("SYMFORGE_SIDECAR_BIND").unwrap_or_else(|_| "127.0.0.1".to_string());
    let control_state_dir = crate::paths::process_control_state_placement()
        .directory()
        .cloned();
    let sidecar_handle = sidecar::spawn_sidecar(
        Arc::clone(&index),
        &bind_host,
        watcher_root.clone(),
        control_state_dir,
    )
    .await?;
    tracing::info!(port = sidecar_handle.port, "HTTP sidecar started");

    // Share the sidecar's TokenStats Arc with the MCP server so the health tool
    // can display token savings without an HTTP round-trip. Clone the Arc so
    // `sidecar_handle` remains intact for `shutdown_and_join` below.
    let token_stats = Some(Arc::clone(&sidecar_handle.token_stats));

    // Create MCP server and serve on stdio transport.
    let mut server = protocol::SymForgeServer::new_with_state_placement(
        Arc::clone(&index),
        project_name,
        watcher_info,
        watcher_root.clone(),
        state_placement.clone(),
        token_stats,
    );
    let periodic_checkpoint = if watcher_root.is_some() {
        persist::checkpoint_interval_from_env().map(|interval| {
            tracing::info!(
                interval_secs = interval.as_secs(),
                env = persist::CHECKPOINT_INTERVAL_ENV,
                "periodic checkpointing enabled"
            );
            spawn_periodic_checkpoint(server.clone(), interval)
        })
    } else {
        None
    };

    // Feature 013 US1 (T020): attach the durable STEL economics ledger on the
    // LOCAL stdio path so predicted-vs-actual events accumulate ACROSS restarts
    // (FR-001/SC-003), not just in serve mode. Mirrors `serve::build_serve_runtime`:
    // open through the resolved typed project state owner. A dir/open failure
    // degrades to `Disabled` inside `open` (logged, in-memory, FR-003),
    // so stdio never fails to start over a ledger problem. The `symforge` compact
    // tool's `finalize_symforge_with_ledger` write-through then persists each
    // economics row to this store, bringing stdio to parity with serve
    // (Principle VII) for the durable backing.
    if let Some(state_dir) = state_placement
        .as_ref()
        .and_then(|placement| placement.directory())
    {
        let store = crate::stel::ledger_store::StelLedgerStore::open(
            state_dir,
            format!("stdio-{}", std::process::id()),
        );
        server = server.with_stel_ledger_store(Arc::new(store));
    }

    tracing::info!("starting MCP server on stdio transport");
    // Feature 032 (F3): see the daemon-backed path above — stdio is the one
    // transport whose process/client/session identity is observable, so it is
    // the one that declares itself to the repeat tracker.
    serve_stdio(server.with_stdio_transport_lane(), serve).await?;

    tracing::info!("MCP server shut down cleanly");

    if let Some(handle) = periodic_checkpoint {
        handle.abort();
    }

    // Serialize index to disk on clean shutdown.
    // Only serialize when auto-index is enabled (i.e., we have a real project root).
    // A stale connector would replace the newer version's snapshot with an old one.
    if let (Some(root), Some(placement), false) = (
        watcher_root.as_ref(),
        state_placement.as_ref(),
        protocol::stale_connector::is_stale(),
    ) {
        match persist::serialize_shared_index(&index, root, placement) {
            Ok(()) => tracing::info!("index serialized to .symforge/index.bin"),
            Err(e) => tracing::warn!("failed to serialize index on shutdown: {e}"),
        }
    }

    // Shutdown the sidecar now that the MCP server has exited.
    sidecar_handle.shutdown_and_join().await;
    tracing::info!("sidecar shutdown complete");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        StartupIndexLogView, StartupPlan, local_empty_reason, spawn_local_cold_load,
        startup_index_log_view, startup_plan,
    };
    use crate::live_index::persist::checkpoint_interval_from_value;
    use crate::live_index::{
        IndexLoadSource, PublishedIndexState, PublishedIndexStatus, SnapshotVerifyState,
    };
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    fn published_state(status: PublishedIndexStatus) -> PublishedIndexState {
        PublishedIndexState {
            generation: 7,
            status,
            degraded_summary: None,
            file_count: 12,
            parsed_count: 10,
            partial_parse_count: 1,
            unexpected_partial_parse_count: 1,
            expected_vendor_partial_parse_count: 0,
            expected_generated_partial_parse_count: 0,
            expected_test_fixture_partial_parse_count: 0,
            expected_template_dsl_partial_parse_count: 0,
            expected_framework_partial_parse_count: 0,
            expected_language_partial_parse_count: 0,
            failed_count: 1,
            partial_parse_files: vec!["src/partial.rs".to_string()],
            unexpected_partial_parse_files: vec!["src/partial.rs".to_string()],
            expected_vendor_partial_parse_files: vec![],
            expected_generated_partial_parse_files: vec![],
            expected_test_fixture_partial_parse_files: vec![],
            expected_template_dsl_partial_parse_files: vec![],
            expected_framework_partial_parse_files: vec![],
            expected_language_partial_parse_files: vec![],
            failed_files: vec![("src/failed.rs".to_string(), "syntax error".to_string())],
            symbol_count: 34,
            loaded_at_system: SystemTime::now(),
            load_duration: Duration::from_millis(42),
            load_source: IndexLoadSource::FreshLoad,
            snapshot_verify_state: SnapshotVerifyState::NotNeeded,
            is_empty: false,
            tier_counts: (0, 0, 0),
            local_empty_reason: None,
            untracked_indexed: 0,
            indexed_root: None,
        }
    }

    #[test]
    fn test_startup_index_log_view_uses_published_ready_counts() {
        let published = published_state(PublishedIndexStatus::Ready);

        assert_eq!(
            startup_index_log_view(&published),
            Some(StartupIndexLogView::Ready {
                file_count: 12,
                symbol_count: 34,
                parsed_count: 10,
                partial_parse_count: 1,
                failed_count: 1,
                duration_ms: 42,
            })
        );
    }

    #[test]
    fn test_startup_index_log_view_uses_published_degraded_summary() {
        let mut published = published_state(PublishedIndexStatus::Degraded);
        published.degraded_summary = Some("circuit breaker tripped: 3/10 files failed".to_string());

        assert_eq!(
            startup_index_log_view(&published),
            Some(StartupIndexLogView::Degraded {
                summary: "circuit breaker tripped: 3/10 files failed".to_string(),
            })
        );
    }

    #[test]
    fn test_startup_plan_prefers_daemon_when_root_exists() {
        let root = PathBuf::from("repo");
        assert_eq!(
            startup_plan(true, Some(root.clone()), true),
            StartupPlan::Daemon { root }
        );
    }

    #[test]
    fn test_startup_plan_falls_back_to_local_auto_index_when_daemon_unavailable() {
        let root = PathBuf::from("repo");
        assert_eq!(
            startup_plan(true, Some(root.clone()), false),
            StartupPlan::LocalAutoIndex { root }
        );
    }

    #[test]
    fn test_startup_plan_reports_disabled_auto_index_reason() {
        assert_eq!(
            startup_plan(false, None, false),
            StartupPlan::LocalEmpty {
                reason: local_empty_reason(false).to_string(),
            }
        );
    }

    #[test]
    fn test_startup_plan_reports_missing_root_reason() {
        assert_eq!(
            startup_plan(true, None, false),
            StartupPlan::LocalEmpty {
                reason: local_empty_reason(true).to_string(),
            }
        );
    }

    #[test]
    fn test_checkpoint_interval_is_opt_in_and_bounded() {
        assert_eq!(checkpoint_interval_from_value(None), None);
        assert_eq!(checkpoint_interval_from_value(Some("0")), None);
        assert_eq!(checkpoint_interval_from_value(Some("false")), None);
        assert_eq!(
            checkpoint_interval_from_value(Some("15")),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            checkpoint_interval_from_value(Some("120")),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            checkpoint_interval_from_value(Some("999999")),
            Some(Duration::from_secs(3600))
        );
    }

    #[tokio::test]
    async fn periodic_checkpoint_refusal_updates_standalone_persistence_health() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let source = format!("pub fn probe_{}() {{}}\n", std::process::id());
        std::fs::write(root.join("lib.rs"), source).unwrap();
        let placement = super::persist::project_local_state_placement(&root).unwrap();
        let index =
            crate::live_index::LiveIndex::load_for_state_placement(&root, &placement).unwrap();
        let state = placement.directory().unwrap().as_path().to_path_buf();
        std::fs::create_dir_all(state.join("index.bin")).unwrap();
        assert!(!state.join(".gitignore").exists());
        let server = crate::protocol::SymForgeServer::new_with_state_placement(
            index,
            "fixture".to_string(),
            super::Arc::new(super::Mutex::new(crate::watcher::WatcherInfo::default())),
            Some(root),
            Some(placement),
            None,
        );
        assert!(
            server
                .health_compact()
                .await
                .contains("persistence=healthy")
        );
        let task = super::spawn_periodic_checkpoint(server.clone(), Duration::from_millis(20));
        let observed = tokio::time::timeout(Duration::from_secs(2), async {
            while *server.persistence_health.read() == crate::domain::CapabilityStatus::Available {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        task.abort();
        let _ = task.await;
        assert!(
            state.join(".gitignore").is_file(),
            "the timer must attempt a checkpoint"
        );
        assert!(
            observed.is_ok(),
            "the refusal must update persistence health"
        );
        assert!(
            server
                .health_compact()
                .await
                .contains("persistence=disabled(persistent_state_unavailable)")
        );
    }

    #[tokio::test]
    async fn code_execute_starts_while_periodic_snapshot_write_is_blocked() {
        use crate::protocol::code_mode_tools::CodeExecuteInput;
        use rmcp::handler::server::wrapper::Parameters;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        std::fs::write(root.join("lib.rs"), "pub fn probe() {}\n").unwrap();
        let placement = super::persist::project_local_state_placement(&root).unwrap();
        let index =
            crate::live_index::LiveIndex::load_for_state_placement(&root, &placement).unwrap();
        let state = placement.directory().unwrap().as_path();
        std::fs::create_dir_all(state).unwrap();
        let active = std::fs::canonicalize(state).unwrap().join("index.bin");
        let server = crate::protocol::SymForgeServer::new_with_state_placement(
            index,
            "fixture".to_string(),
            super::Arc::new(super::Mutex::new(crate::watcher::WatcherInfo::default())),
            Some(root.clone()),
            Some(placement.clone()),
            None,
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        super::persist::before_snapshot_write_for_test(active.clone(), move || {
            started_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        let checkpoint = tokio::spawn({
            let server = server.clone();
            async move { super::run_periodic_checkpoint(&server, Duration::ZERO).await }
        });
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("periodic snapshot reached the controlled write")
            .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            server.code_execute_tool(Parameters(CodeExecuteInput {
                code: "1 + 1".to_string(),
                project: None,
                timeout_ms: Some(2_000),
            })),
        )
        .await;

        super::persist::reset_snapshot_state(&root, &placement).unwrap();
        release_tx.send(()).unwrap();
        checkpoint.await.unwrap();
        let result = result
            .expect("code_execute must start while periodic persistence is blocked")
            .unwrap();
        assert!(
            serde_json::to_string(&result)
                .unwrap()
                .contains("\"text\":\"2\""),
            "code_execute must return the evaluated value: {result:?}"
        );
        assert!(
            !active.exists(),
            "captured persistence must not undo the reset"
        );
    }

    #[test]
    fn periodic_checkpoint_skips_busy_activation_with_one_blocking_thread() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let project = tempfile::TempDir::new().unwrap();
                let root = dunce::canonicalize(project.path()).unwrap();
                let placement = super::persist::project_local_state_placement(&root).unwrap();
                let server = crate::protocol::SymForgeServer::new_with_state_placement(
                    crate::live_index::LiveIndex::empty(),
                    "fixture".to_string(),
                    super::Arc::new(super::Mutex::new(crate::watcher::WatcherInfo::default())),
                    Some(root),
                    Some(placement),
                    None,
                );
                let activation = server.code_mode_activation_lane.lock().await;
                let (_, unrelated) = tokio::join!(
                    biased;
                    super::run_periodic_checkpoint(&server, Duration::ZERO),
                    async {
                        let unrelated = tokio::time::timeout(
                            Duration::from_secs(1),
                            tokio::task::spawn_blocking(|| ()),
                        ).await;
                        drop(activation);
                        unrelated
                    },
                );
                unrelated
                    .expect("a busy periodic checkpoint must leave the blocking slot available")
                    .unwrap();
            });
    }

    /// A local cold start that fails settles its placeholder with the reason
    /// instead of logging and leaving it `Loading` for the process lifetime.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_local_cold_start_does_not_stay_loading() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let missing = tmp.path().join("removed-before-the-load");
        let index = crate::live_index::LiveIndex::empty();
        index.mark_bootstrap_loading();
        assert_eq!(
            index.published_state().status,
            PublishedIndexStatus::Loading
        );

        spawn_local_cold_load(
            index.clone(),
            missing,
            crate::domain::StatePlacement::MemoryOnly {
                failures: Vec::new(),
            },
        )
        .await
        .expect("the load task finished");

        let published = index.published_state();
        assert_eq!(published.status, PublishedIndexStatus::Empty);
        assert!(
            published
                .local_empty_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("background index load failed")),
            "{:?}",
            published.local_empty_reason
        );
    }
}

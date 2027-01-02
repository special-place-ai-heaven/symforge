//! #1175: a stdio connector is stale when a daemon newer than itself STARTED
//! AFTER it: SymForge was upgraded under a running session. It answers every
//! further tool call with a refusal, before anything runs, and ends once the
//! last open call is answered, so the harness starts the new version. An older
//! SymForge started while a newer daemon already ran is there on purpose (a
//! pinned version, a rollback, a development build) and keeps serving.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;
use tokio::time::Instant;

type RecordedDaemon = (u16, Option<u32>);

/// How long calls wait for a newly recorded daemon to say what it is. The
/// question itself continues behind them.
const FIRST_ANSWER_WAIT: Duration = Duration::from_secs(2);
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(5);

/// One recorded daemon, asked once however many calls arrive.
#[derive(Clone)]
struct Inquiry {
    daemon: RecordedDaemon,
    wait_until: Instant,
    /// The version that took over. Closed without one when none did.
    newer: watch::Receiver<Option<String>>,
}

struct Connector {
    started_at_unix_secs: u64,
    inquiry: Mutex<Option<Inquiry>>,
    open_calls: AtomicUsize,
    newer: OnceLock<String>,
    leave: tokio::sync::Notify,
}

impl Connector {
    fn starting_now() -> Self {
        Self {
            started_at_unix_secs: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            inquiry: Mutex::default(),
            open_calls: AtomicUsize::default(),
            newer: OnceLock::new(),
            leave: tokio::sync::Notify::new(),
        }
    }

    fn inquire(&'static self, daemon: RecordedDaemon) -> Inquiry {
        let mut current = self
            .inquiry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(inquiry) = current.as_ref().filter(|i| i.daemon == daemon) {
            return inquiry.clone();
        }
        let (answer, newer) = watch::channel(None);
        let started = self.started_at_unix_secs;
        tokio::spawn(async move {
            if let Some(version) = version_that_took_over(daemon, started).await {
                let _ = answer.send(Some(version));
            }
        });
        let inquiry = Inquiry {
            daemon,
            wait_until: Instant::now() + FIRST_ANSWER_WAIT,
            newer,
        };
        *current = Some(inquiry.clone());
        inquiry
    }
}

/// Asks until the daemon answers or is no longer the recorded one.
async fn version_that_took_over(daemon: RecordedDaemon, connector_started: u64) -> Option<String> {
    loop {
        if let Some(health) = crate::daemon::daemon_health(daemon.0).await {
            return took_over(
                &health.daemon_version,
                health.started_at_unix_secs,
                connector_started,
            )
            .then_some(health.daemon_version);
        }
        tokio::time::sleep(ASK_AGAIN_AFTER).await;
        if crate::daemon::recorded_daemon() != Some(daemon) {
            return None;
        }
    }
}

fn took_over(daemon_version: &str, daemon_started: Option<u64>, connector_started: u64) -> bool {
    daemon_started.is_some_and(|started| started > connector_started)
        && crate::cli::version::is_newer_version(daemon_version, env!("CARGO_PKG_VERSION"))
}

static CONNECTOR: OnceLock<Connector> = OnceLock::new();

/// Whether a daemon newer than a server of `version`, started at `started`,
/// started after it. Nothing is latched; `asked` spares a daemon already judged.
pub(crate) async fn took_over_since(
    asked: &mut Option<(u16, Option<u32>)>,
    started: u64,
    version: &str,
) -> bool {
    let Some(daemon) = crate::daemon::recorded_daemon() else {
        return false;
    };
    if *asked == Some(daemon) {
        return false;
    }
    let health = crate::daemon::daemon_health(daemon.0);
    let Ok(Some(health)) = tokio::time::timeout(FIRST_ANSWER_WAIT, health).await else {
        return false;
    };
    let newer = health.started_at_unix_secs.is_some_and(|at| at > started)
        && crate::cli::version::is_newer_version(&health.daemon_version, version);
    if !newer {
        *asked = Some(daemon);
    }
    newer
}

/// This process no longer serves its session: a server of `version` does.
pub(crate) fn superseded(version: &str) {
    if let Some(connector) = CONNECTOR.get() {
        let _ = connector.newer.set(version.to_owned());
    }
}

/// Called once by a stdio connector that uses the shared daemon. No other
/// process is ever stale.
pub(crate) fn watch() {
    CONNECTOR.get_or_init(Connector::starting_now);
}

pub(crate) fn is_watching() -> bool {
    CONNECTOR.get().is_some()
}

pub(crate) fn is_stale() -> bool {
    CONNECTOR.get().is_some_and(|c| c.newer.get().is_some())
}

/// The refusal for a call that has not run, or `None` while this connector is
/// current. `connected` is the daemon port of its session: while that daemon
/// is the recorded one, nothing newer took over.
pub(crate) async fn refusal(connected: Option<u16>) -> Option<String> {
    let connector = CONNECTOR.get()?;
    if connector.newer.get().is_none() {
        let daemon = crate::daemon::recorded_daemon()?;
        if connected == Some(daemon.0) {
            return None;
        }
        let mut inquiry = connector.inquire(daemon);
        let newer =
            tokio::time::timeout_at(inquiry.wait_until, inquiry.newer.wait_for(Option::is_some))
                .await
                .ok()?
                .ok()?
                .clone()?;
        tracing::warn!(newer = %newer, "this connector is older than the running daemon; stopping");
        let _ = connector.newer.set(newer);
    }
    let newer = connector.newer.get()?;
    Some(format!(
        "Error: symforge_upgraded: nothing was run. SymForge was upgraded to {newer}; this session \
         still had {} connected, which stops now. Reconnect the symforge MCP server (in Claude Code: \
         /mcp) or restart the session, then repeat the call.",
        env!("CARGO_PKG_VERSION")
    ))
}

/// Resolves when this stale connector has no open tool call left.
pub(crate) async fn leave() {
    match CONNECTOR.get() {
        Some(connector) => connector.leave.notified().await,
        None => std::future::pending().await,
    }
}

/// An open tool call. A stale connector waits for all of them before it ends.
pub(crate) struct OpenCall<'a>(Option<&'a Connector>);

impl OpenCall<'static> {
    pub(crate) fn begin() -> Self {
        Self::begin_on(CONNECTOR.get())
    }
}

impl<'a> OpenCall<'a> {
    fn begin_on(connector: Option<&'a Connector>) -> Self {
        if let Some(connector) = connector {
            connector.open_calls.fetch_add(1, Ordering::SeqCst);
        }
        Self(connector)
    }
}

impl Drop for OpenCall<'_> {
    fn drop(&mut self) {
        if let Some(connector) = self.0
            && connector.open_calls.fetch_sub(1, Ordering::SeqCst) == 1
            && connector.newer.get().is_some()
        {
            connector.leave.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_newer_daemon_started_after_this_connector_takes_over() {
        assert!(took_over("99.0.0", Some(101), 100));
        assert!(!took_over("99.0.0", Some(100), 100));
        assert!(!took_over("99.0.0", Some(99), 100));
        assert!(!took_over("99.0.0", None, 100));
        assert!(!took_over("0.0.1", Some(101), 100));
        assert!(!took_over(env!("CARGO_PKG_VERSION"), Some(101), 100));
    }

    #[tokio::test]
    async fn a_stale_connector_ends_only_after_its_last_open_call() {
        let connector = Connector::starting_now();
        let running = OpenCall::begin_on(Some(&connector));
        let refused = OpenCall::begin_on(Some(&connector));
        connector.newer.set("99.0.0".to_string()).unwrap();

        drop(refused);
        let wait = std::time::Duration::from_millis(20);
        assert!(
            tokio::time::timeout(wait, connector.leave.notified())
                .await
                .is_err(),
            "a call in flight must not be cut off"
        );

        drop(running);
        connector.leave.notified().await;
    }
}

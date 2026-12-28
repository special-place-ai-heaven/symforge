//! #1175: a stdio connector that finds a daemon newer than itself is stale. It
//! answers every further tool call with a refusal, before anything runs, and
//! ends once the last open call is answered, so the harness starts the new
//! version.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Connector {
    open_calls: AtomicUsize,
    newer: OnceLock<String>,
    leave: tokio::sync::Notify,
}

static CONNECTOR: OnceLock<Connector> = OnceLock::new();

/// Called once by a stdio connector that uses the shared daemon. No other
/// process is ever stale.
pub(crate) fn watch() {
    CONNECTOR.get_or_init(Connector::default);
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
        let newer = crate::daemon::newer_recorded_daemon_version(connected).await?;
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

    #[tokio::test]
    async fn a_stale_connector_ends_only_after_its_last_open_call() {
        let connector = Connector::default();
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

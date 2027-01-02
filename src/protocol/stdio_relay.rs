//! #1202: an in-process relay owns the real stdin and stdout of a daemon-backed
//! stdio session and feeds the rmcp service through an in-memory pipe, byte for
//! byte. Once SymForge was upgraded under the session (a newer daemon started, or
//! the installed binary was replaced by a newer one), the next tool call or
//! resource read starts the new binary, replays the handshake to it and relays
//! to it from then on; a later update replaces that child. When that cannot be
//! done, the request goes to the current server, which refuses it and ends.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use rmcp::transport::async_rw::DEFAULT_MAX_LINE_LENGTH;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep_until, timeout};

/// How long held requests wait for both directions to become idle.
const IDLE_WAIT: Duration = Duration::from_secs(30);
/// How long the new binary has to start and answer the handshake.
const HANDOVER_WAIT: Duration = Duration::from_secs(45);
/// How long a server the relay started connects and restores before it serves
/// anyway, answering that the project is loading. Within [`HANDOVER_WAIT`].
pub(crate) const RESTORE_WAIT: Duration = Duration::from_secs(20);
const VERSION_WAIT: Duration = Duration::from_secs(10);
/// How long a child has to end once its stdin is closed.
const CHILD_EXIT_WAIT: Duration = Duration::from_secs(5);
const PIPE_BYTES: usize = 64 * 1024;
const SERVER_ENDED: &str = r#""error":{"code":-32603,"message":"symforge_upgraded: the new SymForge ended before it answered. Reconnect the symforge MCP server (in Claude Code: /mcp) or restart the session."}"#;

type ClientRead = Box<dyn AsyncRead + Send + Unpin>;
type ClientWrite = Box<dyn AsyncWrite + Send + Unpin>;

/// The binary this process started from, and how its file looked then.
static EXECUTABLE: OnceLock<(PathBuf, Option<Stamp>)> = OnceLock::new();
static RELAY: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);

/// Called at startup: after an update renames the running binary, this path
/// holds the new one.
pub(crate) fn remember_executable() {
    if let Ok(path) = std::env::current_exe() {
        let stamp = stamp(&path);
        let _ = EXECUTABLE.set((path, stamp));
    }
    if !is_relayed() {
        crate::daemon::remove_dead_handover_files();
    }
}

/// Cheap metadata that changes when the file at a path is replaced. The
/// modification time alone does not: npm sets one fixed date on every file.
#[derive(Clone, PartialEq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    inode: u64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let metadata = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&metadata);
    #[cfg(not(unix))]
    let inode = 0;
    Some(Stamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        created: metadata.created().ok(),
        inode,
    })
}

/// What `<path> --version` reports.
async fn version_of(path: PathBuf) -> Option<String> {
    #[cfg(windows)]
    crate::process_util::stop_std_handle_inheritance();
    tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + VERSION_WAIT;
        let output = crate::path_shadow::version_output(&path, deadline)?;
        crate::path_shadow::parse_version(&String::from_utf8_lossy(&output))
    })
    .await
    .ok()?
}

/// Whether this session's projects are on file. A session without a daemon
/// keeps none, so no successor could serve what it serves.
fn can_be_handed_over() -> bool {
    crate::daemon::handover_file().is_some_and(|path| path.exists())
}

/// Whether a relay started this process. It does not relay itself, and its
/// relay decides when it ends.
pub(crate) fn is_relayed() -> bool {
    std::env::var_os(crate::daemon::HANDOVER_FILE_ENV).is_some()
}

/// What the rmcp service serves on: the relay's pipe for a connector that uses
/// the shared daemon, else stdin and stdout.
pub(crate) fn transport() -> (ClientRead, ClientWrite) {
    if !super::stale_connector::is_watching() || is_relayed() {
        return (Box::new(tokio::io::stdin()), Box::new(tokio::io::stdout()));
    }
    let (relayed, served) = tokio::io::duplex(PIPE_BYTES);
    let handover = crate::daemon::handover_file();
    let task = tokio::spawn(async move {
        relay(
            tokio::io::stdin(),
            tokio::io::stdout(),
            relayed,
            Upgrade::new(),
        )
        .await;
        if let Some(path) = handover {
            let _ = std::fs::remove_file(path);
        }
    });
    *RELAY.lock().unwrap_or_else(PoisonError::into_inner) = Some(task);
    let (read, write) = tokio::io::split(served);
    (Box::new(read), Box::new(write))
}

/// Resolves when the relay, if there is one, has nothing left to carry. `true`
/// when this process was one.
pub(crate) async fn finished() -> bool {
    let task = RELAY.lock().unwrap_or_else(PoisonError::into_inner).take();
    let Some(task) = task else {
        return false;
    };
    if let Err(error) = task.await {
        tracing::warn!("the stdio relay failed: {error}");
    }
    true
}

/// The server that takes the session over.
struct Successor {
    to: ClientWrite,
    from: ClientRead,
    child: Option<Child>,
}

/// Why requests are being held.
struct Stale {
    /// Keeps the old service from ending while it is held.
    hold: Box<dyn Send>,
    /// A newer daemon runs, so the current server refuses the call itself.
    refused: bool,
}

trait Host: Send {
    /// `Some` once a newer SymForge took over.
    fn stale(&mut self) -> impl Future<Output = Option<Stale>> + Send;
    fn successor(&mut self) -> impl Future<Output = Option<Successor>> + Send;
    /// Whether the successor last asked for has taken the session over.
    fn handed_over(&mut self, done: bool);
}

struct Upgrade {
    /// Version and start time of the child now serving; `None` while this
    /// process serves.
    child: Option<(String, u64)>,
    /// The recorded daemon already found not to be newer than that child.
    asked: Option<(u16, Option<u32>)>,
    /// The installed file as last judged.
    seen: Option<Stamp>,
    /// A successor was tried since the last answer to `handed_over`.
    tried: bool,
    /// Version, start time and file of the successor now starting.
    starting: Option<(String, u64, Option<Stamp>)>,
}

impl Upgrade {
    fn new() -> Self {
        Self {
            child: None,
            asked: None,
            seen: EXECUTABLE.get().and_then(|(_, stamp)| stamp.clone()),
            tried: false,
            starting: None,
        }
    }

    fn is_newer(&self, version: &str) -> bool {
        let current = self
            .child
            .as_ref()
            .map_or(env!("CARGO_PKG_VERSION"), |(version, _)| version);
        crate::cli::version::is_newer_version(version, current)
    }
}

impl Host for Upgrade {
    async fn stale(&mut self) -> Option<Stale> {
        let open = super::stale_connector::OpenCall::begin();
        let newer_daemon = match &self.child {
            Some((version, started)) => {
                super::stale_connector::took_over_since(&mut self.asked, *started, version).await
            }
            None => super::stale_connector::refusal(None).await.is_some(),
        };
        if !newer_daemon {
            let (path, _) = EXECUTABLE.get()?;
            let stamp = stamp(path)?;
            if self.seen.as_ref() == Some(&stamp) || !can_be_handed_over() {
                return None;
            }
            let version = version_of(path.clone()).await?;
            if !self.is_newer(&version) {
                self.seen = Some(stamp);
                return None;
            }
        }
        Some(Stale {
            hold: Box::new(open),
            refused: newer_daemon,
        })
    }

    async fn successor(&mut self) -> Option<Successor> {
        self.tried = true;
        if !can_be_handed_over() {
            return None;
        }
        let path = EXECUTABLE.get()?.0.clone();
        let file = stamp(&path);
        let version = version_of(path.clone()).await?;
        if !self.is_newer(&version) {
            return None;
        }
        let started = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut command = Command::from(crate::process_util::hidden_command(&path));
        command
            .args(std::env::args_os().skip(1))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .env(
                crate::daemon::HANDOVER_FILE_ENV,
                crate::daemon::handover_file()?,
            )
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .inspect_err(|error| tracing::warn!("could not start the new SymForge: {error}"))
            .ok()?;
        self.starting = Some((version, started, file));
        Some(Successor {
            to: Box::new(child.stdin.take()?),
            from: Box::new(child.stdout.take()?),
            child: Some(child),
        })
    }

    fn handed_over(&mut self, done: bool) {
        let starting = self.starting.take();
        let tried = std::mem::take(&mut self.tried);
        if !done {
            // A call that ran too long only puts the switch off. A successor
            // that failed is not tried again until the file changes once more.
            if tried {
                self.seen = EXECUTABLE.get().and_then(|(path, _)| stamp(path));
            }
        } else if let Some((version, started, file)) = starting {
            if self.child.is_none() {
                // The old service must not write over what the successor writes.
                super::stale_connector::superseded(&version);
            }
            self.child = Some((version, started));
            self.asked = None;
            self.seen = file;
        }
    }
}

/// Newline framing that gives back every byte it is given. `true` marks a whole
/// line; a line over the cap comes in unparsed pieces.
struct Lines {
    partial: Vec<u8>,
    oversized: bool,
    cap: usize,
}

impl Lines {
    fn new(cap: usize) -> Self {
        Self {
            partial: Vec::new(),
            oversized: false,
            cap,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Vec<(bool, Vec<u8>)> {
        let mut out = Vec::new();
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            let ends = part.ends_with(b"\n");
            if self.oversized {
                out.push((false, part.to_vec()));
                self.oversized = !ends;
                continue;
            }
            self.partial.extend_from_slice(part);
            if self.partial.len() > self.cap {
                out.push((false, std::mem::take(&mut self.partial)));
                self.oversized = !ends;
            } else if ends {
                out.push((true, std::mem::take(&mut self.partial)));
            }
        }
        out
    }

    fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.partial)
    }
}

#[derive(Default, serde::Deserialize)]
struct Envelope {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
}

fn json_bytes(line: &[u8]) -> &[u8] {
    line.strip_prefix(b"\xEF\xBB\xBF")
        .unwrap_or(line)
        .trim_ascii()
}

fn envelope(line: &[u8]) -> Envelope {
    let json = json_bytes(line);
    if !json.starts_with(b"{") {
        return Envelope::default();
    }
    serde_json::from_slice(json).unwrap_or_default()
}

fn value(line: &[u8]) -> Value {
    serde_json::from_slice(json_bytes(line)).unwrap_or_default()
}

/// The request id a `notifications/cancelled` line names.
fn cancelled(message: &Envelope, line: &[u8]) -> Option<String> {
    if message.method.as_deref() != Some("notifications/cancelled") {
        return None;
    }
    Some(value(line).get("params")?.get("requestId")?.to_string())
}

#[derive(Clone)]
struct Handshake {
    id: Value,
    line: Vec<u8>,
    result: Value,
    initialized: Option<Vec<u8>>,
}

#[derive(Default)]
struct Tracker {
    /// Requests the old service still owes the client an answer to.
    client_open: HashSet<String>,
    /// Requests the client still owes the old service an answer to.
    server_open: HashSet<String>,
    handshake: Option<Handshake>,
    /// The last request forwarded: the one a rejection without an id is about.
    latest: Option<String>,
    holding: bool,
    hold: Option<Box<dyn Send>>,
}

impl Tracker {
    fn client_line(&mut self, line: &[u8]) {
        let message = envelope(line);
        if let Some(target) = cancelled(&message, line) {
            self.client_open.remove(&target);
            self.release_if_answered();
        }
        match (message.id, message.method.as_deref()) {
            (Some(id), Some(method)) => {
                self.client_open.insert(id.to_string());
                self.latest = Some(id.to_string());
                if method == "initialize" {
                    self.handshake = Some(Handshake {
                        id,
                        line: line.to_vec(),
                        result: Value::Null,
                        initialized: None,
                    });
                }
            }
            (Some(id), None) => {
                self.server_open.remove(&id.to_string());
            }
            (None, Some("notifications/initialized")) => {
                if let Some(handshake) = &mut self.handshake {
                    handshake.initialized = Some(line.to_vec());
                }
            }
            _ => {}
        }
    }

    fn server_line(&mut self, line: &[u8]) {
        let message = envelope(line);
        if let Some(target) = cancelled(&message, line) {
            self.server_open.remove(&target);
        }
        match (message.id, message.method) {
            (Some(id), Some(_)) => {
                self.server_open.insert(id.to_string());
            }
            (Some(id), None) => {
                self.client_open.remove(&id.to_string());
                if let Some(handshake) = &mut self.handshake
                    && handshake.id == id
                    && handshake.result.is_null()
                {
                    handshake.result = value(line)["result"].take();
                }
            }
            (None, None) if value(line).get("error").is_some() => {
                if let Some(id) = self.latest.take() {
                    self.client_open.remove(&id);
                }
            }
            _ => {}
        }
    }

    /// An answer over the cap is never parsed; its id stands near its start.
    fn oversized_answer(&mut self, start: &[u8]) {
        let head = &start[..start.len().min(128)];
        if let Some(at) = head.windows(5).position(|window| window == b"\"id\":")
            && let Some(Ok(id)) = serde_json::Deserializer::from_slice(&start[at + 5..])
                .into_iter::<Value>()
                .next()
        {
            self.client_open.remove(&id.to_string());
        }
    }

    fn idle(&self) -> bool {
        self.client_open.is_empty() && self.server_open.is_empty()
    }

    /// After a failed hand-over the old service may end once it answered.
    fn release_if_answered(&mut self) {
        if !self.holding && self.client_open.is_empty() {
            self.hold = None;
        }
    }
}

#[derive(Default)]
struct Shared {
    tracker: Mutex<Tracker>,
    changed: tokio::sync::Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Tracker> {
        self.tracker.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

async fn relay<R, W, H>(mut client_in: R, mut client_out: W, backend: DuplexStream, mut host: H)
where
    R: AsyncRead + Send + Unpin,
    W: AsyncWrite + Send + Unpin,
    H: Host,
{
    let shared = Shared::default();
    let mut lines = Lines::new(DEFAULT_MAX_LINE_LENGTH);
    let (from, to) = tokio::io::split(backend);
    let mut backend = Successor {
        to: Box::new(to),
        from: Box::new(from),
        child: None,
    };
    // Whether `backend` is a successor rather than this process's own service.
    let mut switched = false;
    let mut early: Vec<u8> = Vec::new();
    let mut held: Vec<(bool, Vec<u8>)> = Vec::new();
    loop {
        let Successor { to, from, child } = backend;
        // Tracked before anything reads from the successor, so that one which
        // dies at once still leaves these requests answered.
        for (whole, bytes) in &held {
            if *whole {
                shared.lock().client_line(bytes);
            }
        }
        let next = {
            let from = std::io::Cursor::new(std::mem::take(&mut early)).chain(from);
            let down = down(from, &mut client_out, &shared, switched);
            let mut up = Box::pin(up(
                &mut client_in,
                to,
                &mut lines,
                std::mem::take(&mut held),
                &mut host,
                &shared,
                switched,
            ));
            tokio::pin!(down);
            let mut down_done = false;
            let next = loop {
                tokio::select! {
                    next = &mut up => break next,
                    _ = &mut down, if !down_done => {
                        down_done = true;
                        if !shared.lock().holding {
                            break None;
                        }
                    }
                    _ = tokio::signal::ctrl_c(), if switched => break None,
                }
            };
            // Closes a child's stdin, also when Ctrl+C ended the loop.
            drop(up);
            if !down_done {
                if next.is_some() || switched {
                    let _ = timeout(CHILD_EXIT_WAIT, &mut down).await;
                } else {
                    down.await;
                }
            }
            next
        };
        if let Some(mut child) = child
            && timeout(Duration::from_secs(1), child.wait()).await.is_err()
        {
            let _ = child.kill().await;
        }
        let Some(next) = next else {
            return;
        };
        (backend, early, held) = next;
        switched = true;
        shared.lock().holding = false;
    }
}

/// Server to client. With `answer_open`, a server that ends gets its open
/// requests answered with an error.
async fn down<F, W>(mut from: F, client: &mut W, shared: &Shared, answer_open: bool)
where
    F: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = Lines::new(DEFAULT_MAX_LINE_LENGTH);
    let mut buffer = vec![0; PIPE_BYTES];
    loop {
        let read = from.read(&mut buffer).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        for (whole, bytes) in lines.push(&buffer[..read]) {
            if whole {
                shared.lock().server_line(&bytes);
            } else if bytes.len() > DEFAULT_MAX_LINE_LENGTH {
                // Only the first piece of a line is longer than the cap.
                shared.lock().oversized_answer(&bytes);
            }
            if client.write_all(&bytes).await.is_err() || client.flush().await.is_err() {
                return;
            }
            shared.lock().release_if_answered();
            shared.changed.notify_one();
        }
    }
    let mut rest = lines.finish();
    if answer_open {
        let mut tracker = shared.lock();
        tracker.server_open.clear();
        if !rest.is_empty() && !tracker.client_open.is_empty() {
            rest.push(b'\n');
        }
        for id in tracker.client_open.drain() {
            rest.extend_from_slice(
                format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},{SERVER_ENDED}}}\n").as_bytes(),
            );
        }
    }
    let _ = client.write_all(&rest).await;
    let _ = client.flush().await;
    shared.changed.notify_one();
}

async fn send<T>(server: &mut T, bytes: &[u8]) -> bool
where
    T: AsyncWrite + Unpin,
{
    server.write_all(bytes).await.is_ok() && server.flush().await.is_ok()
}

async fn forward<T>(server: &mut T, whole: bool, bytes: &[u8], shared: &Shared) -> bool
where
    T: AsyncWrite + Unpin,
{
    if whole {
        shared.lock().client_line(bytes);
    }
    send(server, bytes).await
}

type HandOver = (Successor, Vec<u8>, Vec<(bool, Vec<u8>)>);

/// Client to server, starting with `pending`. Returns the successor, what it
/// already said and what it has still to be told; `None` when the session stays
/// with this server. Dropping `server` on return closes a child's stdin.
async fn up<R, H>(
    client: &mut R,
    mut server: ClientWrite,
    lines: &mut Lines,
    pending: Vec<(bool, Vec<u8>)>,
    host: &mut H,
    shared: &Shared,
    switched: bool,
) -> Option<HandOver>
where
    R: AsyncRead + Unpin,
    H: Host,
{
    let mut buffer = vec![0; PIPE_BYTES];
    let mut held: Vec<(bool, Vec<u8>)> = Vec::new();
    // `Some` while requests are held.
    let mut deadline: Option<Instant> = None;
    let mut may_switch = true;
    let mut refused = false;
    for (_, bytes) in pending {
        if !send(&mut server, &bytes).await {
            break;
        }
    }
    loop {
        if let Some(until) = deadline {
            let idle = shared.lock().idle();
            if idle || Instant::now() >= until {
                if idle && let Some((successor, early)) = hand_over(host, shared).await {
                    host.handed_over(true);
                    let _ = server.shutdown().await;
                    shared.lock().hold = None;
                    return Some((successor, early, held));
                }
                tracing::warn!("could not hand this session over to the new SymForge");
                host.handed_over(false);
                deadline = None;
                // A server that does not refuse goes on serving.
                may_switch = !refused;
                for (whole, bytes) in held.drain(..) {
                    if !forward(&mut server, whole, &bytes, shared).await {
                        return None;
                    }
                }
                let mut tracker = shared.lock();
                tracker.holding = false;
                tracker.release_if_answered();
            }
        }
        // A child that could not be replaced ends once it has answered.
        let retiring = switched && !may_switch;
        if retiring && shared.lock().client_open.is_empty() {
            let _ = server.shutdown().await;
            return None;
        }
        tokio::select! {
            read = client.read(&mut buffer) => {
                let read = read.unwrap_or(0);
                if read == 0 {
                    break;
                }
                for (whole, bytes) in lines.push(&buffer[..read]) {
                    let message = if whole { envelope(&bytes) } else { Envelope::default() };
                    if deadline.is_some() {
                        if let Some(target) = cancelled(&message, &bytes) {
                            let before = held.len();
                            held.retain(|(whole, line)| {
                                !*whole
                                    || envelope(line).id.map(|id| id.to_string()).as_ref()
                                        != Some(&target)
                            });
                            if held.len() != before {
                                continue;
                            }
                        } else if message.method.is_some() || message.id.is_none() {
                            held.push((whole, bytes));
                            continue;
                        }
                    } else if may_switch
                        && message.id.is_some()
                        && matches!(message.method.as_deref(), Some("tools/call" | "resources/read"))
                        && let Some(stale) = host.stale().await
                    {
                        let mut tracker = shared.lock();
                        tracker.holding = true;
                        tracker.hold = Some(stale.hold);
                        refused = stale.refused;
                        deadline = Some(Instant::now() + IDLE_WAIT);
                        held.push((whole, bytes));
                        continue;
                    }
                    if !forward(&mut server, whole, &bytes, shared).await {
                        return None;
                    }
                }
            }
            _ = shared.changed.notified(), if deadline.is_some() || retiring => {}
            _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {}
        }
    }
    held.push((false, lines.finish()));
    for (whole, bytes) in held {
        if !forward(&mut server, whole, &bytes, shared).await {
            break;
        }
    }
    let _ = server.shutdown().await;
    let mut tracker = shared.lock();
    tracker.holding = false;
    tracker.release_if_answered();
    None
}

async fn hand_over<H: Host>(host: &mut H, shared: &Shared) -> Option<(Successor, Vec<u8>)> {
    let handshake = shared.lock().handshake.clone();
    timeout(HANDOVER_WAIT, async {
        let mut successor = host.successor().await?;
        let early = match handshake {
            Some(handshake) if !handshake.result.is_null() => {
                replay(&mut successor, handshake).await?
            }
            _ => Vec::new(),
        };
        Some((successor, early))
    })
    .await
    .ok()?
}

/// Repeats the client's handshake, keeping the second initialize response from
/// it. Returns what the successor said after that response.
async fn replay(successor: &mut Successor, handshake: Handshake) -> Option<Vec<u8>> {
    successor.to.write_all(&handshake.line).await.ok()?;
    successor.to.flush().await.ok()?;
    let mut lines = Lines::new(DEFAULT_MAX_LINE_LENGTH);
    let mut buffer = vec![0; PIPE_BYTES];
    loop {
        let read = successor.from.read(&mut buffer).await.ok()?;
        if read == 0 {
            return None;
        }
        let mut chunks = lines.push(&buffer[..read]).into_iter();
        while let Some((_, line)) = chunks.next() {
            let message = envelope(&line);
            if message.method.is_some() || message.id.as_ref() != Some(&handshake.id) {
                continue;
            }
            let result = &value(&line)["result"];
            if result["protocolVersion"] != handshake.result["protocolVersion"]
                || !covers(&result["capabilities"], &handshake.result["capabilities"])
            {
                return None;
            }
            if let Some(initialized) = &handshake.initialized {
                successor.to.write_all(initialized).await.ok()?;
                successor.to.flush().await.ok()?;
            }
            let mut early: Vec<u8> = chunks.flat_map(|chunk| chunk.1).collect();
            early.extend(lines.finish());
            return Some(early);
        }
    }
}

/// Every capability the client was promised is still there.
fn covers(new: &Value, promised: &Value) -> bool {
    match promised {
        Value::Object(promised) => promised
            .iter()
            .all(|(name, promised)| new.get(name).is_some_and(|new| covers(new, promised))),
        Value::Bool(true) => *new == Value::Bool(true),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    struct Fake {
        stale: Arc<AtomicBool>,
        successors: VecDeque<Successor>,
        /// Cloned into every hold, so its count tells whether one is kept.
        hold: Arc<()>,
    }

    impl Host for Fake {
        async fn stale(&mut self) -> Option<Stale> {
            self.stale.load(Ordering::SeqCst).then(|| Stale {
                hold: Box::new(Arc::clone(&self.hold)),
                refused: true,
            })
        }

        async fn successor(&mut self) -> Option<Successor> {
            self.successors.pop_front()
        }

        fn handed_over(&mut self, _done: bool) {}
    }

    struct Ends {
        client: DuplexStream,
        old: DuplexStream,
        new: DuplexStream,
        newer: DuplexStream,
        stale: Arc<AtomicBool>,
        hold: Arc<()>,
    }

    fn successor() -> (Successor, DuplexStream) {
        let (near, far) = tokio::io::duplex(PIPE_BYTES);
        let (from, to) = tokio::io::split(near);
        let successor = Successor {
            to: Box::new(to),
            from: Box::new(from),
            child: None,
        };
        (successor, far)
    }

    fn start() -> Ends {
        let (client, client_far) = tokio::io::duplex(PIPE_BYTES);
        let (relayed, old) = tokio::io::duplex(PIPE_BYTES);
        let (first, new) = successor();
        let (second, newer) = successor();
        let stale = Arc::new(AtomicBool::new(false));
        let hold = Arc::new(());
        let host = Fake {
            hold: Arc::clone(&hold),
            stale: Arc::clone(&stale),
            successors: VecDeque::from([first, second]),
        };
        let (client_in, client_out) = tokio::io::split(client_far);
        tokio::spawn(relay(client_in, client_out, relayed, host));
        Ends {
            client,
            old,
            new,
            newer,
            stale,
            hold,
        }
    }

    async fn send(to: &mut DuplexStream, bytes: &[u8]) {
        to.write_all(bytes).await.unwrap();
    }

    async fn expect(from: &mut DuplexStream, bytes: &[u8]) {
        let mut read = vec![0; bytes.len()];
        timeout(Duration::from_secs(5), from.read_exact(&mut read))
            .await
            .expect("nothing arrived")
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&read),
            String::from_utf8_lossy(bytes)
        );
        assert_eq!(read, bytes);
    }

    async fn expect_end(from: &mut DuplexStream) {
        let read = timeout(Duration::from_secs(5), from.read(&mut [0; 1]))
            .await
            .expect("still open")
            .unwrap();
        assert_eq!(read, 0);
    }

    const CALL_1: &[u8] = b"{\"id\":1,\"method\":\"tools/call\"}\n";
    const CALL_2: &[u8] = b"{\"id\":2,\"method\":\"tools/call\"}\n";
    const CALL_3: &[u8] = b"{\"id\":3,\"method\":\"tools/call\"}\n";
    const ANSWER_1: &[u8] = b"{\"id\":1,\"result\":{}}\n";

    fn whole(bytes: &[u8]) -> (bool, Vec<u8>) {
        (true, bytes.to_vec())
    }

    #[test]
    fn a_line_split_across_reads_comes_out_once() {
        let mut lines = Lines::new(100);
        assert!(lines.push(b"{\"id\"").is_empty());
        assert!(lines.push(b":1}").is_empty());
        assert_eq!(lines.push(b"\n"), [whole(b"{\"id\":1}\n")]);
    }

    #[test]
    fn several_messages_in_one_read_come_out_separately() {
        let mut lines = Lines::new(100);
        assert_eq!(lines.push(b"a\nb\nc"), [whole(b"a\n"), whole(b"b\n")]);
        assert_eq!(lines.finish(), b"c");
    }

    #[test]
    fn a_line_over_the_cap_passes_in_unparsed_pieces() {
        let mut lines = Lines::new(4);
        assert_eq!(lines.push(b"abc\n"), [whole(b"abc\n")]);
        assert_eq!(lines.push(b"defgh"), [(false, b"defgh".to_vec())]);
        assert_eq!(lines.push(b"ij"), [(false, b"ij".to_vec())]);
        assert_eq!(
            lines.push(b"k\nl\n"),
            [(false, b"k\n".to_vec()), whole(b"l\n")]
        );
    }

    #[test]
    fn crlf_stays_and_still_parses() {
        let line = b"{\"id\":1,\"method\":\"ping\"}\r\n";
        assert_eq!(Lines::new(100).push(line), [whole(line)]);
        assert_eq!(envelope(line).method.as_deref(), Some("ping"));
    }

    #[tokio::test]
    async fn bytes_pass_unchanged_both_ways_also_when_not_utf8() {
        let mut ends = start();
        let bytes = b"\xff\xfe\r\nnot json\n{\"id\":9,\"method\":\"ping\"}\r\n";
        for part in bytes.chunks(3) {
            send(&mut ends.client, part).await;
        }
        expect(&mut ends.old, bytes).await;
        send(&mut ends.old, bytes).await;
        expect(&mut ends.client, bytes).await;
    }

    #[tokio::test]
    async fn a_request_in_flight_is_answered_before_the_hand_over() {
        let initialize = b"{\"id\":0,\"method\":\"initialize\"}\n";
        let initialized = b"{\"method\":\"notifications/initialized\"}\n";
        let result =
            b"{\"id\":0,\"result\":{\"protocolVersion\":\"v\",\"capabilities\":{\"tools\":{}}}}\n";
        let mut ends = start();
        send(&mut ends.client, initialize).await;
        expect(&mut ends.old, initialize).await;
        send(&mut ends.old, result).await;
        expect(&mut ends.client, result).await;
        send(&mut ends.client, initialized).await;
        send(&mut ends.client, CALL_1).await;
        expect(&mut ends.old, initialized).await;
        expect(&mut ends.old, CALL_1).await;

        ends.stale.store(true, Ordering::SeqCst);
        send(&mut ends.client, CALL_2).await;
        send(&mut ends.old, ANSWER_1).await;
        expect(&mut ends.client, ANSWER_1).await;

        expect(&mut ends.new, initialize).await;
        send(&mut ends.new, result).await;
        expect(&mut ends.new, initialized).await;
        expect_end(&mut ends.old).await;
        drop(ends.old);
        expect(&mut ends.new, CALL_2).await;
        let answer = b"{\"id\":2,\"result\":{}}\n";
        send(&mut ends.new, answer).await;
        // Had the second initialize response passed, it would arrive first.
        expect(&mut ends.client, answer).await;
    }

    #[tokio::test]
    async fn a_cancellation_passes_while_requests_are_held() {
        let cancel_1 = b"{\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n";
        let cancel_3 = b"{\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":3}}\n";
        let mut ends = start();
        send(&mut ends.client, CALL_1).await;
        expect(&mut ends.old, CALL_1).await;

        ends.stale.store(true, Ordering::SeqCst);
        send(&mut ends.client, CALL_2).await;
        send(&mut ends.client, CALL_3).await;
        send(&mut ends.client, cancel_3).await;
        send(&mut ends.client, cancel_1).await;

        expect(&mut ends.old, cancel_1).await;
        expect_end(&mut ends.old).await;
        drop(ends.old);
        expect(&mut ends.new, CALL_2).await;
        drop(ends.client);
        expect_end(&mut ends.new).await;
    }

    #[tokio::test]
    async fn a_successor_missing_a_capability_leaves_the_call_with_the_old_service() {
        let initialize = b"{\"id\":0,\"method\":\"initialize\"}\n";
        let mut ends = start();
        send(&mut ends.client, initialize).await;
        expect(&mut ends.old, initialize).await;
        let result = b"{\"id\":0,\"result\":{\"capabilities\":{\"tools\":{}}}}\n";
        send(&mut ends.old, result).await;
        expect(&mut ends.client, result).await;

        ends.stale.store(true, Ordering::SeqCst);
        send(&mut ends.client, CALL_1).await;
        expect(&mut ends.new, initialize).await;
        send(
            &mut ends.new,
            b"{\"id\":0,\"result\":{\"capabilities\":{}}}\n",
        )
        .await;
        expect(&mut ends.old, CALL_1).await;
        expect_end(&mut ends.new).await;
    }

    #[tokio::test]
    async fn a_second_update_replaces_the_child() {
        let mut ends = start();
        ends.stale.store(true, Ordering::SeqCst);
        send(&mut ends.client, CALL_1).await;
        expect_end(&mut ends.old).await;
        drop(ends.old);
        expect(&mut ends.new, CALL_1).await;
        ends.stale.store(false, Ordering::SeqCst);
        send(&mut ends.new, ANSWER_1).await;
        expect(&mut ends.client, ANSWER_1).await;

        ends.stale.store(true, Ordering::SeqCst);
        send(&mut ends.client, CALL_2).await;
        expect_end(&mut ends.new).await;
        drop(ends.new);
        expect(&mut ends.newer, CALL_2).await;
    }

    #[tokio::test]
    async fn a_successor_that_dies_after_the_replay_leaves_an_error_answer() {
        let mut ends = start();
        ends.stale.store(true, Ordering::SeqCst);
        send(&mut ends.client, CALL_1).await;
        expect_end(&mut ends.old).await;
        drop(ends.old);
        expect(&mut ends.new, CALL_1).await;
        drop(ends.new);
        let error = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,{SERVER_ENDED}}}\n");
        expect(&mut ends.client, error.as_bytes()).await;
    }

    #[tokio::test]
    async fn cancelling_the_last_open_call_releases_the_hold() {
        let initialize = b"{\"id\":0,\"method\":\"initialize\"}\n";
        let cancel_1 = b"{\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n";
        let mut ends = start();
        send(&mut ends.client, initialize).await;
        expect(&mut ends.old, initialize).await;
        let result = b"{\"id\":0,\"result\":{\"capabilities\":{\"tools\":{}}}}\n";
        send(&mut ends.old, result).await;
        expect(&mut ends.client, result).await;

        // A successor without the capability: the call stays with the old service.
        ends.stale.store(true, Ordering::SeqCst);
        send(&mut ends.client, CALL_1).await;
        expect(&mut ends.new, initialize).await;
        send(
            &mut ends.new,
            b"{\"id\":0,\"result\":{\"capabilities\":{}}}\n",
        )
        .await;
        expect(&mut ends.old, CALL_1).await;
        // The host, this test and the tracker.
        assert_eq!(Arc::strong_count(&ends.hold), 3);

        send(&mut ends.client, cancel_1).await;
        expect(&mut ends.old, cancel_1).await;
        assert_eq!(Arc::strong_count(&ends.hold), 2);
    }

    #[test]
    fn rejections_and_oversized_answers_leave_no_call_open() {
        let mut tracker = Tracker::default();
        tracker.client_line(CALL_1);
        tracker.server_line(b"{\"id\":null,\"error\":{}}\n");
        assert!(tracker.idle());
        tracker.client_line(CALL_2);
        tracker.oversized_answer(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"text\":\"");
        assert!(tracker.idle());
    }
}

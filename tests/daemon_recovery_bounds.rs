//! #1015: bounded daemon recovery must not block reads indefinitely or serve
//! the wrong project. A private daemon sits behind a disposable loopback relay
//! so recovery phases (session open, sibling restore, stale-session close) can
//! be delayed or dropped deterministically.
#![cfg(feature = "server")]

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use symforge::daemon::{
    DaemonHandle, DaemonSessionClient, connect_existing_session_at, spawn_daemon_at,
};
use symforge::domain::ControlStateDir;
use symforge::protocol::SymForgeServer;
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf,
    WriteHalf,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

// The recovery budget is expected to be well below the old ~16-19s block.
// Injected stalls are deliberately longer than the maximum acceptable wait so
// a baseline that waits for the stall fails the bound.
const STALL_DELAY: Duration = Duration::from_secs(12);
// Stated ceiling for a tool call that joins shared daemon recovery (recovery
// wait plus open/read work). Keyless `index_folder` joins an in-flight
// recovery by design, bounded at the 30 s write budget, rather than bypassing
// it; the default Windows open is ~4.2 s.
const MAX_RECOVERY_WAIT: Duration = Duration::from_secs(8);
// The forced variant holds shared recovery for this seam delay before the
// normal recovery work starts, so its ceiling includes the seam delay.
const FORCED_SLOW_RECOVERY_DELAY_MS: u64 = 3500;
const FORCED_SLOW_RECOVERY_DELAY: Duration = Duration::from_millis(FORCED_SLOW_RECOVERY_DELAY_MS);
const FORCED_SLOW_RECOVERY_MAX_WAIT: Duration =
    MAX_RECOVERY_WAIT.saturating_add(FORCED_SLOW_RECOVERY_DELAY);
const CONCURRENT_DELAY: Duration = Duration::from_millis(300);
const RACE_OPEN_DELAY: Duration = Duration::from_millis(1000);
const RACE_READ_DELAY: Duration = Duration::from_millis(400);

// ---------------------------------------------------------------------------
// Disposable HTTP relay
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum PathMatch {
    EndsWith(String),
    StartsWith(String),
}

#[derive(Clone, Copy, Debug)]
enum RuleAction {
    DropBeforeUpstream,
    DelayThenDrop(Duration),
    Delay(Duration),
}

#[derive(Clone, Debug)]
struct RelayRule {
    method: &'static str,
    path_match: PathMatch,
    action: RuleAction,
    remaining: usize,
}

#[derive(Clone, Debug)]
struct RelayEntry {
    method: String,
    path: String,
    upstream_status: Option<u16>,
}

struct RelayInner {
    rules: Vec<RelayRule>,
    log: Vec<RelayEntry>,
}

#[derive(Clone)]
struct Relay {
    port: u16,
    inner: Arc<Mutex<RelayInner>>,
    stop: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl Relay {
    async fn start(upstream_port: u16) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind relay listener");
        let port = listener.local_addr().expect("relay addr").port();
        let inner = Arc::new(Mutex::new(RelayInner {
            rules: Vec::new(),
            log: Vec::new(),
        }));
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let accept_inner = Arc::clone(&inner);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let state = Arc::clone(&accept_inner);
                                tokio::spawn(async move {
                                    handle_relay_connection(stream, upstream_port, state).await;
                                });
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });
        Self {
            port,
            inner,
            stop: Arc::new(Mutex::new(Some(stop_tx))),
            task: Arc::new(Mutex::new(Some(task))),
        }
    }

    fn add_rule(
        &self,
        method: &'static str,
        path_match: PathMatch,
        action: RuleAction,
        count: usize,
    ) {
        self.inner.lock().unwrap().rules.push(RelayRule {
            method,
            path_match,
            action,
            remaining: count,
        });
    }

    fn clear_rules(&self) {
        self.inner.lock().unwrap().rules.clear();
    }

    fn entries(&self) -> Vec<RelayEntry> {
        self.inner.lock().unwrap().log.clone()
    }

    fn mark(&self) -> usize {
        self.inner.lock().unwrap().log.len()
    }

    fn entries_since(&self, mark: usize) -> Vec<RelayEntry> {
        self.inner.lock().unwrap().log[mark..].to_vec()
    }

    async fn shutdown(self) {
        if let Some(tx) = self.stop.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

fn take_rule(inner: &Arc<Mutex<RelayInner>>, method: &str, path: &str) -> Option<RuleAction> {
    let mut guard = inner.lock().unwrap();
    for rule in guard.rules.iter_mut() {
        if rule.remaining == 0 || rule.method != method {
            continue;
        }
        let matched = match &rule.path_match {
            PathMatch::EndsWith(suffix) => path.ends_with(suffix),
            PathMatch::StartsWith(prefix) => path.starts_with(prefix),
        };
        if matched {
            rule.remaining -= 1;
            return Some(rule.action);
        }
    }
    None
}

fn push_entry(inner: &Arc<Mutex<RelayInner>>, entry: RelayEntry) -> usize {
    let mut guard = inner.lock().unwrap();
    guard.log.push(entry);
    guard.log.len() - 1
}

fn update_entry(inner: &Arc<Mutex<RelayInner>>, idx: usize, update: impl FnOnce(&mut RelayEntry)) {
    let mut guard = inner.lock().unwrap();
    if let Some(entry) = guard.log.get_mut(idx) {
        update(entry);
    }
}

async fn read_http_request(
    stream: &mut TcpStream,
) -> Option<(String, String, Vec<(String, String)>, Vec<u8>)> {
    let mut buf = Vec::new();
    let header_end = loop {
        let mut chunk = [0u8; 8192];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 10 * 1024 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_string();
            let value = value.trim().to_string();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    while buf.len() < header_end + content_length {
        let mut chunk = [0u8; 8192];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    let body = if content_length > 0 {
        buf[header_end..(header_end + content_length).min(buf.len())].to_vec()
    } else {
        Vec::new()
    };
    Some((method, path, headers, body))
}

struct UpstreamReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn forward_upstream(
    client: &reqwest::Client,
    upstream_port: u16,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<UpstreamReply, String> {
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let url = format!("http://127.0.0.1:{upstream_port}{path}");
    let mut request = client.request(method, url);
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host" | "connection" | "content-length" | "transfer-encoding" | "accept-encoding"
        ) {
            continue;
        }
        request = request.header(name, value);
    }
    if !body.is_empty() {
        request = request.body(body.to_vec());
    }
    let response = request.send().await.map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                value.to_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let body = response.bytes().await.map_err(|e| e.to_string())?.to_vec();
    Ok(UpstreamReply {
        status,
        headers,
        body,
    })
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let mut out = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "content-length" | "transfer-encoding" | "connection"
        ) {
            continue;
        }
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let _ = stream.write_all(out.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

async fn handle_relay_connection(
    mut stream: TcpStream,
    upstream_port: u16,
    inner: Arc<Mutex<RelayInner>>,
) {
    let Some((method, path, headers, body)) = read_http_request(&mut stream).await else {
        return;
    };
    let action = take_rule(&inner, &method, &path);
    let idx = push_entry(
        &inner,
        RelayEntry {
            method: method.clone(),
            path: path.clone(),
            upstream_status: None,
        },
    );
    if matches!(action, Some(RuleAction::DropBeforeUpstream)) {
        drop(stream);
        return;
    }
    if let Some(RuleAction::DelayThenDrop(delay)) = action {
        tokio::time::sleep(delay).await;
        drop(stream);
        return;
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .expect("relay reqwest client");
    match forward_upstream(&client, upstream_port, &method, &path, &headers, &body).await {
        Ok(reply) => {
            let status = reply.status;
            update_entry(&inner, idx, |entry| {
                entry.upstream_status = Some(status);
            });
            if let Some(RuleAction::Delay(delay)) = action {
                tokio::time::sleep(delay).await;
            }
            write_http_response(&mut stream, status, &reply.headers, &reply.body).await;
        }
        Err(error) => {
            if let Some(RuleAction::Delay(delay)) = action {
                tokio::time::sleep(delay).await;
            }
            write_http_response(
                &mut stream,
                502,
                &[("Content-Type".to_string(), "text/plain".to_string())],
                error.as_bytes(),
            )
            .await;
        }
    }
}

// ---------------------------------------------------------------------------
// MCP client and daemon fixture
// ---------------------------------------------------------------------------

struct ToolReply {
    text: String,
    is_error: bool,
}

struct McpClient {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
    server: tokio::task::JoinHandle<()>,
    next_id: u64,
}

impl McpClient {
    async fn connect(server: SymForgeServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(128 * 1024);
        let server_task = tokio::spawn(async move {
            let service = rmcp::serve_server(server, server_io)
                .await
                .expect("serve MCP");
            let _ = service.waiting().await;
        });
        let (reader, writer) = tokio::io::split(client_io);
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            server: server_task,
            next_id: 1,
        };
        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "recovery-bounds-test", "version": "0.1.0"},
                }),
            )
            .await;
        assert!(init.get("result").is_some(), "initialize failed: {init}");
        let _ = client
            .write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        client
    }

    async fn write(&mut self, request: Value) -> std::io::Result<()> {
        self.writer
            .write_all(format!("{request}\n").as_bytes())
            .await?;
        self.writer.flush().await
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await
            .expect("write MCP request");
        let line = tokio::time::timeout(Duration::from_secs(40), self.lines.next_line())
            .await
            .expect("MCP response timeout")
            .expect("MCP response stream")
            .expect("MCP response line");
        let response: Value = serde_json::from_str(&line).expect("decode MCP response");
        assert_eq!(response["id"], id, "MCP response id mismatch: {response}");
        response
    }

    fn reply_from_result(result: &Value) -> ToolReply {
        let mut text = String::new();
        if let Some(blocks) = result.get("content").and_then(Value::as_array) {
            for block in blocks {
                if let Some(chunk) = block.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(chunk);
                }
            }
        }
        ToolReply {
            text,
            is_error: result
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }

    async fn call(&mut self, name: &str, arguments: Value) -> ToolReply {
        let response = self
            .request("tools/call", json!({"name": name, "arguments": arguments}))
            .await;
        let result = response
            .get("result")
            .unwrap_or_else(|| panic!("MCP tools/call {name} returned error: {response}"));
        Self::reply_from_result(result)
    }

    async fn call_two_concurrent(
        &mut self,
        first: (&str, Value),
        second: (&str, Value),
        gap: Duration,
    ) -> (ToolReply, ToolReply) {
        let (first, _, second, _) = self.call_two_concurrent_timed(first, second, gap).await;
        (first, second)
    }

    async fn call_two_concurrent_timed(
        &mut self,
        first: (&str, Value),
        second: (&str, Value),
        gap: Duration,
    ) -> (ToolReply, Duration, ToolReply, Duration) {
        let id1 = self.next_id;
        self.next_id += 1;
        let first_started = Instant::now();
        self.write(json!({
            "jsonrpc": "2.0",
            "id": id1,
            "method": "tools/call",
            "params": {"name": first.0, "arguments": first.1}
        }))
        .await
        .expect("write first concurrent MCP request");
        tokio::time::sleep(gap).await;
        let id2 = self.next_id;
        self.next_id += 1;
        let second_started = Instant::now();
        self.write(json!({
            "jsonrpc": "2.0",
            "id": id2,
            "method": "tools/call",
            "params": {"name": second.0, "arguments": second.1}
        }))
        .await
        .expect("write second concurrent MCP request");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        let mut r1 = None;
        let mut r2 = None;
        while r1.is_none() || r2.is_none() {
            let line = tokio::time::timeout_at(deadline, self.lines.next_line())
                .await
                .expect("concurrent MCP response timeout")
                .expect("concurrent MCP response stream")
                .expect("concurrent MCP response line");
            let response: Value =
                serde_json::from_str(&line).expect("decode concurrent MCP response");
            let id = response["id"].as_u64().expect("concurrent response id");
            let result = response
                .get("result")
                .unwrap_or_else(|| panic!("concurrent MCP call returned error: {response}"));
            let reply = Self::reply_from_result(result);
            if id == id1 {
                r1 = Some((reply, first_started.elapsed()));
            } else if id == id2 {
                r2 = Some((reply, second_started.elapsed()));
            }
        }
        let (r1, e1) = r1.unwrap();
        let (r2, e2) = r2.unwrap();
        (r1, e1, r2, e2)
    }

    async fn call_concurrent_timed(
        &mut self,
        calls: Vec<(&str, Value)>,
    ) -> Vec<(ToolReply, Duration)> {
        let mut ids = Vec::with_capacity(calls.len());
        let mut started = Vec::with_capacity(calls.len());
        for (name, arguments) in calls {
            let id = self.next_id;
            self.next_id += 1;
            ids.push(id);
            started.push(Instant::now());
            self.write(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }))
            .await
            .expect("write concurrent MCP request");
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        let mut replies: Vec<Option<(ToolReply, Duration)>> =
            (0..ids.len()).map(|_| None).collect();
        let mut remaining = ids.len();
        while remaining > 0 {
            let line = tokio::time::timeout_at(deadline, self.lines.next_line())
                .await
                .expect("concurrent MCP response timeout")
                .expect("concurrent MCP response stream")
                .expect("concurrent MCP response line");
            let response: Value =
                serde_json::from_str(&line).expect("decode concurrent MCP response");
            let id = response["id"].as_u64().expect("concurrent response id");
            let result = response
                .get("result")
                .unwrap_or_else(|| panic!("concurrent MCP call returned error: {response}"));
            let reply = Self::reply_from_result(result);
            if let Some(index) = ids.iter().position(|candidate| *candidate == id) {
                replies[index] = Some((reply, started[index].elapsed()));
                remaining -= 1;
            }
        }
        replies
            .into_iter()
            .map(|reply| reply.expect("all concurrent replies collected"))
            .collect()
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        drop(self.writer);
        drop(self.lines);
        let _ = self.server.await;
    }
}

struct Harness {
    _root: TempDir,
    daemon_home: TempDir,
    daemon: Option<DaemonHandle>,
    relay: Relay,
    session: DaemonSessionClient,
    mcp: McpClient,
    a_dir: PathBuf,
    b_dir: PathBuf,
    b_id: String,
}

impl Harness {
    async fn start(activate_b: bool) -> Self {
        Self::start_mode(activate_b, true).await
    }

    async fn start_direct(activate_b: bool) -> Self {
        Self::start_mode(activate_b, false).await
    }

    async fn start_mode(activate_b: bool, use_relay: bool) -> Self {
        let root = TempDir::new().expect("fixture root");
        let a_dir = root.path().join("home_a");
        let b_dir = root.path().join("b_sibling");
        write_fixture(
            &a_dir,
            "src/home.rs",
            "pub fn home_target() -> i32 {\n    1\n}\n\npub fn home_caller() -> i32 {\n    home_target()\n}\n",
        );
        write_fixture(
            &b_dir,
            "src/lib.rs",
            "pub fn sibling_target(x: i32) -> i32 {\n    x + 1\n}\n\npub fn sibling_caller() -> i32 {\n    sibling_target(41)\n}\n",
        );
        let daemon_home = TempDir::new().expect("daemon home");
        let control_state = ControlStateDir::new(daemon_home.path().to_path_buf());
        let daemon = spawn_daemon_at("127.0.0.1", &control_state)
            .await
            .expect("spawn private daemon");
        let relay = Relay::start(daemon.port).await;
        let session_port = if use_relay { relay.port } else { daemon.port };
        set_recorded_port(daemon_home.path(), session_port);
        let session = connect_existing_session_at(
            &a_dir,
            "recovery-bounds-test",
            Some(std::process::id()),
            &control_state,
        )
        .await
        .expect("connect session")
        .expect("session available");
        assert_eq!(session.port(), Some(session_port));
        let server = SymForgeServer::new_daemon_proxy(session.clone()).with_stdio_transport_lane();
        let mut mcp = McpClient::connect(server).await;
        let open_reply = mcp
            .call(
                "index_folder",
                if activate_b {
                    json!({"path": b_dir.display().to_string()})
                } else {
                    json!({"path": b_dir.display().to_string(), "add": true})
                },
            )
            .await;
        assert!(
            !open_reply.is_error && open_reply.text.contains("Indexed"),
            "open sibling B failed: is_error={} text={}",
            open_reply.is_error,
            open_reply.text
        );
        let b_id = daemon
            .state
            .list_projects()
            .into_iter()
            .find(|project| project.project_name == "b_sibling")
            .unwrap_or_else(|| panic!("sibling B project missing from daemon inventory"))
            .project_id;
        Self {
            _root: root,
            daemon_home,
            daemon: Some(daemon),
            relay,
            session,
            mcp,
            a_dir,
            b_dir,
            b_id,
        }
    }

    async fn read_direct(&mut self, project: Option<String>) -> ToolReply {
        let mut args = json!({"name": "sibling_target"});
        if let Some(project) = project {
            args["project"] = json!(project);
        }
        self.mcp.call("find_references", args).await
    }

    async fn read_code(&mut self, project: Option<String>) -> ToolReply {
        let mut args = json!({"code": "find_references(name='sibling_target')"});
        if let Some(project) = project {
            args["project"] = json!(project);
        }
        self.mcp.call("code_execute", args).await
    }

    fn stop_daemon(&mut self) {
        if let Some(daemon) = self.daemon.take() {
            let _ = daemon.shutdown_tx.send(());
        }
    }

    async fn finish(mut self) {
        self.mcp.close().await;
        let _ = self.session.close().await;
        if let Some(daemon) = self.daemon.take() {
            let _ = daemon.shutdown_tx.send(());
        }
        self.relay.shutdown().await;
        let _ = (&self.daemon_home, &self.a_dir, &self.b_dir);
    }
}

fn write_fixture(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture parent");
    }
    std::fs::write(path, text).expect("write fixture file");
}

fn set_recorded_port(daemon_home: &Path, port: u16) {
    let dir = daemon_home.join("daemon");
    let mut found = false;
    for entry in std::fs::read_dir(&dir).expect("read daemon state dir") {
        let entry = entry.expect("state entry");
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".port") {
            std::fs::write(entry.path(), port.to_string()).expect("rewrite daemon port file");
            found = true;
        }
    }
    assert!(found, "daemon port file under {} not found", dir.display());
}

async fn wait_for_port_closed(port: u16) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "port {port} did not close within 5s"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn assert_b_references(reply: &ToolReply, label: &str) {
    let text = reply.text.to_ascii_lowercase();
    assert!(
        text.contains("sibling_target") && text.contains("src/lib.rs"),
        "{label}: expected sibling B references, got is_error={} text={}",
        reply.is_error,
        reply.text
    );
    assert!(
        !text.contains("home_target") && !text.contains("src/home.rs"),
        "{label}: response substituted HOME for sibling B: {}",
        reply.text
    );
}

fn is_recovery_timeout_or_refusal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "daemon_recovery_timeout",
        "daemon_recovery_failed",
        "daemon_transport",
        "project_routing",
        "daemon is unreachable",
        "index_folder refused",
        "did not run",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn bounded_retryable_problem(
    reply: &ToolReply,
    b_id: &str,
    elapsed: Duration,
    limit: Duration,
) -> Option<String> {
    let text = &reply.text;
    let lower = text.to_ascii_lowercase();
    let mut problems = Vec::new();
    if elapsed > limit {
        problems.push(format!(
            "read waited {}ms (limit {}ms)",
            elapsed.as_millis(),
            limit.as_millis()
        ));
    }
    let names_project = lower.contains(&b_id.to_ascii_lowercase()) || lower.contains("b_sibling");
    if !names_project {
        problems.push(format!("does not name affected project {b_id}/b_sibling"));
    }
    let did_not_run = [
        "did not run",
        "was not run",
        "not run",
        "did not execute",
        "not executed",
        "not started",
        "didn't run",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if !did_not_run {
        problems.push("does not say the read did not run".to_string());
    }
    let retryable = [
        "retry",
        "try again",
        "pending",
        "recover",
        "after the daemon",
        "once the daemon",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if !retryable {
        problems.push("does not give a retryable recovery hint".to_string());
    }
    if lower.contains("src/lib.rs") || lower.contains("sibling_target") {
        problems.push("reported references despite saying recovery was bounded".to_string());
    }
    if lower.contains("home_target") || lower.contains("src/home.rs") {
        problems.push("response substituted HOME for sibling B".to_string());
    }
    if problems.is_empty() {
        None
    } else {
        Some(format!(
            "{}; is_error={} text={}",
            problems.join("; "),
            reply.is_error,
            text
        ))
    }
}

fn count_requests(entries: &[RelayEntry], method: &str, suffix: &str) -> usize {
    entries
        .iter()
        .filter(|entry| entry.method == method && entry.path.ends_with(suffix))
        .count()
}

fn count_session_closes(entries: &[RelayEntry]) -> usize {
    entries
        .iter()
        .filter(|entry| entry.method == "DELETE" && entry.path.starts_with("/v1/sessions/"))
        .count()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dead_daemon_endpoint_with_sibling_returns_bounded_retryable_result() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let _autospawn = stel_surface_env::EnvVarGuard::set("SYMFORGE_DAEMON_AUTOSPAWN", "off");

    for code_mode in [false, true] {
        let mut harness = Harness::start(code_mode).await;
        let warm = if code_mode {
            harness.read_code(None).await
        } else {
            harness.read_direct(Some(harness.b_id.clone())).await
        };
        assert_b_references(&warm, "dead-endpoint warm read");

        let daemon_port = harness.daemon.as_ref().expect("daemon running").port;
        harness.stop_daemon();
        wait_for_port_closed(daemon_port).await;

        let started = Instant::now();
        let reply = if code_mode {
            harness.read_code(None).await
        } else {
            harness.read_direct(Some(harness.b_id.clone())).await
        };
        let elapsed = started.elapsed();
        let b_id = harness.b_id.clone();
        harness.finish().await;
        if let Some(problem) = bounded_retryable_problem(&reply, &b_id, elapsed, MAX_RECOVERY_WAIT)
        {
            panic!(
                "dead endpoint {} path: {problem}",
                if code_mode { "Code Mode" } else { "direct" }
            );
        }
    }
}

async fn run_stall_case(code_mode: bool, stall: &'static str) -> Result<(), String> {
    let mut harness = Harness::start(code_mode).await;
    let warm = if code_mode {
        harness.read_code(None).await
    } else {
        harness.read_direct(Some(harness.b_id.clone())).await
    };
    assert_b_references(&warm, &format!("{stall}/{code_mode} warm read"));

    let trigger_path = if code_mode {
        "/code-query"
    } else {
        "/tools/find_references"
    };
    harness.relay.add_rule(
        "POST",
        PathMatch::EndsWith(trigger_path.to_string()),
        RuleAction::DropBeforeUpstream,
        1,
    );
    match stall {
        "session_open" => harness.relay.add_rule(
            "POST",
            PathMatch::EndsWith("/v1/sessions/open".to_string()),
            RuleAction::Delay(STALL_DELAY),
            1,
        ),
        "stale_close" => harness.relay.add_rule(
            "DELETE",
            PathMatch::StartsWith("/v1/sessions/".to_string()),
            RuleAction::Delay(STALL_DELAY),
            1,
        ),
        other => panic!("unknown stall kind {other}"),
    }

    let started = Instant::now();
    let reply = if code_mode {
        harness.read_code(None).await
    } else {
        harness.read_direct(Some(harness.b_id.clone())).await
    };
    let elapsed = started.elapsed();
    let b_id = harness.b_id.clone();
    let entries = harness.relay.entries();

    if let Some(problem) = bounded_retryable_problem(&reply, &b_id, elapsed, MAX_RECOVERY_WAIT) {
        let _ = harness.finish().await;
        return Err(format!(
            "{stall} ({}): {problem}; relay paths={:?}",
            if code_mode { "code" } else { "direct" },
            entries
                .iter()
                .map(|entry| format!("{} {}", entry.method, entry.path))
                .collect::<Vec<_>>()
        ));
    }

    // After the one-shot stall is cleared, the same read must recover with B's
    // references and still never substitute HOME.
    harness.relay.clear_rules();
    let later = if code_mode {
        harness.read_code(None).await
    } else {
        harness.read_direct(Some(harness.b_id.clone())).await
    };
    assert_b_references(&later, &format!("{stall}/{code_mode} later read"));
    harness.finish().await;
    Ok(())
}

#[tokio::test]
async fn slow_recovery_phases_return_bounded_retryable_results_and_later_read_recovers() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    let mut failures = Vec::new();
    // The session open also restores the previous projects.
    for stall in ["session_open", "stale_close"] {
        for code_mode in [false, true] {
            if let Err(error) = run_stall_case(code_mode, stall).await {
                failures.push(error);
            }
        }
    }
    assert!(
        failures.is_empty(),
        "bounded recovery stall failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[tokio::test]
async fn concurrent_callers_share_one_recovery_and_both_answer_truthfully() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    for code_mode in [false, true] {
        let mut harness = Harness::start(false).await;
        let warm = if code_mode {
            harness.read_code(Some(harness.b_id.clone())).await
        } else {
            harness.read_direct(Some(harness.b_id.clone())).await
        };
        assert_b_references(&warm, "concurrent warm read");

        let trigger_path = if code_mode {
            "/code-query"
        } else {
            "/tools/find_references"
        };
        harness.relay.add_rule(
            "POST",
            PathMatch::EndsWith(trigger_path.to_string()),
            RuleAction::DropBeforeUpstream,
            1,
        );
        harness.relay.add_rule(
            "POST",
            PathMatch::EndsWith("/v1/sessions/open".to_string()),
            RuleAction::Delay(CONCURRENT_DELAY),
            1,
        );
        let mark = harness.relay.mark();
        let b_id = harness.b_id.clone();
        let first = if code_mode {
            (
                "code_execute",
                json!({"project": b_id, "code": "find_references(name='sibling_target')"}),
            )
        } else {
            (
                "find_references",
                json!({"name": "sibling_target", "project": b_id}),
            )
        };
        let second = first.clone();
        let (reply1, reply2) = harness
            .mcp
            .call_two_concurrent(first, second, Duration::from_millis(150))
            .await;
        let entries = harness.relay.entries_since(mark);
        harness.finish().await;

        assert_b_references(&reply1, "concurrent first caller");
        assert_b_references(&reply2, "concurrent second caller");
        let session_opens = count_requests(&entries, "POST", "/v1/sessions/open");
        let restores = count_requests(&entries, "POST", "/tools/index_folder");
        assert_eq!(
            session_opens, 1,
            "concurrent callers must share one recovery session open; entries={entries:?}"
        );
        assert_eq!(
            restores, 0,
            "recovery must not index the sibling again; entries={entries:?}"
        );
        let _ = count_session_closes(&entries);
    }
}

#[tokio::test]
async fn keyed_index_folder_first_has_no_lock_inversion_and_completes_within_bound() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    let mut harness = Harness::start(false).await;
    let warm = harness.read_direct(Some(harness.b_id.clone())).await;
    assert_b_references(&warm, "race warm read");

    let c_dir = harness._root.path().join("c_third");
    write_fixture(
        &c_dir,
        "src/lib.rs",
        "pub fn third_target(x: i32) -> i32 {\n    x + 3\n}\n",
    );

    // The open request is delayed and then dropped, so it holds the
    // activation lane for one second without finishing. The sibling read
    // arrives 0.4 s later, is dropped immediately, and starts shared recovery.
    // Recovery needs the activation lane while index_folder still holds it.
    harness.relay.add_rule(
        "POST",
        PathMatch::EndsWith("/tools/index_folder".to_string()),
        RuleAction::DelayThenDrop(RACE_OPEN_DELAY),
        1,
    );
    harness.relay.add_rule(
        "POST",
        PathMatch::EndsWith("/tools/find_references".to_string()),
        RuleAction::DropBeforeUpstream,
        1,
    );
    let mark = harness.relay.mark();
    let b_id = harness.b_id.clone();
    let open_args = json!({
        "path": c_dir.display().to_string(),
        "add": true,
        "idempotency_key": "race-keyed-open-first"
    });
    let (open, open_elapsed, read, read_elapsed) = harness
        .mcp
        .call_two_concurrent_timed(
            ("index_folder", open_args),
            (
                "find_references",
                json!({"name": "sibling_target", "project": b_id}),
            ),
            RACE_READ_DELAY,
        )
        .await;
    let entries = harness.relay.entries_since(mark);
    let projects = harness
        .daemon
        .as_ref()
        .expect("daemon running")
        .state
        .list_projects();
    let c_listed = projects
        .iter()
        .any(|project| project.project_name == "c_third");
    harness.finish().await;

    eprintln!(
        "keyed index_folder elapsed={open_elapsed:?} sibling read elapsed={read_elapsed:?} bound={MAX_RECOVERY_WAIT:?}"
    );
    let mut failures = Vec::new();
    if open.is_error || !open.text.contains("Indexed ") {
        failures.push(format!(
            "keyed index_folder failed after {open_elapsed:?} (is_error={}, text={})",
            open.is_error, open.text
        ));
    }
    if !read.text.contains("sibling_target")
        || !read.text.contains("src/lib.rs")
        || is_recovery_timeout_or_refusal(&read.text)
        || read.text.contains("home_target")
        || read.text.contains("src/home.rs")
    {
        failures.push(format!(
            "sibling read failed after {read_elapsed:?} (is_error={}, text={})",
            read.is_error, read.text
        ));
    }
    if open_elapsed > MAX_RECOVERY_WAIT {
        failures.push(format!(
            "keyed index_folder took {open_elapsed:?}, limit {MAX_RECOVERY_WAIT:?}"
        ));
    }
    if read_elapsed > MAX_RECOVERY_WAIT {
        failures.push(format!(
            "sibling read took {read_elapsed:?}, limit {MAX_RECOVERY_WAIT:?}"
        ));
    }
    if !c_listed {
        failures.push("opened project c_third is not listed by the daemon".to_string());
    }
    assert!(
        failures.is_empty(),
        "keyed index_folder-first must complete without a lock inversion and within the {MAX_RECOVERY_WAIT:?} recovery bound ({}):\n{}\nrelay entries: {:?}",
        failures.len(),
        failures.join("\n---\n"),
        entries
            .iter()
            .map(|entry| format!(
                "{} {} -> {:?}",
                entry.method, entry.path, entry.upstream_status
            ))
            .collect::<Vec<_>>()
    );
}

async fn run_keyless_index_folder_joining_recovery(force_slow_recovery: bool) {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");
    let _autospawn = stel_surface_env::EnvVarGuard::set("SYMFORGE_DAEMON_AUTOSPAWN", "on");
    // Default run has the recovery delay seam OFF and exercises the normal
    // dead-endpoint recovery path. Only the explicitly forced variant below
    // holds shared recovery past the 2500 ms a reader gives a stalled daemon.
    // The replacement has another port, so the readers wait it out; keyless
    // index_folder joins that recovery by design (30 s write budget).
    let _recovery_delay = if force_slow_recovery {
        stel_surface_env::EnvVarGuard::set(
            "SYMFORGE_TEST_DAEMON_RECOVERY_PRE_LANE_DELAY_MS",
            &FORCED_SLOW_RECOVERY_DELAY_MS.to_string(),
        )
    } else {
        stel_surface_env::EnvVarGuard::unset("SYMFORGE_TEST_DAEMON_RECOVERY_PRE_LANE_DELAY_MS")
    };

    let mut harness = Harness::start_direct(false).await;
    let warm = harness.read_direct(Some(harness.b_id.clone())).await;
    assert_b_references(&warm, "dead-daemon warm read");

    let c_dir = harness._root.path().join("c_third");
    write_fixture(
        &c_dir,
        "src/lib.rs",
        "pub fn third_target(x: i32) -> i32 {\n    x + 3\n}\n",
    );

    // Kill the daemon and make a compatible replacement available, as
    // autospawn would by the time recovery probes the endpoint. The test
    // binary cannot spawn an OS daemon itself (Cargo deps/ guard), so the
    // replacement is hosted in-process and wrote its own port/token files in
    // the same private control-state directory.
    let old_port = harness.session.port().expect("session port");
    harness.stop_daemon();
    wait_for_port_closed(old_port).await;
    let control_state = ControlStateDir::new(harness.daemon_home.path().to_path_buf());
    let replacement = spawn_daemon_at("127.0.0.1", &control_state)
        .await
        .expect("spawn replacement daemon");
    harness.daemon = Some(replacement);

    // Seven sibling reads are sent before the keyless open so a read always
    // starts shared recovery first, on both platforms. index_folder joins that
    // in-flight recovery by design (bounded at 30 s) while holding the
    // activation lane, so a lock inversion would leave recovery waiting on the
    // lane until its 5 s timeout. What this proves is no lock inversion and an
    // open that completes within the stated recovery bound, not that the open
    // bypasses recovery.
    let b_id = harness.b_id.clone();
    let mut calls: Vec<(&str, Value)> = Vec::new();
    for _ in 0..7 {
        calls.push((
            "find_references",
            json!({"name": "sibling_target", "project": b_id}),
        ));
    }
    calls.push((
        "index_folder",
        json!({"path": c_dir.display().to_string(), "add": true}),
    ));
    let recovery_bound = if force_slow_recovery {
        FORCED_SLOW_RECOVERY_MAX_WAIT
    } else {
        MAX_RECOVERY_WAIT
    };
    let replies = harness.mcp.call_concurrent_timed(calls).await;
    let mut failures = Vec::new();
    let (open, open_elapsed) = &replies[7];
    eprintln!("keyless index_folder elapsed={open_elapsed:?} bound={recovery_bound:?}");
    if open.is_error || !open.text.contains("Indexed ") {
        failures.push(format!(
            "keyless index_folder failed after {open_elapsed:?} (is_error={}, text={})",
            open.is_error, open.text
        ));
    }
    if *open_elapsed > recovery_bound {
        failures.push(format!(
            "keyless index_folder joining recovery took {open_elapsed:?}, over the {recovery_bound:?} bound"
        ));
    }
    let mut bounded_timeouts = Vec::new();
    let mut still_loading = Vec::new();
    for (index, (read, elapsed)) in replies.iter().take(7).enumerate() {
        let direct_ok = read.text.contains("sibling_target")
            && read.text.contains("src/lib.rs")
            && !is_recovery_timeout_or_refusal(&read.text)
            && !read.text.contains("home_target")
            && !read.text.contains("src/home.rs");
        if direct_ok {
            if *elapsed > recovery_bound {
                failures.push(format!(
                    "sibling read {index} took {elapsed:?}, limit {recovery_bound:?}"
                ));
            }
        } else if read.text.contains("Index is loading")
            && !read.text.contains("home_target")
            && *elapsed <= recovery_bound
        {
            // The sibling loads on its first use after the recovery.
            still_loading.push(index);
        } else if let Some(problem) =
            bounded_retryable_problem(read, &b_id, *elapsed, recovery_bound)
        {
            failures.push(format!(
                "sibling read {index} failed after {elapsed:?}: {problem}"
            ));
        } else {
            bounded_timeouts.push(index);
        }
    }
    if force_slow_recovery && !bounded_timeouts.is_empty() {
        failures.push(format!(
            "sibling reads {bounded_timeouts:?} gave up although another daemon was recorded"
        ));
    }
    bounded_timeouts.extend(still_loading);
    let recovery_retry = if bounded_timeouts.is_empty() {
        None
    } else {
        let started = Instant::now();
        let later = loop {
            let reply = harness.read_direct(Some(b_id.clone())).await;
            if !reply.text.contains("Index is loading") || started.elapsed() >= recovery_bound {
                break reply;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        Some((later, started.elapsed(), bounded_timeouts))
    };
    let projects = harness
        .daemon
        .as_ref()
        .expect("daemon running")
        .state
        .list_projects();
    let c_listed = projects
        .iter()
        .any(|project| project.project_name == "c_third");
    let b_listed = projects
        .iter()
        .any(|project| project.project_name == "b_sibling");
    harness.finish().await;

    if let Some((later, elapsed, timed_out)) = recovery_retry {
        let ok = later.text.contains("sibling_target")
            && later.text.contains("src/lib.rs")
            && !is_recovery_timeout_or_refusal(&later.text)
            && !later.text.contains("home_target")
            && !later.text.contains("src/home.rs");
        if !ok {
            failures.push(format!(
                "retry after bounded recovery timeout for sibling reads {timed_out:?} failed after {elapsed:?} (is_error={}, text={})",
                later.is_error, later.text
            ));
        }
        if elapsed > recovery_bound {
            failures.push(format!(
                "retry after bounded recovery timeout took {elapsed:?}, limit {recovery_bound:?}"
            ));
        }
    }
    if !c_listed {
        failures.push("opened project c_third is not listed by the daemon".to_string());
    }
    if !b_listed {
        failures.push("recovered sibling b_sibling is not listed by the daemon".to_string());
    }
    assert!(
        failures.is_empty(),
        "keyless index_folder joining recovery must complete without a lock inversion and within the {recovery_bound:?} recovery bound ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[tokio::test]
async fn keyless_index_folder_joining_recovery_has_no_lock_inversion_and_completes_within_bound() {
    run_keyless_index_folder_joining_recovery(false).await;
}

#[tokio::test]
async fn keyless_index_folder_forced_slow_recovery_is_waited_for_and_completes() {
    run_keyless_index_folder_joining_recovery(true).await;
}

/// #1114: after the daemon is replaced, a read without `project` must keep
/// answering from the connector's ACTIVE project (B), or fail loudly. It must
/// never answer silently from another root (here the adapter HOME, A).
async fn run_active_project_after_replacement(extra_b_files: usize) {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    // HOME is A; B is opened and ACTIVATED (no `add`), so an omitted selector
    // targets B on this session.
    let mut harness = Harness::start_direct(true).await;
    let warm = harness.read_direct(None).await;
    assert_b_references(&warm, "warm read without project (active project is B)");
    let status_before = harness.mcp.call("status", json!({})).await;
    // Grow B past the 1,000-file open threshold before the replacement, so the
    // reconnect's restore of the ACTIVE project re-opens a large checkout.
    for index in 0..extra_b_files {
        write_fixture(
            &harness.b_dir,
            &format!("src/gen/file_{index:04}.rs"),
            &format!("pub fn generated_{index}() -> usize {{ {index} }}\n"),
        );
    }

    let old_port = harness.session.port().expect("session port");
    harness.stop_daemon();
    wait_for_port_closed(old_port).await;
    let control_state = ControlStateDir::new(harness.daemon_home.path().to_path_buf());
    let replacement = spawn_daemon_at("127.0.0.1", &control_state)
        .await
        .expect("spawn replacement daemon");
    harness.daemon = Some(replacement);

    let started = std::time::Instant::now();
    // The replacement restores B in the background, so a read may first be told
    // that B is loading. The answer that ends the load decides.
    let after = loop {
        let reply = harness.read_direct(None).await;
        let loading = reply.is_error && reply.text.starts_with("Index is loading");
        if !loading || started.elapsed() > Duration::from_secs(60) {
            break reply;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let elapsed = started.elapsed();
    let status_after = harness.mcp.call("status", json!({})).await;
    eprintln!(
        "1114 extra_b_files={extra_b_files} read after replacement took {elapsed:?} (is_error={})\n1114 status before replacement: {}\n1114 read after replacement: {}\n1114 status after replacement: {}",
        after.is_error, status_before.text, after.text, status_after.text
    );

    let lower = after.text.to_ascii_lowercase();
    let answers_from_b = lower.contains("sibling_target")
        && lower.contains("src/lib.rs")
        && !lower.contains("home_target")
        && !lower.contains("src/home.rs");
    let fails_loudly = after.is_error && is_recovery_timeout_or_refusal(&after.text);
    assert!(
        answers_from_b || fails_loudly,
        "after the daemon was replaced a read without project must answer from the active project B or fail loudly; it answered silently from another root (is_error={}): {}\nstatus after: {}",
        after.is_error,
        after.text,
        status_after.text
    );
    harness.finish().await;
}

#[tokio::test]
async fn read_without_project_after_daemon_replacement_never_answers_from_another_root() {
    run_active_project_after_replacement(0).await;
}

#[tokio::test]
async fn read_without_project_after_replacement_with_large_active_project_never_answers_from_another_root()
 {
    run_active_project_after_replacement(1100).await;
}

fn status_active_project_name(status_text: &str) -> Option<String> {
    status_text
        .lines()
        .find(|line| line.contains(" active=yes "))
        .and_then(|line| line.split(" name=").nth(1))
        .and_then(|rest| rest.split_whitespace().next())
        .map(str::to_string)
}

/// The daemon session's ACTIVE project moves to B through a call this connector
/// never sees, so the connector still believes A is active (#1114).
async fn harness_with_unseen_activation() -> Harness {
    let harness = Harness::start_direct(false).await;
    let activated = harness
        .session
        .call_tool_value(
            "index_folder",
            json!({"path": harness.b_dir.display().to_string()}),
        )
        .await
        .expect("direct default index_folder on the same session");
    assert!(activated.starts_with("Indexed "), "{activated}");
    harness
}

/// #1114: after an unseen project switch, the first call without `project` runs
/// nothing and names the new project. Once a read was refused, the next call uses
/// the project that `status` reports as active, also after the daemon is
/// replaced. #1115: a refused edit does not switch, so its repeat is refused too.
#[tokio::test]
async fn an_unseen_project_switch_is_refused_before_anything_runs() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    for (tool, arguments, writes) in [
        ("find_references", json!({"name": "home_target"}), false),
        (
            "insert_symbol",
            json!({"path": "src/home.rs", "name": "home_target", "content": "pub fn added() {}"}),
            true,
        ),
        (
            "code_execute",
            json!({"code": "find_references(name=\"home_target\")"}),
            false,
        ),
        (
            "code_execute",
            json!({"code": "batch_insert(content=\"pub fn added() {}\", position=\"after\", targets=[])"}),
            true,
        ),
    ] {
        let mut harness = harness_with_unseen_activation().await;
        let home_file = harness.a_dir.join("src/home.rs");
        let before = std::fs::read_to_string(&home_file).expect("home source");

        let attempts = if writes { 2 } else { 1 };
        for _ in 0..attempts {
            let refused = harness.mcp.call(tool, arguments.clone()).await;
            assert!(
                refused.is_error && refused.text.contains("Nothing was run"),
                "{tool} must refuse: {}",
                refused.text
            );
            assert!(
                refused.text.contains("b_sibling"),
                "{tool} must name the new project: {}",
                refused.text
            );
        }
        if writes {
            let read = harness.read_direct(None).await;
            assert!(
                read.is_error && read.text.contains("Nothing was run"),
                "a read after {tool} must name the switch: {}",
                read.text
            );
        }
        assert_eq!(
            std::fs::read_to_string(&home_file).expect("home source"),
            before,
            "{tool} wrote to the project that is no longer active"
        );

        let next = harness.read_direct(None).await;
        assert_b_references(&next, "the call after the refusal");
        let status = harness.mcp.call("status", json!({})).await;
        assert_eq!(
            status_active_project_name(&status.text).as_deref(),
            Some("b_sibling"),
            "{}",
            status.text
        );

        let old_port = harness.session.port().expect("session port");
        harness.stop_daemon();
        wait_for_port_closed(old_port).await;
        let control_state = ControlStateDir::new(harness.daemon_home.path().to_path_buf());
        harness.daemon = Some(
            spawn_daemon_at("127.0.0.1", &control_state)
                .await
                .expect("spawn replacement daemon"),
        );
        // A reader waits only briefly for the recovery and is then told to
        // retry, which a slow machine can exceed.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let after = loop {
            let reply = harness.read_direct(None).await;
            if !reply.text.contains("daemon_recovery_timeout")
                || tokio::time::Instant::now() >= deadline
            {
                break reply;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        assert_b_references(&after, "a read after the daemon was replaced");
        harness.finish().await;
    }
}

/// #1115: after a lost active project a script that only runs `index_folder` works,
/// as the first call or after a read followed the daemon, and edits without
/// `project` work again only after it.
#[tokio::test]
async fn an_index_folder_script_ends_the_refusal_of_edits() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::set(
        "SYMFORGE_TOOLS",
        "code_execute,index_folder,insert_symbol,batch_insert,find_references",
    );
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    for read_first in [false, true] {
        let mut harness = harness_with_unseen_activation().await;
        let opened = TempDir::new().expect("opened project");
        write_fixture(opened.path(), "src/lib.rs", "pub fn sibling_target() {}\n");
        let insert = json!({
            "path": "src/lib.rs",
            "name": "sibling_target",
            "content": "pub fn added() {}",
        });
        let sibling_file = harness.b_dir.join("src/lib.rs");
        let before = std::fs::read_to_string(&sibling_file).expect("sibling source");

        if read_first {
            let told = harness.read_direct(None).await;
            assert!(told.text.contains("Nothing was run"), "{}", told.text);
            let followed = harness.read_direct(None).await;
            assert_b_references(&followed, "the read after the refusal");
            let script = "batch_insert(content=\"pub fn added() {}\", position=\"after\", targets=[{\"path\": \"src/lib.rs\", \"name\": \"sibling_target\"}])";
            for (tool, arguments) in [
                ("insert_symbol", insert.clone()),
                ("code_execute", json!({ "code": script })),
            ] {
                let refused = harness.mcp.call(tool, arguments).await;
                assert!(
                    refused.is_error && refused.text.contains("Nothing was run"),
                    "{tool} must stay refused: {}",
                    refused.text
                );
            }
        }

        let path = json!(opened.path().display().to_string());
        let code = format!("index_folder(path={path})");
        let indexed = harness
            .mcp
            .call("code_execute", json!({ "code": code }))
            .await;
        assert!(
            !indexed.is_error && indexed.text.contains("Indexed "),
            "{}",
            indexed.text
        );
        let applied = harness.mcp.call("insert_symbol", insert).await;
        let edited = std::fs::read_to_string(opened.path().join("src/lib.rs")).expect("read");
        assert!(edited.contains("added"), "{}", applied.text);
        assert_eq!(
            std::fs::read_to_string(&sibling_file).expect("sibling source"),
            before
        );
        harness.finish().await;
    }
}

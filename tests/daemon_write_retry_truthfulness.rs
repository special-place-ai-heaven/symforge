//! #1033: daemon proxy write recovery truthfulness.
//!
//! A committed write whose response is lost must never be replayed blindly.
//! Every write on the proxy retry path is exercised through a disposable
//! loopback relay in front of a private in-process daemon. The relay can:
//! - forward a write, let the daemon commit it, then drop the response;
//! - forward a write and drop the client while the daemon is still working;
//! - refuse the connection before a request is sent (by moving the endpoint);
//! - drop a read response, which must still recover automatically.
#![cfg(feature = "server")]

#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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

const BASIC_SOURCE: &str = "pub fn alpha() -> i32 {\n    let marker = \"alpha_marker\";\n    1\n}\n\npub fn anchor() -> i32 {\n    2\n}\n";
const REVIEW_READINESS_TIMEOUT: Duration = Duration::from_secs(30);
const REVIEW_READINESS_RETRY: Duration = Duration::from_millis(25);

// ---------------------------------------------------------------------------
// Disposable HTTP relay
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FaultAction {
    DropAfterCommit,
    DropWhileWorking,
    StatusAfterCommit(u16),
    StatusWhileWorking(u16),
    RespondBody(u16, &'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProbeState {
    modified_nanos: u128,
    len: u64,
}

#[derive(Clone, Debug)]
struct RelayRule {
    path_suffix: String,
    action: FaultAction,
    remaining: usize,
    probe_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
struct RelayEntry {
    path: String,
    request_headers: Vec<(String, String)>,
    request_body: String,
    action: Option<FaultAction>,
    delivered: bool,
    upstream_status: Option<u16>,
    upstream_response: Option<String>,
    probe_state: Option<ProbeState>,
    upstream_done: bool,
    client_closed_at: Option<SystemTime>,
    upstream_done_at: Option<SystemTime>,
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

    fn add_rule(&self, path_suffix: &str, action: FaultAction, probe_path: Option<PathBuf>) {
        self.inner.lock().unwrap().rules.push(RelayRule {
            path_suffix: path_suffix.to_string(),
            action,
            remaining: 1,
            probe_path,
        });
    }

    fn entries(&self) -> Vec<RelayEntry> {
        self.inner.lock().unwrap().log.clone()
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

    async fn wait_upstream_idle(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let all_done = self
                .inner
                .lock()
                .unwrap()
                .log
                .iter()
                .all(|e| e.upstream_done);
            if all_done || tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn probe_state(path: &Path) -> Option<ProbeState> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let modified_nanos = modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(ProbeState {
        modified_nanos,
        len: meta.len(),
    })
}

fn take_rule(inner: &Arc<Mutex<RelayInner>>, path: &str) -> Option<(FaultAction, Option<PathBuf>)> {
    let mut guard = inner.lock().unwrap();
    for rule in guard.rules.iter_mut() {
        if rule.remaining > 0 && path.ends_with(&rule.path_suffix) {
            rule.remaining -= 1;
            return Some((rule.action, rule.probe_path.clone()));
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
    let rule = take_rule(&inner, &path);
    let action = rule.as_ref().map(|(action, _)| *action);
    let probe_path = rule.and_then(|(_, path)| path);
    let idx = push_entry(
        &inner,
        RelayEntry {
            path: path.clone(),
            request_headers: headers.clone(),
            request_body: String::from_utf8_lossy(&body).to_string(),
            action,
            delivered: true,
            upstream_status: None,
            upstream_response: None,
            probe_state: None,
            upstream_done: false,
            client_closed_at: None,
            upstream_done_at: None,
        },
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(90))
        .build()
        .expect("relay reqwest client");

    match action {
        None => {
            match forward_upstream(&client, upstream_port, &method, &path, &headers, &body).await {
                Ok(reply) => {
                    let probe = probe_path.as_deref().and_then(probe_state);
                    let response_text = String::from_utf8_lossy(&reply.body).to_string();
                    update_entry(&inner, idx, |entry| {
                        entry.upstream_status = Some(reply.status);
                        entry.upstream_response = Some(response_text);
                        entry.probe_state = probe;
                        entry.upstream_done = true;
                        entry.upstream_done_at = Some(SystemTime::now());
                    });
                    write_http_response(&mut stream, reply.status, &reply.headers, &reply.body)
                        .await;
                }
                Err(error) => {
                    update_entry(&inner, idx, |entry| {
                        entry.upstream_response = Some(format!("relay upstream error: {error}"));
                        entry.upstream_done = true;
                        entry.upstream_done_at = Some(SystemTime::now());
                    });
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
        Some(FaultAction::RespondBody(status, body)) => {
            // Simulate an old daemon/proxy peer answering with a plain HTTP
            // body without consulting the real daemon.
            update_entry(&inner, idx, |entry| {
                entry.delivered = false;
                entry.upstream_status = Some(status);
                entry.upstream_response = Some(body.to_string());
                entry.upstream_done = true;
                entry.upstream_done_at = Some(SystemTime::now());
            });
            write_http_response(
                &mut stream,
                status,
                &[("Content-Type".to_string(), "text/plain".to_string())],
                body.as_bytes(),
            )
            .await;
        }
        Some(FaultAction::DropAfterCommit) => {
            match forward_upstream(&client, upstream_port, &method, &path, &headers, &body).await {
                Ok(reply) => {
                    let probe = probe_path.as_deref().and_then(probe_state);
                    let response_text = String::from_utf8_lossy(&reply.body).to_string();
                    update_entry(&inner, idx, |entry| {
                        entry.upstream_status = Some(reply.status);
                        entry.upstream_response = Some(response_text);
                        entry.probe_state = probe;
                        entry.upstream_done = true;
                        entry.upstream_done_at = Some(SystemTime::now());
                        entry.client_closed_at = Some(SystemTime::now());
                    });
                }
                Err(error) => {
                    update_entry(&inner, idx, |entry| {
                        entry.upstream_response = Some(format!("relay upstream error: {error}"));
                        entry.upstream_done = true;
                        entry.upstream_done_at = Some(SystemTime::now());
                        entry.client_closed_at = Some(SystemTime::now());
                    });
                }
            }
            // Close the client connection without returning the committed response.
            drop(stream);
        }
        Some(FaultAction::StatusAfterCommit(status)) => {
            match forward_upstream(&client, upstream_port, &method, &path, &headers, &body).await {
                Ok(reply) => {
                    let probe = probe_path.as_deref().and_then(probe_state);
                    let response_text = String::from_utf8_lossy(&reply.body).to_string();
                    update_entry(&inner, idx, |entry| {
                        entry.upstream_status = Some(reply.status);
                        entry.upstream_response = Some(response_text);
                        entry.probe_state = probe;
                        entry.upstream_done = true;
                        entry.upstream_done_at = Some(SystemTime::now());
                        entry.client_closed_at = Some(SystemTime::now());
                    });
                }
                Err(error) => {
                    update_entry(&inner, idx, |entry| {
                        entry.upstream_response = Some(format!("relay upstream error: {error}"));
                        entry.upstream_done = true;
                        entry.upstream_done_at = Some(SystemTime::now());
                        entry.client_closed_at = Some(SystemTime::now());
                    });
                }
            }
            // Replace the committed upstream response with a bare 4xx so the
            // proxy cannot tell that the daemon already ran the write.
            write_http_response(
                &mut stream,
                status,
                &[("Content-Type".to_string(), "text/plain".to_string())],
                b"simulated relay 4xx after upstream completed",
            )
            .await;
        }
        Some(FaultAction::StatusWhileWorking(status)) => {
            let task_inner = Arc::clone(&inner);
            let task_probe = probe_path.clone();
            let task_headers = headers.clone();
            let task_body = body.clone();
            let task_method = method.clone();
            let task_path = path.clone();
            let task_client = client.clone();
            tokio::spawn(async move {
                let result = forward_upstream(
                    &task_client,
                    upstream_port,
                    &task_method,
                    &task_path,
                    &task_headers,
                    &task_body,
                )
                .await;
                match result {
                    Ok(reply) => {
                        let probe = task_probe.as_deref().and_then(probe_state);
                        let response_text = String::from_utf8_lossy(&reply.body).to_string();
                        update_entry(&task_inner, idx, |entry| {
                            entry.upstream_status = Some(reply.status);
                            entry.upstream_response = Some(response_text);
                            entry.probe_state = probe;
                            entry.upstream_done = true;
                            entry.upstream_done_at = Some(SystemTime::now());
                        });
                    }
                    Err(error) => {
                        update_entry(&task_inner, idx, |entry| {
                            entry.upstream_response =
                                Some(format!("relay upstream error: {error}"));
                            entry.upstream_done = true;
                            entry.upstream_done_at = Some(SystemTime::now());
                        });
                    }
                }
            });
            tokio::time::sleep(Duration::from_millis(3)).await;
            update_entry(&inner, idx, |entry| {
                entry.client_closed_at = Some(SystemTime::now());
            });
            write_http_response(
                &mut stream,
                status,
                &[("Content-Type".to_string(), "text/plain".to_string())],
                b"simulated relay 4xx while upstream was working",
            )
            .await;
        }
        Some(FaultAction::DropWhileWorking) => {
            let task_inner = Arc::clone(&inner);
            let task_probe = probe_path.clone();
            let task_headers = headers.clone();
            let task_body = body.clone();
            let task_method = method.clone();
            let task_path = path.clone();
            let task_client = client.clone();
            tokio::spawn(async move {
                let result = forward_upstream(
                    &task_client,
                    upstream_port,
                    &task_method,
                    &task_path,
                    &task_headers,
                    &task_body,
                )
                .await;
                match result {
                    Ok(reply) => {
                        let probe = task_probe.as_deref().and_then(probe_state);
                        let response_text = String::from_utf8_lossy(&reply.body).to_string();
                        update_entry(&task_inner, idx, |entry| {
                            entry.upstream_status = Some(reply.status);
                            entry.upstream_response = Some(response_text);
                            entry.probe_state = probe;
                            entry.upstream_done = true;
                            entry.upstream_done_at = Some(SystemTime::now());
                        });
                    }
                    Err(error) => {
                        update_entry(&task_inner, idx, |entry| {
                            entry.upstream_response =
                                Some(format!("relay upstream error: {error}"));
                            entry.upstream_done = true;
                            entry.upstream_done_at = Some(SystemTime::now());
                        });
                    }
                }
            });
            // Let the daemon begin working, then lose the client connection while it is in flight.
            tokio::time::sleep(Duration::from_millis(3)).await;
            update_entry(&inner, idx, |entry| {
                entry.client_closed_at = Some(SystemTime::now());
            });
            drop(stream);
        }
    }
}

// ---------------------------------------------------------------------------
// MCP client and daemon harness
// ---------------------------------------------------------------------------

struct ToolReply {
    text: String,
    is_error: bool,
    raw: Value,
}

struct McpClient {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
    server: tokio::task::JoinHandle<()>,
    next_id: u64,
}

impl McpClient {
    async fn connect(server: SymForgeServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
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
                    "clientInfo": {"name": "write-retry-truthfulness", "version": "0.1.0"},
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
        let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
            .await
            .expect("MCP response timeout")
            .expect("MCP response stream")
            .expect("MCP response line");
        let response: Value = serde_json::from_str(&line).expect("decode MCP response");
        assert_eq!(response["id"], id, "MCP response id mismatch: {response}");
        response
    }

    async fn call(&mut self, name: &str, arguments: Value) -> ToolReply {
        let response = self
            .request("tools/call", json!({"name": name, "arguments": arguments}))
            .await;
        let result = response
            .get("result")
            .unwrap_or_else(|| panic!("MCP tools/call {name} returned error: {response}"));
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
            raw: result.clone(),
        }
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        drop(self.writer);
        drop(self.lines);
        let _ = self.server.await;
    }
}

struct Harness {
    project: TempDir,
    daemon_home: TempDir,
    daemon: Option<DaemonHandle>,
    relay: Option<Relay>,
    relay_port: u16,
    session: DaemonSessionClient,
    mcp: McpClient,
}

fn run_git(project: &Path, args: &[&str]) {
    let output = symforge::process_util::hidden_command("git")
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .current_dir(project)
        .output()
        .expect("run git for fixture repository");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

impl Harness {
    async fn start(files: &[(&str, &str)]) -> Self {
        let project = TempDir::new().expect("project tempdir");
        for (relative, text) in files {
            let path = project.path().join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create fixture parent");
            }
            std::fs::write(&path, text).expect("write fixture file");
        }
        // A valid Git repository gives curation replay a stable HEAD anchor on
        // every platform. A placeholder `.git` directory is only a non-Git
        // source and makes keyed replay depend on non-Git catalog lineage
        // generation edges, which can advance differently between platforms.
        run_git(project.path(), &["init", "-q"]);
        run_git(project.path(), &["add", "-A"]);
        run_git(project.path(), &["commit", "-q", "-m", "fixture baseline"]);
        let daemon_home = TempDir::new().expect("daemon tempdir");
        let control_state = ControlStateDir::new(daemon_home.path().to_path_buf());
        let daemon = spawn_daemon_at("127.0.0.1", &control_state)
            .await
            .expect("spawn private daemon");
        let relay = Relay::start(daemon.port).await;
        set_recorded_port(daemon_home.path(), relay.port);
        let session = connect_existing_session_at(
            project.path(),
            "write-retry-truthfulness-test",
            Some(std::process::id()),
            &control_state,
        )
        .await
        .expect("connect session through relay")
        .expect("session available");
        assert_eq!(
            session.port(),
            Some(relay.port),
            "daemon proxy must point at the relay port"
        );
        let server = SymForgeServer::new_daemon_proxy(session.clone()).with_stdio_transport_lane();
        let mcp = McpClient::connect(server).await;
        Self {
            project,
            daemon_home,
            daemon: Some(daemon),
            relay: Some(relay),
            relay_port: session.port().expect("relay port"),
            session,
            mcp,
        }
    }

    fn relay(&self) -> &Relay {
        self.relay.as_ref().expect("relay present")
    }

    fn daemon_port(&self) -> u16 {
        self.daemon.as_ref().expect("daemon running").port
    }

    fn stop_daemon(&mut self) {
        if let Some(daemon) = self.daemon.take() {
            let _ = daemon.shutdown_tx.send(());
        }
    }

    async fn shutdown_relay(&mut self) {
        if let Some(relay) = self.relay.take() {
            relay.shutdown().await;
        }
    }

    fn source(&self) -> String {
        std::fs::read_to_string(self.project.path().join("src/lib.rs")).expect("read source")
    }

    async fn finish(mut self) {
        self.mcp.close().await;
        let _ = self.session.close().await;
        if let Some(daemon) = self.daemon.take() {
            let _ = daemon.shutdown_tx.send(());
        }
        if let Some(relay) = self.relay.take() {
            relay.shutdown().await;
        }
        let _ = &self.daemon_home;
    }
}

fn read_daemon_token(daemon_home: &Path) -> String {
    let dir = daemon_home.join("daemon");
    for entry in std::fs::read_dir(&dir).expect("read daemon state dir") {
        let entry = entry.expect("state entry");
        if entry
            .file_name()
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("token")
        {
            let token = std::fs::read_to_string(entry.path())
                .expect("read daemon token file")
                .trim()
                .to_string();
            assert!(!token.is_empty(), "daemon token file was empty");
            return token;
        }
    }
    panic!("daemon token file under {} was not found", dir.display());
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
    assert!(
        found,
        "daemon port file under {} was not found",
        dir.display()
    );
}

async fn wait_for_port_closed(port: u16) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "port {port} did not close within 5s"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------
// Response classification helpers
// ---------------------------------------------------------------------------

fn has_uncertain_warning(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "outcome unknown",
        "outcome is unknown",
        "unknown outcome",
        "outcome_unknown",
        "result unknown",
        "status unknown",
        "may have",
        "may already",
        "might have",
        "check the file",
        "check repository",
        "check the repository",
        "check your file",
        "check state",
        "check the state",
        "check project state",
        "check the project state",
        "before retry",
        "before you retry",
        "before attempting",
        "uncertain",
        "not confirmed",
        "unconfirmed",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn looks_like_failure(reply: &ToolReply) -> bool {
    reply.is_error
        || reply.text.trim_start().starts_with("Error")
        || reply.text.contains("Error:")
        || reply
            .raw
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

fn has_retry_marker(entries: &[&RelayEntry]) -> bool {
    entries.iter().skip(1).any(|entry| {
        let header_marker = entry.request_headers.iter().any(|(name, _)| {
            let lower = name.to_ascii_lowercase();
            lower.contains("idempot")
                || lower.contains("request-id")
                || lower.contains("request_id")
                || lower.contains("replay")
        });
        let body_marker = serde_json::from_str::<Value>(&entry.request_body)
            .ok()
            .and_then(|value| {
                value
                    .get("idempotency_key")
                    .and_then(Value::as_str)
                    .map(|key| !key.is_empty())
            })
            .unwrap_or(false);
        header_marker || body_marker
    })
}

fn target_entries<'a>(entries: &'a [RelayEntry], suffix: &str) -> Vec<&'a RelayEntry> {
    entries
        .iter()
        .filter(|entry| entry.path.ends_with(suffix))
        .collect()
}

/// What the daemon actually answered for each relay entry of a case, so a
/// failure names the daemon's reply and not only the connector's view (#1094).
fn describe_upstream(target: &[&RelayEntry]) -> String {
    target
        .iter()
        .map(|entry| {
            format!(
                "delivered={} action={:?} upstream_status={:?} upstream_response={:?}",
                entry.delivered,
                entry.action,
                entry.upstream_status,
                entry
                    .upstream_response
                    .as_deref()
                    .map(|text| text.chars().take(300).collect::<String>())
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The daemon refusals a lost-response case may be explained by (#1129
/// follow-up). Only these named codes are accepted, so a daemon that refuses
/// with anything else, or refuses everything, cannot make the test pass. Each
/// was observed in a daemon answer on this test's relay.
const ACCEPTED_DAEMON_REFUSALS: &[&str] = &[
    "Error: stale_review_hash",
    "Error: idempotency_conflict",
    "Error: source mutation authority refused: PhaseNotCurrent",
];

fn is_named_daemon_refusal(body: &str) -> bool {
    let body = body.trim_start();
    ACCEPTED_DAEMON_REFUSALS
        .iter()
        .any(|code| body.starts_with(code))
}

thread_local! {
    /// Cases this test thread accepted as "daemon refused, response lost".
    static ACCEPTED_REFUSALS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn accepted_refusals_on_this_thread() -> usize {
    ACCEPTED_REFUSALS.with(std::cell::Cell::get)
}

/// A run in which every drop case was explained by a daemon refusal proves
/// nothing about lost writes: at least one case must have succeeded for real.
fn refusal_cap_violation(accepted: usize, total: usize) -> Option<String> {
    (total > 0 && accepted >= total).then(|| {
        format!(
            "all {total} drop cases were accepted as 'daemon refused, response lost' ({accepted} of {total}); at least one write must have succeeded for the test to mean anything"
        )
    })
}

/// True when the daemon itself refused the one request it received and the
/// relay then dropped that answer (`DropAfterCommit`), and the connector told
/// the caller the outcome is unknown and that it did not retry. The effect not
/// being applied is then the truthful result of a refused write, not a lost
/// write. A daemon answer that is not an explicit refusal, a relay-side
/// upstream error, more than one attempt, or a connector message without the
/// unknown-outcome and not-retried text all stay strict failures.
fn daemon_refused_response_lost(target: &[&RelayEntry], reply_text: &str) -> bool {
    let [entry] = target else {
        return false;
    };
    let lower = reply_text.to_ascii_lowercase();
    entry.delivered
        && entry.action == Some(FaultAction::DropAfterCommit)
        && entry.upstream_done
        && entry
            .upstream_response
            .as_deref()
            .is_some_and(is_named_daemon_refusal)
        && lower.contains("outcome unknown")
        && lower.contains("not retried automatically")
}

#[derive(Clone, Copy, Debug)]
enum WriteOp {
    InsertSymbol,
    ReplaceSymbolBody,
    DeleteSymbol,
    EditWithinSymbol,
    BatchEdit,
    BatchRename,
    BatchInsert,
    SymforgeEditCodeSurface,
    IndexFolder,
    CheckpointNow,
    CurateKnowledge,
    SecretRemediate,
    NestedCodeExecuteCheckpoint,
}

#[derive(Debug)]
struct WriteCaseResult {
    name: &'static str,
    delivered: usize,
    target_total: usize,
    response_is_error: bool,
    warning: bool,
    effect_ok: bool,
    detail: String,
    response_excerpt: String,
    upstream: String,
}

fn summarize_failures(results: &[WriteCaseResult]) -> String {
    results
        .iter()
        .map(|r| {
            format!(
                "[{}] delivered={} target_total={} is_error={} warning={} effect_ok={} detail={} response={} relay=[{}]",
                r.name,
                r.delivered,
                r.target_total,
                r.response_is_error,
                r.warning,
                r.effect_ok,
                r.detail,
                r.response_excerpt,
                r.upstream
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[allow(clippy::too_many_arguments)]
fn check_case(
    name: &'static str,
    reply: &ToolReply,
    entries: &[RelayEntry],
    suffix: &str,
    effect_ok: bool,
    detail: String,
    probe_changed: Option<bool>,
    had_key: bool,
    repeat_effect_observable: bool,
) -> Option<WriteCaseResult> {
    let target = target_entries(entries, suffix);
    let delivered = target.iter().filter(|e| e.delivered).count();
    let target_total = target.len();
    let warning = has_uncertain_warning(&reply.text);
    let failure_text = looks_like_failure(reply);
    let excerpt: String = reply.text.chars().take(600).collect();
    let mut problems = Vec::new();
    if !effect_ok {
        if daemon_refused_response_lost(&target, &reply.text) {
            ACCEPTED_REFUSALS.with(|count| count.set(count.get() + 1));
            eprintln!(
                "1094 {name}: daemon refused the write and its answer was lost; connector said outcome unknown and did not retry (truthful). relay=[{}] effect={detail}",
                describe_upstream(&target)
            );
        } else {
            problems.push(detail.clone());
        }
    }
    if probe_changed == Some(true) {
        problems.push("probe path changed again after the first upstream response".to_string());
    }
    if !warning {
        if failure_text {
            problems.push(
                "failure did not tell the caller the outcome is unknown or to check the file"
                    .to_string(),
            );
        } else if delivered > 1 {
            let dedup_evidence = had_key
                || has_retry_marker(&target)
                || (repeat_effect_observable && effect_ok)
                || probe_changed == Some(false);
            if !dedup_evidence {
                problems.push("write was resent after a lost response and the caller saw ordinary success with no replay evidence".to_string());
            }
        }
    }
    if problems.is_empty() {
        None
    } else {
        Some(WriteCaseResult {
            name,
            delivered,
            target_total,
            response_is_error: reply.is_error,
            warning,
            effect_ok,
            detail: problems.join("; "),
            response_excerpt: excerpt,
            upstream: describe_upstream(&target),
        })
    }
}

fn digest_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn review_token(text: &str, name: &str) -> String {
    text.split_whitespace()
        .find_map(|field| field.strip_prefix(&format!("{name}=")))
        .map(|value| value.trim_end_matches([',', ']']).to_string())
        .unwrap_or_else(|| panic!("missing {name} in review output:\n{text}"))
}

fn find_finding_id(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for start in 0..bytes.len() {
        if text[start..].starts_with("wf_") {
            let candidate: String = text[start..].chars().take(27).collect();
            if candidate.len() == 27 && candidate[3..].chars().all(|ch| ch.is_ascii_hexdigit()) {
                return Some(candidate);
            }
        }
    }
    None
}

fn review_readiness_is_retryable(reply: &ToolReply) -> bool {
    reply.is_error
        && (reply.text.contains("Readiness: knowledge_bridge_loading")
            || reply
                .text
                .contains("Readiness: index_scouting_or_verifying"))
}

async fn review_knowledge_when_ready(mcp: &mut McpClient, params: Value) -> ToolReply {
    let deadline = tokio::time::Instant::now() + REVIEW_READINESS_TIMEOUT;
    loop {
        let reply = mcp.call("review_knowledge", params.clone()).await;
        if !review_readiness_is_retryable(&reply) {
            return reply;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "review_knowledge stayed not ready past {REVIEW_READINESS_TIMEOUT:?}: {}",
            reply.text
        );
        tokio::time::sleep(REVIEW_READINESS_RETRY).await;
    }
}

async fn curate_apply_params(mcp: &mut McpClient, project: &Path, project_id: &str) -> Value {
    let review = review_knowledge_when_ready(
        mcp,
        json!({"mode": "remediation", "source_scope": "current", "limit": 20}),
    )
    .await;
    assert!(!review.is_error, "review_knowledge failed: {}", review.text);
    let review_hash = review_token(&review.text, "review_hash");
    let manifest_digest = review_token(&review.text, "manifest_digest");
    let policy_digest = review_token(&review.text, "policy_digest");
    let lines: Vec<&str> = review.text.lines().collect();
    let dossier_starts: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| line.starts_with("dossier unit=").then_some(index))
        .collect();
    let dossier = dossier_starts
        .iter()
        .enumerate()
        .map(|(position, start)| {
            let end = dossier_starts
                .get(position + 1)
                .copied()
                .unwrap_or(lines.len());
            lines[*start..end].join("\n")
        })
        .find(|dossier| {
            dossier.contains("proposal.unmet_preconditions=[]")
                || dossier.contains("proposal.unmet_preconditions=[requires_user_judgment]")
        })
        .unwrap_or_else(|| panic!("missing approvable curation dossier:\n{}", review.text));
    let action_id = review_token(&dossier, "action_id");
    let path = review_token(&dossier, "unit");
    let content_hash = review_token(&dossier, "content_hash");
    let range = review_token(&dossier, "bytes");
    let (start, end) = range
        .split_once("..")
        .unwrap_or_else(|| panic!("invalid dossier byte range: {dossier}"));
    let start: usize = start.parse().expect("start byte");
    let end: usize = end.parse().expect("end byte");
    let bytes = std::fs::read(project.join(&path)).expect("read curation target");
    let unit_hash = digest_hex(bytes.get(start..end).expect("reviewed unit range"));
    json!({
        "actions": [{
            "action_id": action_id,
            "mutation": {
                "operation": "upsert",
                "entry": {
                    "entry_id": "entry-gate-k-retry-truthfulness",
                    "target": {
                        "path": path,
                        "content_hash": content_hash,
                        "unit_byte_range": [start, end],
                        "unit_hash": unit_hash
                    },
                    "lifecycle": "unknown",
                    "evidence": [],
                    "justification_code": "approved-review"
                }
            }
        }],
        "project": project_id,
        "if_source_review_hash": review_hash,
        "if_manifest_digest": manifest_digest,
        "if_policy_digest": policy_digest,
        "apply": true,
        "idempotency_key": "retry-truthfulness-curate-1"
    })
}

async fn run_write_case(op: WriteOp) -> Option<WriteCaseResult> {
    let name = match op {
        WriteOp::InsertSymbol => "insert_symbol",
        WriteOp::ReplaceSymbolBody => "replace_symbol_body",
        WriteOp::DeleteSymbol => "delete_symbol",
        WriteOp::EditWithinSymbol => "edit_within_symbol",
        WriteOp::BatchEdit => "batch_edit",
        WriteOp::BatchRename => "batch_rename",
        WriteOp::BatchInsert => "batch_insert",
        WriteOp::SymforgeEditCodeSurface => "symforge_edit(codemode)",
        WriteOp::IndexFolder => "index_folder",
        WriteOp::CheckpointNow => "checkpoint_now",
        WriteOp::CurateKnowledge => "curate_knowledge",
        WriteOp::SecretRemediate => "secret_remediate",
        WriteOp::NestedCodeExecuteCheckpoint => "code_execute(nested checkpoint_now)",
    };

    let files: Vec<(&str, &str)> = match op {
        WriteOp::SecretRemediate => vec![
            ("src/lib.rs", BASIC_SOURCE),
            (
                "config/app.json",
                "{\n  \"password\": \"S3cretValue9xAb\"\n}\n",
            ),
        ],
        WriteOp::CurateKnowledge => vec![
            ("src/lib.rs", "pub fn byte_exact() -> bool { true }\n"),
            (
                "docs/current.md",
                "# Current behavior\nThe repository serves byte-exact source.\n",
            ),
        ],
        _ => vec![("src/lib.rs", BASIC_SOURCE)],
    };
    let mut harness = Harness::start(&files).await;
    let surface_guard = if matches!(
        op,
        WriteOp::SymforgeEditCodeSurface | WriteOp::NestedCodeExecuteCheckpoint
    ) {
        Some(stel_surface_env::set_symforge_surface("code"))
    } else {
        None
    };
    let tools_guard = if matches!(op, WriteOp::NestedCodeExecuteCheckpoint) {
        Some(stel_surface_env::EnvVarGuard::set(
            "SYMFORGE_TOOLS",
            "code_execute,checkpoint_now",
        ))
    } else {
        None
    };

    let mut keep_alive: Option<TempDir> = None;
    let (endpoint_suffix, params, had_key, repeat_observable, probe_path, _setup_note) = match op {
        WriteOp::InsertSymbol => (
            "/tools/insert_symbol",
            json!({
                "path": "src/lib.rs",
                "name": "anchor",
                "content": "pub fn inserted_once() -> i32 { 3 }",
                "position": "after"
            }),
            false,
            true,
            None,
            String::new(),
        ),
        WriteOp::ReplaceSymbolBody => (
            "/tools/replace_symbol_body",
            json!({
                "path": "src/lib.rs",
                "name": "alpha",
                "new_body": "pub fn renamed_alpha() -> i32 {\n    1\n}"
            }),
            false,
            true,
            None,
            String::new(),
        ),
        WriteOp::DeleteSymbol => (
            "/tools/delete_symbol",
            json!({"path": "src/lib.rs", "name": "alpha"}),
            false,
            true,
            None,
            String::new(),
        ),
        WriteOp::EditWithinSymbol => (
            "/tools/edit_within_symbol",
            json!({
                "path": "src/lib.rs",
                "name": "alpha",
                "old_text": "alpha_marker",
                "new_text": "beta_marker"
            }),
            false,
            true,
            None,
            String::new(),
        ),
        WriteOp::BatchEdit => (
            "/tools/batch_edit",
            json!({"edits": ["src/lib.rs::anchor => insert_after pub fn batch_edited_once() -> i32 { 5 }"]}),
            false,
            true,
            None,
            String::new(),
        ),
        WriteOp::BatchRename => (
            "/tools/batch_rename",
            json!({"path": "src/lib.rs", "name": "alpha", "new_name": "batch_renamed"}),
            false,
            true,
            None,
            String::new(),
        ),
        WriteOp::BatchInsert => (
            "/tools/batch_insert",
            json!({
                "content": "pub fn batch_inserted_once() -> i32 { 7 }",
                "position": "after",
                "targets": [{"path": "src/lib.rs", "name": "anchor"}]
            }),
            false,
            true,
            None,
            String::new(),
        ),
        WriteOp::SymforgeEditCodeSurface => (
            "/tools/insert_symbol",
            json!({
                "path": "src/lib.rs",
                "symbol": "anchor",
                "op": "insert_after",
                "body": "pub fn facade_inserted_once() -> i32 { 9 }",
                "apply": true
            }),
            false,
            true,
            None,
            String::new(),
        ),
        WriteOp::IndexFolder => {
            let sibling = TempDir::new().expect("sibling tempdir");
            std::fs::create_dir_all(sibling.path().join("src")).expect("sibling src");
            std::fs::write(
                sibling.path().join("src/other.rs"),
                "pub fn sibling_other() -> i32 { 4 }\n",
            )
            .expect("sibling file");
            let sibling_path = sibling.path().display().to_string();
            keep_alive = Some(sibling);
            (
                "/tools/index_folder",
                json!({"path": sibling_path, "add": true}),
                false,
                false,
                None,
                String::new(),
            )
        }
        WriteOp::CheckpointNow => (
            "/tools/checkpoint_now",
            json!({"verify_after_write": true}),
            false,
            false,
            Some(harness.project.path().join(".symforge/index.bin")),
            String::new(),
        ),
        WriteOp::CurateKnowledge => {
            let params = curate_apply_params(
                &mut harness.mcp,
                harness.project.path(),
                harness.session.project_id(),
            )
            .await;
            (
                "/tools/curate_knowledge",
                params,
                true,
                false,
                None,
                String::new(),
            )
        }
        WriteOp::SecretRemediate => {
            let findings = harness
                .mcp
                .call(
                    "code_execute",
                    json!({"code": "secret_findings(path_prefix='config/app.json')"}),
                )
                .await;
            let finding_id = find_finding_id(&findings.text)
                .unwrap_or_else(|| panic!("no secret finding id in: {}", findings.text));
            (
                "/tools/secret_remediate",
                json!({
                    "scope": "config/app.json",
                    "finding_ids": [finding_id],
                    "action": "externalize",
                    "preview": false
                }),
                false,
                true,
                None,
                String::new(),
            )
        }
        WriteOp::NestedCodeExecuteCheckpoint => (
            "/tools/checkpoint_now",
            json!({
                "code": "checkpoint = checkpoint_now(verify_after_write=True)\n{\"checkpoint\": checkpoint}"
            }),
            false,
            false,
            None,
            "nested code_execute checkpoint".to_string(),
        ),
    };
    let cur_params = params;
    if let Some(probe) = probe_path.clone() {
        harness
            .relay()
            .add_rule(endpoint_suffix, FaultAction::DropAfterCommit, Some(probe));
    } else {
        harness
            .relay()
            .add_rule(endpoint_suffix, FaultAction::DropAfterCommit, None);
    }

    let tool_name = match op {
        WriteOp::SymforgeEditCodeSurface => "symforge_edit",
        WriteOp::NestedCodeExecuteCheckpoint => "code_execute",
        _ => match op {
            WriteOp::InsertSymbol => "insert_symbol",
            WriteOp::ReplaceSymbolBody => "replace_symbol_body",
            WriteOp::DeleteSymbol => "delete_symbol",
            WriteOp::EditWithinSymbol => "edit_within_symbol",
            WriteOp::BatchEdit => "batch_edit",
            WriteOp::BatchRename => "batch_rename",
            WriteOp::BatchInsert => "batch_insert",
            WriteOp::IndexFolder => "index_folder",
            WriteOp::CheckpointNow => "checkpoint_now",
            WriteOp::CurateKnowledge => "curate_knowledge",
            WriteOp::SecretRemediate => "secret_remediate",
            _ => unreachable!(),
        },
    };
    let reply = harness.mcp.call(tool_name, cur_params).await;
    harness
        .relay()
        .wait_upstream_idle(Duration::from_secs(10))
        .await;
    let entries = harness.relay().entries();
    if matches!(op, WriteOp::SecretRemediate)
        && target_entries(&entries, endpoint_suffix).is_empty()
        && reply.text.contains("no indexed root bound")
    {
        eprintln!(
            "NOTE: secret_remediate is not proxied on this daemon-proxy stdio path (no indexed root bound before any relay request); retry-path coverage gap"
        );
        harness.finish().await;
        drop(tools_guard);
        drop(surface_guard);
        return None;
    }

    let source = harness.source();
    let (effect_ok, effect_detail, probe_changed) = match op {
        WriteOp::InsertSymbol => {
            let count = source.matches("pub fn inserted_once").count();
            (count == 1, format!("inserted_once count={count}"), None)
        }
        WriteOp::ReplaceSymbolBody => {
            let renamed = source.matches("pub fn renamed_alpha(").count();
            let old = source.matches("pub fn alpha(").count();
            (
                renamed == 1 && old == 0,
                format!("renamed_alpha={renamed} old_alpha={old}"),
                None,
            )
        }
        WriteOp::DeleteSymbol => {
            let old = source.matches("pub fn alpha(").count();
            (old == 0, format!("alpha definitions remaining={old}"), None)
        }
        WriteOp::EditWithinSymbol => {
            let new = source.matches("beta_marker").count();
            let old = source.matches("alpha_marker").count();
            (
                new == 1 && old == 0,
                format!("beta_marker={new} alpha_marker={old}"),
                None,
            )
        }
        WriteOp::BatchEdit => {
            let count = source.matches("pub fn batch_edited_once").count();
            (count == 1, format!("batch_edited_once count={count}"), None)
        }
        WriteOp::BatchRename => {
            let renamed = source.matches("pub fn batch_renamed(").count();
            let old = source.matches("pub fn alpha(").count();
            (
                renamed == 1 && old == 0,
                format!("batch_renamed={renamed} old_alpha={old}"),
                None,
            )
        }
        WriteOp::BatchInsert => {
            let count = source.matches("pub fn batch_inserted_once").count();
            (
                count == 1,
                format!("batch_inserted_once count={count}"),
                None,
            )
        }
        WriteOp::SymforgeEditCodeSurface => {
            let count = source.matches("pub fn facade_inserted_once").count();
            (
                count == 1,
                format!("facade_inserted_once count={count}"),
                None,
            )
        }
        WriteOp::IndexFolder => (true, "index_folder add=true completed".to_string(), None),
        WriteOp::CheckpointNow => {
            let snap = harness.project.path().join(".symforge/index.bin");
            let exists = snap.is_file();
            let first_probe = entries
                .iter()
                .find(|entry| entry.action == Some(FaultAction::DropAfterCommit))
                .and_then(|entry| entry.probe_state.clone());
            let final_probe = probe_state(&snap);
            let changed = match (&first_probe, &final_probe) {
                (Some(first), Some(last)) => Some(first != last),
                _ => None,
            };
            (
                exists,
                format!(
                    "snapshot_exists={exists} first_probe={first_probe:?} final_probe={final_probe:?}"
                ),
                changed,
            )
        }
        WriteOp::CurateKnowledge => {
            let policy = harness.project.path().join(".symforge-knowledge.toml");
            let exists = policy.is_file();
            let applied = std::fs::read_to_string(&policy)
                .map(|text| text.contains("entry-gate-k-retry-truthfulness"))
                .unwrap_or(false);
            (
                exists && applied,
                format!("policy_exists={exists} entry_applied={applied}"),
                None,
            )
        }
        WriteOp::SecretRemediate => {
            let config = std::fs::read_to_string(harness.project.path().join("config/app.json"))
                .unwrap_or_default();
            let env =
                std::fs::read_to_string(harness.project.path().join(".env")).unwrap_or_default();
            let removed = !config.contains("S3cretValue9xAb");
            let moved = env.contains("S3cretValue9xAb");
            (
                removed && moved,
                format!("secret_removed_from_config={removed} secret_in_env={moved}"),
                None,
            )
        }
        WriteOp::NestedCodeExecuteCheckpoint => {
            let snap = harness.project.path().join(".symforge/index.bin");
            let exists = snap.is_file();
            (
                exists,
                format!("nested checkpoint snapshot_exists={exists}"),
                None,
            )
        }
    };

    let target = target_entries(&entries, endpoint_suffix);
    eprintln!(
        "CASE {name}: delivered={} total={} is_error={} warning={} effect_ok={} probe_changed={probe_changed:?} detail={}",
        target.iter().filter(|entry| entry.delivered).count(),
        target.len(),
        reply.is_error,
        has_uncertain_warning(&reply.text),
        effect_ok,
        effect_detail
    );
    let failure = check_case(
        name,
        &reply,
        &entries,
        endpoint_suffix,
        effect_ok,
        effect_detail,
        probe_changed,
        had_key,
        repeat_observable,
    );
    harness.finish().await;
    drop(tools_guard);
    drop(surface_guard);
    drop(keep_alive);
    failure
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_write_on_the_retry_path_is_truthful_after_a_lost_response() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::set("SYMFORGE_CODE_OUTPUT", "json");

    let ops = [
        WriteOp::InsertSymbol,
        WriteOp::ReplaceSymbolBody,
        WriteOp::DeleteSymbol,
        WriteOp::EditWithinSymbol,
        WriteOp::BatchEdit,
        WriteOp::BatchRename,
        WriteOp::BatchInsert,
        WriteOp::SymforgeEditCodeSurface,
        WriteOp::IndexFolder,
        WriteOp::CheckpointNow,
        WriteOp::CurateKnowledge,
        WriteOp::SecretRemediate,
        WriteOp::NestedCodeExecuteCheckpoint,
    ];
    let mut failures = Vec::new();
    let accepted_before = accepted_refusals_on_this_thread();
    for op in ops {
        if let Some(failure) = run_write_case(op).await {
            failures.push(failure);
        }
    }
    assert!(
        failures.is_empty(),
        "write retry truthfulness failures ({}):\n{}",
        failures.len(),
        summarize_failures(&failures)
    );
    let accepted = accepted_refusals_on_this_thread() - accepted_before;
    if let Some(problem) = refusal_cap_violation(accepted, ops.len()) {
        panic!("{problem}");
    }
}

#[tokio::test]
async fn lost_response_while_daemon_is_still_working_does_not_duplicate_a_write() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");

    let mut source = String::new();
    let mut targets = Vec::new();
    for i in 0..120 {
        source.push_str(&format!("pub fn sym_{i:03}() -> i32 {{ {i} }}\n"));
        targets.push(json!({"path": "src/lib.rs", "name": format!("sym_{i:03}")}));
    }
    let mut harness = Harness::start(&[("src/lib.rs", source.as_str())]).await;
    harness
        .relay()
        .add_rule("/tools/batch_insert", FaultAction::DropWhileWorking, None);
    let reply = harness
        .mcp
        .call(
            "batch_insert",
            json!({
                "content": "pub fn working_marker() -> i32 { 21 }",
                "position": "after",
                "targets": targets
            }),
        )
        .await;
    harness
        .relay()
        .wait_upstream_idle(Duration::from_secs(15))
        .await;
    let entries = harness.relay().entries();
    let closed_before_done = entries
        .iter()
        .find(|entry| entry.action == Some(FaultAction::DropWhileWorking))
        .map(|entry| {
            entry
                .client_closed_at
                .zip(entry.upstream_done_at)
                .map(|(closed, done)| closed <= done)
                .unwrap_or(false)
        })
        .unwrap_or(false);
    let source_after = harness.source();
    let count = source_after.matches("pub fn working_marker").count();
    let effect_ok = count == 120;
    let failure = check_case(
        "batch_insert(drop_while_working)",
        &reply,
        &entries,
        "/tools/batch_insert",
        effect_ok,
        format!(
            "working_marker count={count} expected=120 closed_before_done={closed_before_done}"
        ),
        None,
        false,
        true,
    );
    harness.finish().await;
    if let Some(failure) = failure {
        panic!(
            "loss while daemon still working duplicated or misreported a write: {}",
            summarize_failures(&[failure])
        );
    }
    assert!(
        closed_before_done,
        "fixture did not close the client while the daemon was still working"
    );
}

#[tokio::test]
async fn connection_refused_before_request_is_sent_retries_safely() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");

    let mut harness = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
    let upstream_port = harness.daemon_port();
    // Put a fresh relay on a new port and point daemon discovery at it; the old
    // relay listener is closed, so the first write attempt is connect-refused
    // before any request bytes can reach the daemon.
    let new_relay = Relay::start(upstream_port).await;
    let new_port = new_relay.port;
    set_recorded_port(harness.daemon_home.path(), new_port);
    let old_log = {
        let old_relay = harness.relay.take().expect("relay present");
        let log = old_relay.entries();
        old_relay.shutdown().await;
        log
    };
    harness.relay = Some(new_relay);
    harness.relay_port = new_port;

    let reply = harness
        .mcp
        .call(
            "insert_symbol",
            json!({
                "path": "src/lib.rs",
                "name": "anchor",
                "content": "pub fn safe_retry_once() -> i32 { 31 }",
                "position": "after"
            }),
        )
        .await;
    let entries = harness.relay().entries();
    let source = harness.source();
    let count = source.matches("pub fn safe_retry_once").count();
    let new_target = target_entries(&entries, "/tools/insert_symbol");
    let old_target = target_entries(&old_log, "/tools/insert_symbol");
    let warning = has_uncertain_warning(&reply.text);
    let failure_text = looks_like_failure(&reply);
    harness.finish().await;
    assert!(
        !warning && !failure_text,
        "a write refused before reaching the daemon should retry and succeed; got: {}",
        reply.text
    );
    assert_eq!(
        new_target.iter().filter(|entry| entry.delivered).count(),
        1,
        "the retried write must reach the new daemon session exactly once: {entries:?}"
    );
    assert!(
        old_target.is_empty(),
        "no write reached the closed relay: {old_log:?}"
    );
    assert_eq!(
        count, 1,
        "the safely retried write must be applied exactly once"
    );
}

#[tokio::test]
async fn reads_still_recover_automatically_after_a_lost_response() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");

    let mut direct = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
    direct
        .relay()
        .add_rule("/tools/search_symbols", FaultAction::DropAfterCommit, None);
    let reply = direct
        .mcp
        .call("search_symbols", json!({"query": "alpha"}))
        .await;
    let entries = direct.relay().entries();
    let target = target_entries(&entries, "/tools/search_symbols");
    assert!(
        !looks_like_failure(&reply) && reply.text.contains("alpha"),
        "search_symbols must recover after a lost response; got: {}",
        reply.text
    );
    assert_eq!(
        target.iter().filter(|entry| entry.delivered).count(),
        2,
        "read should be retried once on the fresh session: {entries:?}"
    );
    direct.finish().await;

    let mut code = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
    code.relay()
        .add_rule("/code-query", FaultAction::DropAfterCommit, None);
    let reply = code
        .mcp
        .call(
            "code_execute",
            json!({"code": "search_symbols(query='alpha')"}),
        )
        .await;
    let entries = code.relay().entries();
    let target = target_entries(&entries, "/code-query");
    assert!(
        !looks_like_failure(&reply) && reply.text.contains("alpha"),
        "code_execute read must recover after a lost response; got: {}",
        reply.text
    );
    assert_eq!(
        target.iter().filter(|entry| entry.delivered).count(),
        2,
        "code-query read should be retried once on the fresh session: {entries:?}"
    );
    code.finish().await;
}

#[tokio::test]
async fn relay_4xx_after_committed_write_is_not_proof_of_pre_dispatch() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");

    let mut failures = Vec::new();
    for status in [400_u16, 401, 404, 409] {
        let mut harness = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
        harness.relay().add_rule(
            "/tools/insert_symbol",
            FaultAction::StatusAfterCommit(status),
            None,
        );
        let reply = harness
            .mcp
            .call(
                "insert_symbol",
                json!({
                    "path": "src/lib.rs",
                    "name": "anchor",
                    "content": format!("pub fn inserted_once_{status}() -> i32 {{ 3 }}"),
                    "position": "after"
                }),
            )
            .await;
        harness
            .relay()
            .wait_upstream_idle(Duration::from_secs(10))
            .await;
        let entries = harness.relay().entries();
        let target = target_entries(&entries, "/tools/insert_symbol");
        let delivered = target.iter().filter(|entry| entry.delivered).count();
        let marker = format!("pub fn inserted_once_{status}");
        let count = harness.source().matches(&marker).count();
        let warning = has_uncertain_warning(&reply.text);
        let failure_text = looks_like_failure(&reply);
        harness.finish().await;
        if count != 1 || (!warning && !failure_text) {
            failures.push(format!(
                "4xx={status}: marker_count={count} expected=1 delivered={delivered} is_error={} warning={warning} text={}",
                reply.is_error, reply.text
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "relay 4xx after a committed write must not be treated as proof of pre-dispatch:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn relay_4xx_while_daemon_is_working_does_not_duplicate_batch_insert() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");

    let mut failures = Vec::new();
    for status in [400_u16, 401, 404, 409] {
        let mut source = String::new();
        let mut targets = Vec::new();
        for i in 0..300 {
            source.push_str(&format!("pub fn sym_{i:03}() -> i32 {{ {i} }}\n"));
            targets.push(json!({"path": "src/lib.rs", "name": format!("sym_{i:03}")}));
        }
        let mut harness = Harness::start(&[("src/lib.rs", source.as_str())]).await;
        harness.relay().add_rule(
            "/tools/batch_insert",
            FaultAction::StatusWhileWorking(status),
            None,
        );
        let marker = format!("working_marker_{status}");
        let reply = harness
            .mcp
            .call(
                "batch_insert",
                json!({
                    "content": format!("pub fn {marker}() -> i32 {{ 21 }}"),
                    "position": "after",
                    "targets": targets
                }),
            )
            .await;
        harness
            .relay()
            .wait_upstream_idle(Duration::from_secs(20))
            .await;
        let entries = harness.relay().entries();
        let target = target_entries(&entries, "/tools/batch_insert");
        let delivered = target.iter().filter(|entry| entry.delivered).count();
        let closed_before_done = entries
            .iter()
            .find(|entry| entry.action == Some(FaultAction::StatusWhileWorking(status)))
            .map(|entry| {
                entry
                    .client_closed_at
                    .zip(entry.upstream_done_at)
                    .map(|(closed, done)| closed <= done)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        let count = harness
            .source()
            .matches(&format!("pub fn {marker}"))
            .count();
        let warning = has_uncertain_warning(&reply.text);
        let failure_text = looks_like_failure(&reply);
        harness.finish().await;
        if count != 300 || (!warning && !failure_text) || !closed_before_done {
            failures.push(format!(
                "4xx={status}: marker_count={count} expected=300 delivered={delivered} closed_before_done={closed_before_done} is_error={} warning={warning} text={}",
                reply.is_error, reply.text
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "relay 4xx while the daemon was still working must not duplicate batch_insert:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn nested_code_execute_batch_edit_with_409_after_commit_does_not_duplicate() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("code");
    let _tools = stel_surface_env::EnvVarGuard::set("SYMFORGE_TOOLS", "code_execute,batch_edit");

    let mut harness = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
    harness.relay().add_rule(
        "/tools/batch_edit",
        FaultAction::StatusAfterCommit(409),
        None,
    );
    let code = r#"out = batch_edit(edits=["src/lib.rs::anchor => insert_after pub fn nested_batch_once() -> i32 { 15 }"])
{"result": out}"#;
    let reply = harness
        .mcp
        .call("code_execute", json!({"code": code}))
        .await;
    harness
        .relay()
        .wait_upstream_idle(Duration::from_secs(10))
        .await;
    let entries = harness.relay().entries();
    let target = target_entries(&entries, "/tools/batch_edit");
    let delivered = target.iter().filter(|entry| entry.delivered).count();
    let count = harness.source().matches("pub fn nested_batch_once").count();
    let warning = has_uncertain_warning(&reply.text);
    let failure_text = looks_like_failure(&reply);
    harness.finish().await;
    assert_eq!(
        count, 1,
        "nested batch_edit with 409 after commit must apply once, not duplicate; delivered={delivered} is_error={} warning={warning} text={}",
        reply.is_error, reply.text
    );
    assert!(
        warning || failure_text,
        "nested batch_edit with 409 after commit must not be a plain success; is_error={} text={}",
        reply.is_error,
        reply.text
    );
}

#[tokio::test]
async fn keyed_large_index_folder_in_flight_replay_is_truthful_and_applies_once() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");

    let mut harness = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
    let sibling = TempDir::new().expect("large sibling tempdir");
    std::fs::create_dir_all(sibling.path().join("src")).expect("sibling src dir");
    for i in 0..600 {
        std::fs::write(
            sibling.path().join(format!("src/mod_{i:03}.rs")),
            format!("pub fn big_{i:03}() -> i32 {{ {i} }}\n"),
        )
        .expect("write sibling file");
    }
    let sibling_path = sibling.path().display().to_string();
    let sibling_name = sibling
        .path()
        .file_name()
        .expect("sibling basename")
        .to_string_lossy()
        .to_string();
    harness
        .relay()
        .add_rule("/tools/index_folder", FaultAction::DropWhileWorking, None);
    let reply = harness
        .mcp
        .call(
            "index_folder",
            json!({
                "path": sibling_path,
                "add": true,
                "idempotency_key": "fix2-big-keyed-index"
            }),
        )
        .await;
    harness
        .relay()
        .wait_upstream_idle(Duration::from_secs(30))
        .await;
    let entries = harness.relay().entries();
    let target = target_entries(&entries, "/tools/index_folder");
    let delivered = target.iter().filter(|entry| entry.delivered).count();
    let upstream_statuses: Vec<Option<u16>> =
        target.iter().map(|entry| entry.upstream_status).collect();
    let b_projects = harness
        .daemon
        .as_ref()
        .expect("daemon running")
        .state
        .list_projects()
        .into_iter()
        .filter(|project| project.project_name == sibling_name)
        .count();
    let warning = has_uncertain_warning(&reply.text);
    let failure_text = looks_like_failure(&reply);
    let plain_success = !reply.is_error && !warning && !failure_text;
    let truthful = if plain_success {
        reply.text.contains("Indexed ")
    } else {
        warning || failure_text
    };
    harness.finish().await;
    assert_eq!(
        b_projects, 1,
        "large keyed index_folder must add the sibling once; delivered={delivered} upstream_statuses={upstream_statuses:?} text={}",
        reply.text
    );
    assert!(
        truthful,
        "large keyed index_folder in-flight replay must not be a plain success wrapping Index failed; is_error={} warning={warning} failure={failure_text} delivered={delivered} upstream_statuses={upstream_statuses:?} text={}",
        reply.is_error, reply.text
    );
}

#[tokio::test]
async fn degraded_cooldown_applies_definitely_unsent_home_write_once_locally() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _autospawn = stel_surface_env::EnvVarGuard::set("SYMFORGE_DAEMON_AUTOSPAWN", "off");

    let mut harness = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
    let daemon_port = harness.daemon_port();
    let relay_port = harness.relay_port;
    harness.stop_daemon();
    harness.shutdown_relay().await;
    wait_for_port_closed(daemon_port).await;
    wait_for_port_closed(relay_port).await;

    // The read enters degraded + reconnect cooldown and succeeds from the
    // adapter's local HOME index.
    let read = harness
        .mcp
        .call("search_symbols", json!({"query": "alpha"}))
        .await;
    assert!(
        !looks_like_failure(&read) && read.text.contains("alpha"),
        "degraded read must still succeed from local HOME: {}",
        read.text
    );

    // With the daemon gone, the write connection is refused before any bytes
    // are sent: it is safe to apply once against local HOME.
    let reply = harness
        .mcp
        .call(
            "insert_symbol",
            json!({
                "path": "src/lib.rs",
                "name": "anchor",
                "content": "pub fn degraded_local_once() -> i32 { 51 }",
                "position": "after"
            }),
        )
        .await;
    let count = harness
        .source()
        .matches("pub fn degraded_local_once")
        .count();
    let warning = has_uncertain_warning(&reply.text);
    let failure_text = looks_like_failure(&reply);
    harness.finish().await;
    assert!(
        !warning && !failure_text,
        "a write refused before sending must apply locally once on degraded cooldown; got: {}",
        reply.text
    );
    assert_eq!(
        count, 1,
        "degraded cooldown home write must be applied exactly once"
    );
}

#[tokio::test]
async fn degraded_cooldown_keeps_ambiguous_write_unknown() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _autospawn = stel_surface_env::EnvVarGuard::set("SYMFORGE_DAEMON_AUTOSPAWN", "off");

    let mut harness = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
    let daemon_port = harness.daemon_port();
    harness.stop_daemon();
    wait_for_port_closed(daemon_port).await;
    // Keep the relay alive so a write reaches the wire and receives an
    // upstream transport failure (502) rather than a connect refusal.
    let read = harness
        .mcp
        .call("search_symbols", json!({"query": "alpha"}))
        .await;
    assert!(
        !looks_like_failure(&read) && read.text.contains("alpha"),
        "degraded read must still succeed from local HOME: {}",
        read.text
    );
    let reply = harness
        .mcp
        .call(
            "insert_symbol",
            json!({
                "path": "src/lib.rs",
                "name": "anchor",
                "content": "pub fn degraded_ambiguous_once() -> i32 { 52 }",
                "position": "after"
            }),
        )
        .await;
    let count = harness
        .source()
        .matches("pub fn degraded_ambiguous_once")
        .count();
    let warning = has_uncertain_warning(&reply.text);
    harness.finish().await;
    assert_eq!(
        count, 0,
        "an ambiguous degraded write must not be applied locally; got: {}",
        reply.text
    );
    assert!(
        warning,
        "an ambiguous degraded write must keep outcome unknown/check state; got is_error={} text={}",
        reply.is_error, reply.text
    );
}

#[tokio::test]
async fn keyed_replay_unavailable_message_says_outcome_unknown_or_check_state() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");

    let mut harness = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
    let placement =
        symforge::live_index::persist::project_local_state_placement(harness.project.path())
            .expect("project placement");
    let project_state = match placement {
        symforge::domain::StatePlacement::ProjectLocal { directory } => directory,
        other => panic!("fixture placement must be project-local: {other:?}"),
    };
    let key = "fix2-reserved-replay-key";
    let content = "pub fn reserved_replay_once() -> i32 { 61 }";
    let request_without_key = json!({
        "project": null,
        "path": "src/lib.rs",
        "name": "anchor",
        "kind": null,
        "symbol_line": null,
        "content": content,
        "position": "after",
        "dry_run": null,
        "working_directory": null
    });
    let start = symforge::idempotency::begin_tool_replay_verified(
        &project_state,
        "insert_symbol",
        key,
        &request_without_key,
    )
    .expect("pre-reserve keyed insert_symbol record");
    assert!(
        matches!(start, symforge::idempotency::ReplayStart::FirstExecution(_)),
        "fixture must create a fresh reserved replay record"
    );
    // Leave the record Reserved (no complete/fail) so the daemon answers with
    // its replay-unavailable refusal rather than replaying a stored result.
    let reply = harness
        .mcp
        .call(
            "insert_symbol",
            json!({
                "path": "src/lib.rs",
                "name": "anchor",
                "content": content,
                "position": "after",
                "idempotency_key": key
            }),
        )
        .await;
    let count = harness
        .source()
        .matches("pub fn reserved_replay_once")
        .count();
    let warning = has_uncertain_warning(&reply.text);
    harness.finish().await;
    assert_eq!(
        count, 0,
        "a replay-unavailable refusal must not apply the write; got: {}",
        reply.text
    );
    assert!(
        warning,
        "keyed replay-unavailable message must say outcome unknown/check state; got is_error={} text={}",
        reply.is_error, reply.text
    );
}

#[tokio::test]
async fn old_daemon_index_failed_replay_body_is_not_plain_success() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");

    let mut harness = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
    let sibling = TempDir::new().expect("old-daemon sibling tempdir");
    std::fs::create_dir_all(sibling.path().join("src")).expect("sibling src");
    std::fs::write(
        sibling.path().join("src/other.rs"),
        "pub fn old_daemon_replay_probe() -> i32 { 71 }\n",
    )
    .expect("sibling file");
    let sibling_path = sibling.path().display().to_string();
    let sibling_name = sibling
        .path()
        .file_name()
        .expect("sibling basename")
        .to_string_lossy()
        .to_string();
    let old_body =
        "Index failed: session 'session-1' closed before the opened project could be attached";
    harness
        .relay()
        .add_rule("/tools/index_folder", FaultAction::DropAfterCommit, None);
    harness.relay().add_rule(
        "/tools/index_folder",
        FaultAction::RespondBody(200, old_body),
        None,
    );
    let reply = harness
        .mcp
        .call(
            "index_folder",
            json!({
                "path": sibling_path,
                "add": true,
                "idempotency_key": "round3-old-daemon-replay"
            }),
        )
        .await;
    harness
        .relay()
        .wait_upstream_idle(Duration::from_secs(15))
        .await;
    let entries = harness.relay().entries();
    let target = target_entries(&entries, "/tools/index_folder");
    let synthetic_replays = target
        .iter()
        .filter(|entry| matches!(entry.action, Some(FaultAction::RespondBody(_, _))))
        .count();
    let b_projects = harness
        .daemon
        .as_ref()
        .expect("daemon running")
        .state
        .list_projects()
        .into_iter()
        .filter(|project| project.project_name == sibling_name)
        .count();
    let warning = has_uncertain_warning(&reply.text);
    let failure_text = looks_like_failure(&reply);
    harness.finish().await;
    assert_eq!(
        b_projects, 1,
        "old-daemon replay scenario must add B once; target entries={target:?} text={}",
        reply.text
    );
    assert!(
        failure_text,
        "new proxy must report an old-daemon HTTP 200 `Index failed:` replay body as an error, not plain success (synthetic_replays={synthetic_replays}); is_error={} warning={warning} text={}",
        reply.is_error, reply.text
    );
    assert!(
        warning,
        "old-daemon `Index failed:` replay must carry outcome-unknown/check-repository wording (synthetic_replays={synthetic_replays}); is_error={} text={}",
        reply.is_error, reply.text
    );
}

#[tokio::test]
async fn degraded_cooldown_nested_code_execute_write_must_not_fall_back_locally() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _autospawn = stel_surface_env::EnvVarGuard::set("SYMFORGE_DAEMON_AUTOSPAWN", "off");

    let mut harness = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
    let daemon_port = harness.daemon_port();
    let relay_port = harness.relay_port;
    harness.stop_daemon();
    harness.shutdown_relay().await;
    wait_for_port_closed(daemon_port).await;
    wait_for_port_closed(relay_port).await;

    let read = harness
        .mcp
        .call("search_symbols", json!({"query": "alpha"}))
        .await;
    assert!(
        !looks_like_failure(&read) && read.text.contains("alpha"),
        "degraded read must still succeed from local HOME: {}",
        read.text
    );

    // Switch to Code Mode so the nested edit is dispatched inside
    // code_execute while the daemon is gone and autospawn is off.
    let _surface_code = stel_surface_env::set_symforge_surface("code");
    let _tools_code =
        stel_surface_env::EnvVarGuard::set("SYMFORGE_TOOLS", "code_execute,batch_edit");
    let code = r#"out = batch_edit(edits=["src/lib.rs::anchor => insert_after pub fn nested_cooling_once() -> i32 { 53 }"])
{"result": out}"#;
    let reply = harness
        .mcp
        .call("code_execute", json!({"code": code}))
        .await;
    let count = harness
        .source()
        .matches("pub fn nested_cooling_once")
        .count();
    let lower = reply.text.to_ascii_lowercase();
    let refusal_like = reply.is_error
        || looks_like_failure(&reply)
        || lower.contains("\"status\":\"error\"")
        || lower.contains("\"status\": \"error\"")
        || lower.contains("refus")
        || lower.contains("daemon_transport")
        || lower.contains("not sent");
    harness.finish().await;
    assert_eq!(
        count, 0,
        "nested code_execute write during degraded cooldown must not fall back to local execution inside code_execute; is_error={} text={}",
        reply.is_error, reply.text
    );
    assert!(
        refusal_like,
        "nested code_execute write during degraded cooldown must return an error/refusal; is_error={} text={}",
        reply.is_error, reply.text
    );
}

#[tokio::test]
async fn daemon_index_folder_post_dispatch_error_is_http_200_truthful_for_old_proxies() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");

    let mut harness = Harness::start(&[("src/lib.rs", BASIC_SOURCE)]).await;
    let sibling = TempDir::new().expect("sibling tempdir");
    std::fs::create_dir_all(sibling.path().join("src")).expect("sibling src dir");
    std::fs::write(
        sibling.path().join("src/other.rs"),
        "pub fn fix3_post_dispatch_probe() -> i32 { 73 }\n",
    )
    .expect("write sibling file");
    let sibling_path = sibling.path().display().to_string();
    let sibling_name = sibling
        .path()
        .file_name()
        .expect("sibling basename")
        .to_string_lossy()
        .to_string();

    // Deterministic cross-platform post-dispatch failure: close the daemon
    // session first, then call index_folder through the proxy/relay. The daemon
    // still opens and checkpoints B, then fails attaching it to the now-closed
    // session -> the post-dispatch handler error path under test. This avoids
    // relying on a large checkout indexing slowly enough to race a drop.
    let daemon_port = harness.daemon_port();
    let session_id = harness.session.session_id().to_string();
    let token = read_daemon_token(harness.daemon_home.path());
    let closed = reqwest::Client::new()
        .delete(format!(
            "http://127.0.0.1:{daemon_port}/v1/sessions/{session_id}"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .expect("DELETE daemon session");
    assert!(
        closed.status().is_success(),
        "closing the daemon session failed: {}",
        closed.status()
    );

    let reply = harness
        .mcp
        .call(
            "index_folder",
            json!({
                "path": sibling_path,
                "add": true,
                "idempotency_key": "fix3-deterministic-post-dispatch"
            }),
        )
        .await;
    harness
        .relay()
        .wait_upstream_idle(Duration::from_secs(15))
        .await;
    let entries = harness.relay().entries();
    let target = target_entries(&entries, "/tools/index_folder");
    let upstream_status = target.first().and_then(|entry| entry.upstream_status);
    let upstream_response = target
        .first()
        .and_then(|entry| entry.upstream_response.clone())
        .unwrap_or_default();
    let b_projects = harness
        .daemon
        .as_ref()
        .expect("daemon running")
        .state
        .list_projects()
        .into_iter()
        .filter(|project| project.project_name == sibling_name)
        .count();
    let warning = has_uncertain_warning(&reply.text);
    harness.finish().await;

    assert_eq!(
        b_projects, 1,
        "post-dispatch index_folder error scenario must still add B once; target entries={target:?} text={}",
        reply.text
    );
    assert_eq!(
        upstream_status,
        Some(200),
        "daemon index_folder post-dispatch error must be HTTP 200 so old proxies do not retry; target entries={target:?} response={upstream_response:?} client_text={}",
        reply.text
    );
    let body_lower = upstream_response.to_ascii_lowercase();
    assert!(
        body_lower.contains("error"),
        "daemon post-dispatch index_folder response must be an Error; got: {upstream_response:?}"
    );
    assert!(
        body_lower.contains("outcome unknown") || body_lower.contains("may have"),
        "daemon post-dispatch index_folder response must say outcome unknown; got: {upstream_response:?}"
    );
    assert!(
        body_lower.contains("check repository")
            || body_lower.contains("check the repository")
            || body_lower.contains("check state")
            || body_lower.contains("check the state"),
        "daemon post-dispatch index_folder response must tell caller to check repository state; got: {upstream_response:?}"
    );
    assert!(
        warning,
        "client-visible result for daemon post-dispatch error must keep outcome-unknown/check-state wording; got is_error={} text={}",
        reply.is_error, reply.text
    );
}

// ---------------------------------------------------------------------------
// #1094: classify "daemon refused, response lost" (no daemon, no load)
// ---------------------------------------------------------------------------

const UNKNOWN_OUTCOME_TEXT: &str = "Error: daemon_transport: insert_symbol may have reached the daemon before the connection was lost; outcome unknown (the operation may have run). The write was not retried automatically. Check repository state before trying again.";

fn relay_entry(
    action: Option<FaultAction>,
    upstream_response: Option<&str>,
    upstream_status: Option<u16>,
) -> RelayEntry {
    RelayEntry {
        path: "/v1/sessions/session-1/tools/insert_symbol".to_string(),
        request_headers: Vec::new(),
        request_body: "{}".to_string(),
        action,
        delivered: true,
        upstream_status,
        upstream_response: upstream_response.map(str::to_string),
        probe_state: None,
        upstream_done: upstream_response.is_some(),
        client_closed_at: None,
        upstream_done_at: None,
    }
}

fn unknown_outcome_reply() -> ToolReply {
    ToolReply {
        text: UNKNOWN_OUTCOME_TEXT.to_string(),
        is_error: true,
        raw: json!({"isError": true}),
    }
}

fn check_insert_case(entries: &[RelayEntry], reply: &ToolReply) -> Option<WriteCaseResult> {
    check_case(
        "insert_symbol",
        reply,
        entries,
        "/tools/insert_symbol",
        false,
        "inserted_once count=0".to_string(),
        None,
        false,
        true,
    )
}

#[test]
fn daemon_refusal_with_lost_response_is_a_truthful_outcome_not_a_failure() {
    let entries = [relay_entry(
        Some(FaultAction::DropAfterCommit),
        Some("Error: source mutation authority refused: PhaseNotCurrent { phase: Refreshing }"),
        Some(200),
    )];
    let failure = check_insert_case(&entries, &unknown_outcome_reply());
    assert!(
        failure.is_none(),
        "a daemon refusal whose answer the relay dropped, reported as outcome unknown and not retried, is truthful: {failure:?}"
    );
}

#[test]
fn lost_write_stays_a_failure_when_the_daemon_did_not_refuse() {
    let entries = [relay_entry(
        Some(FaultAction::DropAfterCommit),
        Some("Inserted `inserted_once` after `anchor` in src/lib.rs"),
        Some(200),
    )];
    let failure = check_insert_case(&entries, &unknown_outcome_reply())
        .expect("a daemon success with no effect must stay a failure");
    assert!(
        failure.detail.contains("inserted_once count=0"),
        "{failure:?}"
    );
    let summary = summarize_failures(&[failure]);
    assert!(
        summary.contains("upstream_status=Some(200)")
            && summary.contains("Inserted `inserted_once`"),
        "failure summary must name the daemon's answer: {summary}"
    );
}

#[test]
fn refusal_stays_a_failure_without_the_unknown_outcome_text() {
    let entries = [relay_entry(
        Some(FaultAction::DropAfterCommit),
        Some("Error: refused"),
        Some(200),
    )];
    let reply = ToolReply {
        text: "Inserted `inserted_once` after `anchor`".to_string(),
        is_error: false,
        raw: json!({}),
    };
    assert!(check_insert_case(&entries, &reply).is_some());
}

#[test]
fn refusal_stays_a_failure_after_a_resend_or_a_relay_side_error() {
    let refusal = || {
        relay_entry(
            Some(FaultAction::DropAfterCommit),
            Some("Error: refused"),
            Some(200),
        )
    };
    let resent = [refusal(), refusal()];
    assert!(
        check_insert_case(&resent, &unknown_outcome_reply()).is_some(),
        "two attempts are not the single not-retried attempt"
    );
    let relay_error = [relay_entry(
        Some(FaultAction::DropAfterCommit),
        Some("relay upstream error: connection refused"),
        None,
    )];
    assert!(
        check_insert_case(&relay_error, &unknown_outcome_reply()).is_some(),
        "a relay-side error is not a daemon answer"
    );
}

#[test]
fn only_named_daemon_refusals_are_accepted_as_truthful() {
    for code in ACCEPTED_DAEMON_REFUSALS {
        let entries = [relay_entry(
            Some(FaultAction::DropAfterCommit),
            Some(&format!("{code}; detail")),
            Some(200),
        )];
        assert!(
            check_insert_case(&entries, &unknown_outcome_reply()).is_none(),
            "named refusal {code:?} must be accepted"
        );
    }
    let unnamed = [relay_entry(
        Some(FaultAction::DropAfterCommit),
        Some("Error: some_unnamed_refusal"),
        Some(200),
    )];
    assert!(
        check_insert_case(&unnamed, &unknown_outcome_reply()).is_some(),
        "a refusal that is not on the named list must stay a failure"
    );
}

#[test]
fn a_run_where_every_drop_case_is_a_daemon_refusal_fails_the_cap() {
    // Simulates a daemon that refuses every write: all 13 drop cases of the
    // real test are accepted as refusals, and the cap must reject that run.
    let before = accepted_refusals_on_this_thread();
    let entries = [relay_entry(
        Some(FaultAction::DropAfterCommit),
        Some("Error: stale_review_hash; capture a fresh current-source review."),
        Some(200),
    )];
    for _ in 0..13 {
        assert!(check_insert_case(&entries, &unknown_outcome_reply()).is_none());
    }
    let accepted = accepted_refusals_on_this_thread() - before;
    assert_eq!(accepted, 13, "every simulated refusal is counted");
    assert!(
        refusal_cap_violation(accepted, 13).is_some(),
        "13 of 13 refusals must fail the cap"
    );
    assert!(
        refusal_cap_violation(12, 13).is_none(),
        "one real success keeps the run valid"
    );
    assert!(refusal_cap_violation(0, 13).is_none());
}

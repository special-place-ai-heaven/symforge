//! Small stdio MCP client used by confirmation prompt tests.
//!
//! It speaks the real rmcp stdio transport over an in-memory duplex stream,
//! supporting both the legacy `initialize` handshake and the modern
//! discover-first `2026-07-28` protocol with inline `input_required` results.
#![allow(dead_code)]

use std::time::Duration;

use serde_json::{Value, json};
use symforge::protocol::SymForgeServer;
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};

pub const LEGACY_VERSION: &str = "2025-11-25";
pub const MODERN_VERSION: &str = "2026-07-28";

pub type PromptCallback = Box<dyn FnMut(&Value) + Send>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Legacy,
    Modern,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Modern => "modern",
        }
    }
}

pub fn form_capabilities() -> Value {
    json!({"elicitation": {"form": {}}})
}

pub fn modern_meta(capabilities: &Value) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_VERSION,
        "io.modelcontextprotocol/clientCapabilities": capabilities,
        "io.modelcontextprotocol/clientInfo": {
            "name": "confirmation-name-test",
            "version": "0.1.0"
        }
    })
}

pub struct StdioClient {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
    server: tokio::task::JoinHandle<()>,
    next_id: u64,
    modern: bool,
    capabilities: Value,
    prompt_action: &'static str,
    on_prompt: Option<PromptCallback>,
    pub server_requests: Vec<Value>,
}

impl StdioClient {
    pub async fn connect(
        server: SymForgeServer,
        mode: Mode,
        capabilities: Value,
        prompt_action: &'static str,
        on_prompt: Option<PromptCallback>,
    ) -> Self {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let service = rmcp::serve_server(server, server_io).await.unwrap();
            service.waiting().await.unwrap();
        });
        let (reader, writer) = tokio::io::split(client_io);
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            server: server_task,
            next_id: 1,
            modern: matches!(mode, Mode::Modern),
            capabilities,
            prompt_action,
            on_prompt,
            server_requests: Vec::new(),
        };
        match mode {
            Mode::Legacy => {
                let init = client
                    .request_with_params(
                        "initialize",
                        json!({
                            "protocolVersion": LEGACY_VERSION,
                            "capabilities": client.capabilities.clone(),
                            "clientInfo": {"name": "confirmation-name-test", "version": "0.1.0"}
                        }),
                        false,
                    )
                    .await;
                assert_eq!(init["protocolVersion"], LEGACY_VERSION, "{init}");
                client
                    .write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                    .await;
            }
            Mode::Modern => {
                let meta = modern_meta(&client.capabilities);
                let discover = client
                    .request_with_params("server/discover", json!({"_meta": meta}), false)
                    .await;
                assert!(discover.is_object(), "{discover}");
            }
        }
        client
    }

    async fn write(&mut self, message: Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .expect("write MCP message");
        self.writer.flush().await.expect("flush MCP message");
    }

    async fn handle_server_request(&mut self, message: &Value) {
        self.server_requests.push(message.clone());
        let method = message["method"].as_str().unwrap_or_default();
        let result = if method == "elicitation/create" || method == "elicitation/elicit" {
            if let Some(callback) = self.on_prompt.as_mut() {
                callback(message);
            }
            let mut result = json!({"action": self.prompt_action});
            if self.prompt_action == "accept" {
                result["content"] = json!({});
            }
            result
        } else {
            json!({})
        };
        self.write(json!({"jsonrpc": "2.0", "id": message["id"].clone(), "result": result}))
            .await;
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Value {
        let modern_meta = self.modern && method != "server/discover" && method != "initialize";
        self.request_with_params(method, params, modern_meta).await
    }

    async fn request_with_params(
        &mut self,
        method: &str,
        mut params: Value,
        add_modern_meta: bool,
    ) -> Value {
        if add_modern_meta {
            params["_meta"] = modern_meta(&self.capabilities);
        }
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
        loop {
            let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
                .await
                .unwrap_or_else(|_| panic!("MCP {method} response timed out"))
                .expect("read MCP response")
                .expect("MCP stdout closed before response");
            let message: Value = serde_json::from_str(&line).expect("parse MCP JSON line");
            if message.get("method").is_some() && message.get("id").is_some() {
                self.handle_server_request(&message).await;
                continue;
            }
            if message.get("id") == Some(&json!(id)) {
                assert!(
                    message["error"].is_null(),
                    "MCP {method} returned JSON-RPC error: {message}"
                );
                return message["result"].clone();
            }
            assert!(
                message.get("method").is_some(),
                "unexpected MCP message while waiting for {method} id {id}: {message}"
            );
        }
    }

    pub async fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
        retry: Option<(&str, Value)>,
    ) -> Value {
        let mut params = json!({"name": name, "arguments": arguments});
        if let Some((request_state, input_responses)) = retry {
            params["requestState"] = json!(request_state);
            params["inputResponses"] = input_responses;
        }
        self.request("tools/call", params).await
    }

    pub fn legacy_prompt_messages(&self) -> Vec<String> {
        self.server_requests
            .iter()
            .filter(|request| {
                matches!(
                    request["method"].as_str(),
                    Some("elicitation/create" | "elicitation/elicit")
                )
            })
            .filter_map(|request| request["params"]["message"].as_str().map(str::to_owned))
            .collect()
    }

    pub async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        drop(self.writer);
        drop(self.lines);
        self.server.await.expect("MCP stdio server task");
    }
}

/// Return `(requestState, message)` from a modern `input_required` result.
pub fn input_required_parts(result: &Value) -> Option<(String, String)> {
    if result["resultType"] != "input_required" {
        return None;
    }
    let message = result["inputRequests"]["confirm"]["params"]["message"]
        .as_str()?
        .to_owned();
    let state = result["requestState"].as_str()?.to_owned();
    Some((state, message))
}

pub fn result_text(result: &Value) -> &str {
    result["content"]
        .as_array()
        .and_then(|blocks| blocks.first())
        .and_then(|block| block["text"].as_str())
        .unwrap_or_else(|| panic!("MCP tool result has no text content: {result}"))
}

pub fn is_error(result: &Value) -> bool {
    result["isError"].as_bool() == Some(true)
}

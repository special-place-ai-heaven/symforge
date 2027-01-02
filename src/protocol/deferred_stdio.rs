//! The stdio front handler: answers the MCP handshake before the project
//! runtime exists.
//!
//! The stdio adapter used to open its daemon session (or build its local index)
//! before the transport came up, so `initialize` sat unread until the project
//! was loaded. On a large repository that is minutes, far past a harness's
//! connect timeout, and the server was reported failed. This handler goes onto
//! the transport first. Its static surfaces (`initialize`, `discover`, and the
//! tool/resource/prompt lists) come from a shell [`SymForgeServer`], whose list
//! surfaces are the same static code the real server runs. Everything that
//! touches a project goes to the real server once the startup task publishes
//! it.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, GetPromptRequestParams,
    GetPromptResponse, ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult,
    ListToolsResult, PaginatedRequestParams, ProgressNotificationParam, ProtocolVersion,
    ReadResourceRequestParams, ReadResourceResponse, ServerConfig,
};
use rmcp::service::{NotificationContext, RequestContext};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use tokio::sync::watch;

use super::SymForgeServer;
use super::format::INDEXING_IN_PROGRESS;
use super::result_status::{
    OutcomeClass, PROJECT_EVIDENCE_META_KEY, ResultStatus, attach_project_evidence_meta,
};

/// How long a request waits server-side for the project to become ready
/// before answering not-ready. Kept below common harness tool timeouts.
pub const TOOL_READINESS_WAIT: Duration = Duration::ZERO;
/// How often a waiting call re-checks readiness when nothing was published.
const READINESS_POLL: Duration = Duration::from_millis(500);
/// How often a waiting call that carried a progress token reports progress.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

/// How far the stdio startup task has got.
#[derive(Clone)]
pub enum StdioStartup {
    /// The project runtime is still being opened or built.
    Starting,
    /// The runtime exists; every request goes to it.
    Ready(Arc<SymForgeServer>),
    /// Startup failed; nothing will become ready in this process.
    Failed(Arc<str>),
}

/// Held by the startup task. If the task ends while the front still says
/// `Starting`, by a panic or by an exit that published nothing, dropping this
/// publishes a failure, so waiting requests end instead of waiting for a
/// runtime that is never coming. The second field is the shutdown signal: a
/// task that stopped because the client left has no failure to report.
pub struct StartupGuard(
    pub Arc<watch::Sender<StdioStartup>>,
    pub watch::Receiver<bool>,
);

impl Drop for StartupGuard {
    fn drop(&mut self) {
        if *self.1.borrow() {
            return;
        }
        self.0.send_if_modified(|state| {
            let starting = matches!(state, StdioStartup::Starting);
            if starting {
                *state = StdioStartup::Failed(
                    "the startup task stopped before the project runtime came up. This is a \
                     symforge bug; a panic message, if there was one, is on symforge's stderr"
                        .into(),
                );
            }
            starting
        });
    }
}

#[derive(Clone)]
pub struct DeferredStdioServer {
    /// Serves only the static surfaces. It is never bound to a project and
    /// never runs a tool.
    shell: Arc<SymForgeServer>,
    project_root: Arc<str>,
    project_name: Arc<str>,
    /// When this process began opening the project: the only clock the
    /// not-ready answers report, because it is the only one observed here.
    opened_at: Instant,
    readiness_wait: Duration,
    startup: watch::Receiver<StdioStartup>,
    /// Set once a probe saw the runtime's index ready; later calls dispatch
    /// without probing first.
    index_seen_ready: Arc<std::sync::atomic::AtomicBool>,
}

impl DeferredStdioServer {
    /// A front handler for `project_root`, plus the sender the startup task
    /// publishes the real server (or its failure) through.
    pub fn new(project_root: &Path) -> (Self, watch::Sender<StdioStartup>) {
        let (sender, startup) = watch::channel(StdioStartup::Starting);
        let shell = SymForgeServer::new(
            crate::live_index::LiveIndex::empty(),
            "project".to_string(),
            Arc::new(Mutex::new(crate::watcher::WatcherInfo::default())),
            None,
            None,
        );
        let project_name = project_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| project_root.display().to_string());
        let front = Self {
            shell: Arc::new(shell),
            project_root: dunce::simplified(project_root).display().to_string().into(),
            project_name: project_name.into(),
            opened_at: Instant::now(),
            readiness_wait: TOOL_READINESS_WAIT,
            startup,
            index_seen_ready: Arc::default(),
        };
        (front, sender)
    }

    #[cfg(test)]
    fn with_readiness_wait(mut self, wait: Duration) -> Self {
        self.readiness_wait = wait;
        self
    }

    /// The initial-indexing notice with the one progress figure observed here.
    fn indexing_line(&self) -> String {
        format!(
            "symforge: {}: {INDEXING_IN_PROGRESS}. {}s since this symforge process began \
             opening it.",
            self.project_name,
            self.opened_at.elapsed().as_secs()
        )
    }

    fn not_ready_text(&self, waited: Duration) -> String {
        let delay = if self.readiness_wait.is_zero() {
            String::new()
        } else {
            format!("waited {}s and ", waited.as_secs())
        };
        format!(
            "Index is loading... {} This call {delay}was not executed. Check status for progress and \
             retry the same call. This is not an empty result.",
            self.indexing_line()
        )
    }

    fn failed_text(&self, reason: &str) -> String {
        format!(
            "Error: symforge failed to start for {}: {reason}",
            self.project_root
        )
    }

    fn not_ready_result(&self, waited: Duration) -> CallToolResponse {
        front_answer(
            ResultStatus::new(OutcomeClass::InternalFailure)
                .into_call_tool_result(self.not_ready_text(waited)),
        )
    }

    /// Checked here only until the real server exists; it then checks itself,
    /// knowing which daemon it is connected to.
    async fn stale_connector_refusal(&self) -> Option<String> {
        if matches!(*self.startup.borrow(), StdioStartup::Ready(_)) {
            return None;
        }
        super::stale_connector::refusal(None).await
    }

    /// The real server for a resource read or prompt, waiting for it as a
    /// tool call does. Still starting after the wait is an explicit,
    /// retryable not-ready error.
    async fn ready_server(&self) -> Result<Arc<SymForgeServer>, ErrorData> {
        if let Some(refusal) = self.stale_connector_refusal().await {
            return Err(ErrorData::internal_error(refusal, None));
        }
        let started = Instant::now();
        let mut startup = self.startup.clone();
        let _ = tokio::time::timeout(
            self.readiness_wait,
            startup.wait_for(|state| !matches!(state, StdioStartup::Starting)),
        )
        .await;
        let phase = self.startup.borrow().clone();
        match phase {
            StdioStartup::Ready(server) => Ok(server),
            StdioStartup::Failed(reason) => {
                Err(ErrorData::internal_error(self.failed_text(&reason), None))
            }
            StdioStartup::Starting => {
                let waited = started.elapsed();
                Err(ErrorData::internal_error(
                    self.not_ready_text(waited),
                    Some(serde_json::json!({
                        "retryable": true,
                        "waited_ms": waited.as_millis() as u64,
                    })),
                ))
            }
        }
    }
}

impl DeferredStdioServer {
    /// The tool-call answer before structured output is attached.
    async fn answer_tool_call(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // An off-surface or unknown tool is refused the way the real server
        // refuses it, ready or not: its router is the shell's.
        super::surface_probe::enforce_compact_surface(request.name.as_ref())?;
        if !self.shell.tool_router.has_route(request.name.as_ref()) {
            let tools = self.shell.tool_router.list_all();
            let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
            let message = match super::tool_contract::did_you_mean(request.name.as_ref(), &names) {
                Some(near) => format!("tool '{}' not found; did you mean '{near}'?", request.name),
                None => "tool not found".to_owned(),
            };
            return Err(ErrorData::invalid_params(message, None));
        }
        let diagnostic = matches!(
            request.name.as_ref(),
            "status" | "health" | "health_compact"
        );
        let args = request.arguments.as_ref();
        let routed = match request.name.as_ref() {
            "code_execute" => true,
            "index_folder" => {
                args.and_then(|a| a.get("add"))
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
            }
            "symforge_edit" => args
                .and_then(|a| a.get("project"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|p| !p.trim().is_empty()),
            _ => false,
        };
        let started = Instant::now();
        let progress_token = context.meta.get_progress_token();
        let mut next_progress = started;
        let mut startup = self.startup.clone();
        let mut refusal = None;
        loop {
            let phase = startup.borrow_and_update().clone();
            match phase {
                StdioStartup::Failed(reason) => {
                    return Ok(front_answer(
                        ResultStatus::new(OutcomeClass::InternalFailure)
                            .into_call_tool_result(self.failed_text(&reason)),
                    ));
                }
                StdioStartup::Starting if diagnostic => {
                    let text = format!(
                        "{}\nProject root: {}\nIf a tool reports loading, retry the same call shortly.",
                        self.indexing_line(),
                        self.project_root,
                    );
                    return Ok(front_answer(CallToolResult::success(vec![
                        ContentBlock::text(text),
                    ])));
                }
                StdioStartup::Starting => {}
                StdioStartup::Ready(server)
                    if diagnostic
                        || request.name.as_ref() == "code_search"
                        || (routed && server.daemon_client.is_some()) =>
                {
                    let mut response = server.call_tool(request, context).await?;
                    if diagnostic
                        && let CallToolResponse::Complete(result) = &mut response
                        && reports_loading(result)
                    {
                        result
                            .content
                            .insert(0, ContentBlock::text(self.indexing_line()));
                    }
                    return Ok(response);
                }
                StdioStartup::Ready(server) => {
                    let seen_ready = self.index_seen_ready.load(Ordering::Acquire);
                    if seen_ready || !index_loading(&server, &context).await {
                        self.index_seen_ready.store(true, Ordering::Release);
                        let response = server.call_tool(request.clone(), context.clone()).await?;
                        // A plain guard refusal after the index was seen ready: a
                        // later load, such as a retry, is in flight. Such tools
                        // record nothing, so retrying through dispatch is safe.
                        // The refusal is kept: it can be about another project
                        // than the one this front opened.
                        if !is_loading_refusal(&response) {
                            return Ok(response);
                        }
                        refusal = Some(response);
                    }
                }
            }

            let waited = started.elapsed();
            if waited >= self.readiness_wait {
                return Ok(refusal.unwrap_or_else(|| self.not_ready_result(waited)));
            }
            if let Some(token) = &progress_token
                && Instant::now() >= next_progress
            {
                let progress = ProgressNotificationParam::new(token.clone(), waited.as_secs_f64())
                    .with_message(self.indexing_line());
                let _ = context.peer.notify_progress(progress).await;
                next_progress = Instant::now() + PROGRESS_INTERVAL;
            }
            let pause = READINESS_POLL.min(self.readiness_wait - waited);
            tokio::select! {
                _ = context.ct.cancelled() => return Ok(self.not_ready_result(started.elapsed())),
                changed = startup.changed() => {
                    // A dropped sender publishes nothing more; keep polling.
                    if changed.is_err() {
                        tokio::time::sleep(pause).await;
                    }
                }
                _ = tokio::time::sleep(pause) => {}
            }
        }
    }
}

/// An answer the front built itself. No project is bound behind it yet, so it
/// carries the explicit evidence-unavailable marker every tool result must
/// carry (FR-319) rather than no evidence at all.
fn front_answer(mut result: CallToolResult) -> CallToolResponse {
    attach_project_evidence_meta(&mut result.meta);
    CallToolResponse::Complete(result)
}

/// A loading-guard refusal. Every guard returns it before its tool body
/// runs, so the call can be repeated without repeating any effect.
fn is_loading_refusal(response: &CallToolResponse) -> bool {
    let CallToolResponse::Complete(result) = response else {
        return false;
    };
    crate::protocol::result_status::observed_outcome_class(result.meta.as_ref())
        == Some(OutcomeClass::InternalFailure)
        && reports_loading(result)
}

/// Whether the runtime's index is still loading, asked through `status`. It
/// answers while loading and records nothing, so a call waits here without
/// ever dispatching a tool whose loading refusal would still be recorded: the
/// `symforge` facade writes a ledger row for every call, and its refusal is
/// wrapped in an envelope no text check can see. An unanswerable probe says
/// not loading, and the tool itself then answers.
async fn index_loading(server: &SymForgeServer, context: &RequestContext<RoleServer>) -> bool {
    match server
        .call_tool(CallToolRequestParams::new("status"), context.clone())
        .await
    {
        Ok(CallToolResponse::Complete(result)) => reports_loading(&result),
        _ => false,
    }
}

/// Whether the project evidence the server attached observed a loading index.
/// A bounded checkout-open wait returns a real pending disposition that names
/// the project with a synthetic `load_source: "pending"` receipt; it is a
/// completed tool answer, not the index-loading guard this front retries.
fn reports_loading(result: &CallToolResult) -> bool {
    let Some(evidence) = result
        .meta
        .as_ref()
        .and_then(|meta| meta.0.get(PROJECT_EVIDENCE_META_KEY))
    else {
        return false;
    };
    if evidence.get("load_source").and_then(|value| value.as_str()) == Some("pending") {
        return false;
    }
    evidence.get("index_state").and_then(|state| state.as_str()) == Some("Loading")
}

impl ServerHandler for DeferredStdioServer {
    fn get_info(&self) -> ServerConfig {
        self.shell.get_info()
    }

    fn supported_protocol_versions(&self) -> std::borrow::Cow<'static, [ProtocolVersion]> {
        self.shell.supported_protocol_versions()
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.shell.list_tools(request, context).await
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        self.shell.list_resources(request, context).await
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        self.shell.list_resource_templates(request, context).await
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        self.shell.list_prompts(request, context).await
    }

    async fn list_skills(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListSkillsResult, ErrorData> {
        self.shell.list_skills(request, context).await
    }

    async fn get_skill(
        &self,
        request: rmcp::model::GetSkillRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetSkillResult, ErrorData> {
        self.shell.get_skill(request, context).await
    }

    async fn read_resource_directory(
        &self,
        request: rmcp::model::ReadResourceDirectoryRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ReadResourceDirectoryResult, ErrorData> {
        self.shell.read_resource_directory(request, context).await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Front answers (`status` while starting) get the same structured
        // output a runtime answer gets; the helper leaves a runtime answer as is.
        let _open_call = super::stale_connector::OpenCall::begin();
        if let Some(refusal) = self.stale_connector_refusal().await {
            return Ok(super::stale_connector_answer(refusal));
        }
        let tool = request.name.clone();
        let version = context.protocol_version();
        let mut response = self.answer_tool_call(request, context).await?;
        super::attach_structured_output(tool.as_ref(), version.as_ref(), &mut response);
        Ok(response)
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if request.uri.starts_with(super::skills::SKILL_URI_PREFIX) {
            return self.shell.read_resource(request, context).await;
        }
        self.ready_server()
            .await?
            .read_resource(request, context)
            .await
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        self.ready_server()
            .await?
            .get_prompt(request, context)
            .await
    }

    /// Ask for client roots immediately; bind once the runtime exists.
    ///
    /// Previously this waited for [`StdioStartup::Ready`] before forwarding
    /// `notifications/initialized`, so `roots/list` sat behind daemon session
    /// open / index load (3.5–5s). The ask now runs at once; the bind still
    /// applies on the real server when it is Ready. Tool calls continue to wait
    /// honestly for readiness via [`Self::ready_server`] / the call_tool path.
    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        let mut startup = self.startup.clone();
        tokio::spawn(async move {
            // Fast path: runtime already up — identical to today's forward.
            // Clone out of the watch Ref before any `.await` so the future stays Send.
            let already = startup.borrow().clone();
            if let StdioStartup::Ready(server) = already {
                server.on_initialized(context).await;
                return;
            }

            // Runtime still starting: solicit roots now, in parallel with
            // waiting for the runtime, so session open / index load cannot
            // delay the client's roots/list. Bind when both are done.
            let roots_ask = SymForgeServer::fetch_client_root_uris(&context.peer);
            let runtime = async {
                match startup
                    .wait_for(|state| !matches!(state, StdioStartup::Starting))
                    .await
                {
                    // Clone StdioStartup out of the watch Ref before any later
                    // `.await` so the spawned future stays Send.
                    Ok(state) => Some(state.clone()),
                    Err(_) => None,
                }
            };
            let (uris, phase) = tokio::join!(roots_ask, runtime);
            let Some(StdioStartup::Ready(server)) = phase else {
                return;
            };
            tracing::info!("client initialized");
            server.apply_prefetched_client_roots(uris).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    struct Client {
        lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        /// Notifications that arrived while waiting for a reply.
        notifications: Vec<Value>,
    }

    impl Client {
        async fn send(&mut self, message: Value) {
            let mut line = message.to_string();
            line.push('\n');
            self.writer.write_all(line.as_bytes()).await.unwrap();
        }

        async fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
                .await;
            loop {
                let line = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    self.lines.next_line(),
                )
                .await
                .expect("the front handler answers within its readiness wait")
                .unwrap()
                .expect("an open transport");
                let message: Value = serde_json::from_str(&line).unwrap();
                if message.get("id").is_none() {
                    self.notifications.push(message);
                    continue;
                }
                assert_eq!(
                    message["id"],
                    json!(id),
                    "reply to the request just sent: {message}"
                );
                return message;
            }
        }

        async fn initialize(&mut self) {
            let init = self
                .request(
                    1,
                    "initialize",
                    json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "clientInfo": {"name": "deferred-stdio-test", "version": "0"}
                    }),
                )
                .await;
            assert_eq!(init["result"]["serverInfo"]["name"], json!("symforge"));
            self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                .await;
        }

        async fn call(&mut self, id: u64, name: &str, meta: Option<Value>) -> Value {
            self.call_with(id, name, json!({}), meta).await
        }

        async fn call_with(
            &mut self,
            id: u64,
            name: &str,
            arguments: Value,
            meta: Option<Value>,
        ) -> Value {
            let mut params = json!({"name": name, "arguments": arguments});
            if let Some(meta) = meta {
                params["_meta"] = meta;
            }
            self.request(id, "tools/call", params).await
        }
    }

    fn connect<H: ServerHandler>(handler: H) -> Client {
        let (client, server) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let service = rmcp::serve_server(handler, tokio::io::split(server)).await?;
            service.waiting().await?;
            anyhow::Ok(())
        });
        let (reader, writer) = tokio::io::split(client);
        Client {
            lines: BufReader::new(reader).lines(),
            writer,
            notifications: Vec::new(),
        }
    }

    fn tool_text(reply: &Value) -> &str {
        reply["result"]["content"][0]["text"].as_str().unwrap()
    }

    fn outcome_class(reply: &Value) -> &Value {
        &reply["result"]["_meta"]["symforge/result_status"]["outcome_class"]
    }

    fn server_with(index: crate::live_index::SharedIndex) -> Arc<SymForgeServer> {
        Arc::new(SymForgeServer::new(
            index,
            "project".to_string(),
            Arc::new(Mutex::new(crate::watcher::WatcherInfo::default())),
            None,
            None,
        ))
    }

    fn loading_server() -> Arc<SymForgeServer> {
        let index = crate::live_index::LiveIndex::empty();
        index.mark_bootstrap_loading();
        server_with(index)
    }

    #[tokio::test]
    async fn standalone_discovers_indexing_but_waits_before_retargeting_while_loading() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("code"),
        );
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        startup.send_replace(StdioStartup::Ready(loading_server()));
        let mut client = connect(front.with_readiness_wait(Duration::ZERO));
        client.initialize().await;

        let discovery = client
            .call_with(2, "code_search", json!({"query": "reindex"}), None)
            .await;
        assert!(
            tool_text(&discovery).contains("index_folder"),
            "{discovery}"
        );
        let other = tempfile::tempdir().unwrap();
        let path = serde_json::to_string(other.path()).unwrap();
        let code = format!("index_folder(path={path})");
        let pending = client
            .call_with(3, "code_execute", json!({"code": code}), None)
            .await;
        assert!(
            tool_text(&pending).starts_with("Index is loading"),
            "{pending}"
        );
        let status = client.call(4, "status", None).await;
        assert!(
            tool_text(&status).contains(INDEXING_IN_PROGRESS),
            "{status}"
        );
    }

    #[test]
    fn loading_refusal_requires_typed_failure_and_loading_evidence() {
        fn response(outcome: OutcomeClass, index_state: Option<&str>) -> CallToolResponse {
            let mut result =
                ResultStatus::new(outcome).into_call_tool_result("Index is loading... source text");
            let mut meta = result.meta.take().expect("typed outcome metadata");
            if let Some(index_state) = index_state {
                meta.0.insert(
                    PROJECT_EVIDENCE_META_KEY.to_string(),
                    json!({ "index_state": index_state }),
                );
            }
            result.meta = Some(meta);
            CallToolResponse::Complete(result)
        }

        assert!(is_loading_refusal(&response(
            OutcomeClass::InternalFailure,
            Some("Loading"),
        )));
        assert!(!is_loading_refusal(&response(
            OutcomeClass::InternalFailure,
            Some("Ready"),
        )));
        assert!(!is_loading_refusal(&response(
            OutcomeClass::Found,
            Some("Loading"),
        )));
        assert!(!is_loading_refusal(&response(
            OutcomeClass::InternalFailure,
            None,
        )));
    }

    /// The regression: `initialize` and the list surfaces must not wait on the
    /// project runtime. A tool call that outlives its readiness wait gets the
    /// initial-indexing notice with the machine-readable outcome, not an empty
    /// answer; `status` answers at once with the same notice.
    #[tokio::test]
    async fn handshake_is_answered_while_the_project_runtime_is_still_starting() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        ); // these tests exercise the granular tools
        let (front, _startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        let mut client = connect(front.with_readiness_wait(Duration::from_millis(300)));
        client.initialize().await;

        let tools = client.request(2, "tools/list", json!({})).await;
        assert!(
            !tools["result"]["tools"].as_array().unwrap().is_empty(),
            "tools/list is served from the static surface: {tools}"
        );

        let pending = client.call(3, "search_symbols", None).await;
        assert_eq!(pending["result"]["isError"], json!(true), "{pending}");
        assert_eq!(
            outcome_class(&pending),
            &json!("internal_failure"),
            "{pending}"
        );
        let text = tool_text(&pending);
        assert!(text.starts_with("Index is loading"), "{text}");
        assert!(text.contains(INDEXING_IN_PROGRESS), "{text}");
        assert!(text.contains("large-repo"), "names the project: {text}");
        assert!(text.contains("retry the same call"), "{text}");
        assert_eq!(
            pending["result"]["_meta"]["symforge/project_evidence"]["bound"],
            json!(false),
            "a front answer discloses that no project evidence exists yet: {pending}"
        );

        let status = client.call(4, "status", None).await;
        assert_ne!(status["result"]["isError"], json!(true), "{status}");
        assert!(
            tool_text(&status).contains(INDEXING_IN_PROGRESS),
            "{status}"
        );
        assert_eq!(
            status["result"]["_meta"]["symforge/project_evidence"]["bound"],
            json!(false),
            "{status}"
        );
    }

    #[tokio::test]
    async fn unknown_tool_names_the_nearest_registered_tool() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        );
        let (front, _startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        let mut client = connect(front.with_readiness_wait(Duration::from_millis(50)));
        client.initialize().await;
        let reply = client.call(2, "get_symbl", None).await;
        let message = reply["error"]["message"].as_str().expect("error message");
        assert!(
            message.contains("get_symbl") && message.contains("did you mean 'get_symbol'?"),
            "{reply}"
        );
    }

    /// A call that arrives before the runtime exists waits for it and is then
    /// served by it, so a quick startup never surfaces the condition.
    #[tokio::test]
    async fn a_tool_call_waits_for_the_runtime_and_is_then_served() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        ); // these tests exercise the granular tools
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/medium-repo"));
        let mut client = connect(front.with_readiness_wait(Duration::from_secs(8)));
        client.initialize().await;

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            // An empty, not-loading index answers at once with its own guard.
            startup.send_replace(StdioStartup::Ready(server_with(
                crate::live_index::LiveIndex::empty(),
            )));
        });
        let served = client
            .call(2, "search_symbols", Some(json!({"progressToken": "tok-1"})))
            .await;
        assert!(
            !tool_text(&served).contains(INDEXING_IN_PROGRESS),
            "the published server answered after the wait: {served}"
        );
        assert!(
            client.notifications.iter().any(|note| {
                note["method"] == json!("notifications/progress")
                    && note["params"]["progressToken"] == json!("tok-1")
                    && note["params"]["message"]
                        .as_str()
                        .is_some_and(|message| message.contains(INDEXING_IN_PROGRESS))
            }),
            "a waiting call with a progress token reports progress: {:?}",
            client.notifications
        );
    }

    /// Once the runtime exists but its index is still loading, a tool keeps
    /// waiting and then gets the same notice; `health` answers at once and
    /// leads with the notice; a plain-String guard refusal is typed.
    #[tokio::test]
    async fn a_loading_index_behind_a_ready_runtime_gets_the_same_notice() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        ); // these tests exercise the granular tools
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        startup.send_replace(StdioStartup::Ready(loading_server()));
        let mut client = connect(front.with_readiness_wait(Duration::from_millis(600)));
        client.initialize().await;

        let loading = client.call(2, "get_repo_map", None).await;
        assert_eq!(loading["result"]["isError"], json!(true), "{loading}");
        assert_eq!(
            outcome_class(&loading),
            &json!("internal_failure"),
            "{loading}"
        );
        assert!(
            tool_text(&loading).contains(INDEXING_IN_PROGRESS),
            "{loading}"
        );

        let health = client.call(3, "health", None).await;
        assert!(
            tool_text(&health).contains(INDEXING_IN_PROGRESS),
            "health leads with the notice while the index loads: {health}"
        );
    }

    #[tokio::test]
    async fn default_reads_report_loading_without_waiting_for_startup_or_indexing() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("code"),
        );
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        let mut client = connect(front);
        client.initialize().await;
        for id in [2, 3] {
            let reply = tokio::time::timeout(
                Duration::from_secs(1),
                client.call_with(
                    id,
                    "code_execute",
                    json!({"code": "search_symbols(query='x')"}),
                    None,
                ),
            )
            .await
            .expect("a loading read should fail immediately");
            assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
            let text = tool_text(&reply);
            assert!(text.starts_with("Index is loading"), "{text}");
            assert!(
                text.contains("not executed") && text.contains("retry the same call"),
                "{text}"
            );
            assert!(!text.contains("waited"), "{text}");
            startup.send_replace(StdioStartup::Ready(loading_server()));
        }
    }

    #[tokio::test]
    async fn a_failed_startup_is_reported_instead_of_loading_forever() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        ); // these tests exercise the granular tools
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        let mut client = connect(front.with_readiness_wait(Duration::from_secs(8)));
        client.initialize().await;

        // Fails while the call is already waiting: the wait ends at once.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            startup.send_replace(StdioStartup::Failed("daemon unreachable".into()));
        });
        let started = Instant::now();
        let reply = client.call(2, "search_symbols", None).await;
        assert!(started.elapsed() < Duration::from_secs(5), "no full wait");
        assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
        assert!(
            tool_text(&reply).starts_with("Error: symforge failed to start")
                && tool_text(&reply).contains("daemon unreachable"),
            "{reply}"
        );

        let status = client.call(3, "status", None).await;
        assert!(
            tool_text(&status).contains("daemon unreachable"),
            "{status}"
        );
    }

    fn real_server() -> SymForgeServer {
        SymForgeServer::new(
            crate::live_index::LiveIndex::empty(),
            "project".to_string(),
            Arc::new(Mutex::new(crate::watcher::WatcherInfo::default())),
            None,
            None,
        )
    }

    /// Repository text can begin with the same words as the loading notice.
    /// The adapter must use attached status metadata, not classify source bytes.
    #[tokio::test]
    async fn file_content_starting_with_loading_notice_is_served() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        ); // these tests exercise the granular tools
        let root = tempfile::tempdir().unwrap();
        let notes = root.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let path = notes.join("loading.txt");
        std::fs::write(&path, "Index is loading... not really\n").unwrap();

        let index = crate::live_index::LiveIndex::load(root.path()).unwrap();
        let server = Arc::new(SymForgeServer::new(
            index,
            "project".to_string(),
            Arc::new(Mutex::new(crate::watcher::WatcherInfo::default())),
            Some(root.path().to_path_buf()),
            None,
        ));
        let (front, startup) = DeferredStdioServer::new(root.path());
        startup.send_replace(StdioStartup::Ready(server));
        let mut client = connect(front.with_readiness_wait(Duration::from_millis(300)));
        client.initialize().await;

        let status = client.call(2, "status", None).await;
        assert!(
            !tool_text(&status).contains(INDEXING_IN_PROGRESS),
            "the runtime is ready before the content read: {status}"
        );

        let reply = client
            .call_with(
                3,
                "get_file_content",
                json!({
                    "path": "notes/loading.txt",
                    "header": false,
                    "show_line_numbers": false,
                    "force_refresh": true
                }),
                None,
            )
            .await;

        assert_ne!(reply["result"]["isError"], json!(true), "{reply}");
        assert_eq!(outcome_class(&reply), &json!("found"), "{reply}");
        assert_eq!(tool_text(&reply), "Index is loading... not really\n");
    }

    /// Everything the front answers from its shell is what the real server
    /// answers: the four lists, and the error for a tool no router has, which
    /// must not be mistaken for a tool that is still loading.
    #[tokio::test]
    async fn the_front_answers_its_static_surfaces_as_the_real_server_does() {
        let (front, _startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        let mut front = connect(front.with_readiness_wait(Duration::from_millis(300)));
        let mut real = connect(real_server());
        front.initialize().await;
        real.initialize().await;

        for (id, method) in [
            (2, "tools/list"),
            (3, "resources/list"),
            (4, "resources/templates/list"),
            (5, "prompts/list"),
        ] {
            let ours = front.request(id, method, json!({})).await;
            let theirs = real.request(id, method, json!({})).await;
            assert!(ours.get("result").is_some(), "{method}: {ours}");
            assert_eq!(ours, theirs, "{method}");
        }

        let ours = front.call(6, "no_such_tool", None).await;
        let theirs = real.call(6, "no_such_tool", None).await;
        assert!(
            ours.get("error").is_some(),
            "an unknown tool is an error, not a loading notice: {ours}"
        );
        assert_eq!(ours, theirs);
    }

    /// A resource read waits like a tool call, then says explicitly that it
    /// was not served and can be retried; once the runtime exists it is
    /// served by it.
    #[tokio::test]
    async fn a_resource_read_while_starting_waits_then_is_explicitly_retryable() {
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        let mut client = connect(front.with_readiness_wait(Duration::from_millis(300)));
        client.initialize().await;
        let read = json!({"uri": "symforge://repo/health"});

        let started = Instant::now();
        let pending = client.request(2, "resources/read", read.clone()).await;
        assert!(started.elapsed() >= Duration::from_millis(300), "it waited");
        let message = pending["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(INDEXING_IN_PROGRESS) && message.contains("retry the same call"),
            "{pending}"
        );
        assert_eq!(
            pending["error"]["data"]["retryable"],
            json!(true),
            "{pending}"
        );

        startup.send_replace(StdioStartup::Ready(server_with(
            crate::live_index::LiveIndex::empty(),
        )));
        let served = client.request(3, "resources/read", read).await;
        assert!(
            !served.to_string().contains(INDEXING_IN_PROGRESS),
            "the runtime answered: {served}"
        );
    }

    /// The client's `initialized` reaches the runtime even though it arrived
    /// before the runtime existed: an unbound server asks for the client's
    /// roots from it.
    #[tokio::test]
    async fn initialized_is_replayed_to_the_runtime_once_it_exists() {
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        let mut client = connect(front);
        let init = client
            .request(
                1,
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"roots": {"listChanged": true}},
                    "clientInfo": {"name": "deferred-stdio-test", "version": "0"}
                }),
            )
            .await;
        assert!(init.get("result").is_some(), "{init}");
        client
            .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        // Roots must be asked immediately — not queued behind runtime Ready.
        let asked = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let line = client.lines.next_line().await.unwrap().expect("open");
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["method"] == json!("roots/list") {
                    return message;
                }
            }
        })
        .await
        .expect("roots/list must be solicited before the runtime becomes Ready");
        assert!(asked.get("id").is_some(), "{asked}");
        assert!(
            matches!(&*startup.borrow(), StdioStartup::Starting),
            "roots/list must arrive while the project runtime is still Starting"
        );
        // Publish a still-loading runtime after roots were already asked —
        // bind still applies once Ready, but the ask did not wait for it.
        startup.send_replace(StdioStartup::Ready(loading_server()));
    }

    /// Proof (Task A): `roots/list` is sent before the index is ready. The
    /// deferred front must not wait for `StdioStartup::Ready` (daemon session /
    /// index load) before asking the client for its roots.
    #[tokio::test]
    async fn roots_list_is_sent_before_index_ready() {
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        let mut client = connect(front);
        let init = client
            .request(
                1,
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"roots": {"listChanged": true}},
                    "clientInfo": {"name": "deferred-stdio-test", "version": "0"}
                }),
            )
            .await;
        assert!(init.get("result").is_some(), "{init}");

        // Runtime stays Starting with no Ready publish: if roots/list were
        // queued behind Ready, this would time out.
        client
            .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;

        let asked = tokio::time::timeout(Duration::from_millis(800), async {
            loop {
                let line = client.lines.next_line().await.unwrap().expect("open");
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["method"] == json!("roots/list") {
                    return message;
                }
            }
        })
        .await
        .expect("roots/list must be sent before the index/runtime is ready");

        assert!(asked.get("id").is_some(), "{asked}");
        assert!(
            matches!(&*startup.borrow(), StdioStartup::Starting),
            "startup must still be Starting when roots/list is sent: roots must not wait for Ready"
        );
        // Never published Ready — so no index can be ready behind this front.
        assert!(
            !matches!(&*startup.borrow(), StdioStartup::Ready(_)),
            "index/runtime must not be Ready yet when roots/list is sent"
        );
    }

    /// A startup task that panics must not leave every request waiting on a
    /// runtime that is never coming.
    #[tokio::test]
    async fn a_startup_task_that_panics_is_reported_as_failed() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        ); // these tests exercise the granular tools
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        let (_client_present, shutdown) = watch::channel(false);
        let guard = StartupGuard(Arc::new(startup), shutdown);
        let task = tokio::spawn(async move {
            let _guard = guard;
            panic!("startup exploded");
        });
        assert!(task.await.expect_err("the task panicked").is_panic());

        let mut client = connect(front.with_readiness_wait(Duration::from_secs(8)));
        client.initialize().await;
        let started = Instant::now();
        let reply = client.call(2, "search_symbols", None).await;
        assert!(started.elapsed() < Duration::from_secs(5), "no full wait");
        let text = tool_text(&reply);
        assert!(
            text.starts_with("Error: symforge failed to start")
                && text.contains("startup task stopped"),
            "{reply}"
        );
    }

    /// The `symforge` facade wraps a loading refusal in its envelope and
    /// records a ledger row per call. A Ready runtime whose index is loading
    /// must still make it wait and get the notice, without dispatching it.
    #[tokio::test]
    async fn a_facade_call_waits_for_a_loading_index_without_dispatching() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        ); // these tests exercise the granular tools
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        startup.send_replace(StdioStartup::Ready(loading_server()));
        let mut client = connect(front.with_readiness_wait(Duration::from_millis(600)));
        client.initialize().await;

        let started = Instant::now();
        let reply = client
            .call_with(
                2,
                "symforge",
                json!({"query": "where is foo defined"}),
                None,
            )
            .await;
        assert!(started.elapsed() >= Duration::from_millis(600), "it waited");
        assert_eq!(outcome_class(&reply), &json!("internal_failure"), "{reply}");
        let text = tool_text(&reply);
        assert!(
            text.starts_with("Index is loading") && text.contains(INDEXING_IN_PROGRESS),
            "{reply}"
        );

        let status = client.call(3, "status", None).await;
        let status = status.to_string();
        assert!(
            status.contains("ledger_events: 0"),
            "the facade was never dispatched: {status}"
        );
    }

    /// The front words every wait the same way and never claims the load is
    /// the project's first; only the guard, which reads the load source, does.
    #[tokio::test]
    async fn the_front_does_not_call_every_load_initial_indexing() {
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        startup.send_replace(StdioStartup::Ready(loading_server()));
        let mut client = connect(front.with_readiness_wait(Duration::from_millis(300)));
        client.initialize().await;

        let status = client.call(2, "status", None).await;
        assert!(
            tool_text(&status).contains(INDEXING_IN_PROGRESS),
            "{status}"
        );
        assert!(!status.to_string().contains("initial indexing"), "{status}");
    }

    /// Once the opened project was seen ready, a loading refusal is about a later
    /// load, often of another project: the front must not blame its own project
    /// or count from its own start.
    #[tokio::test]
    async fn a_later_load_is_reported_by_the_runtime_not_as_the_opened_project() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        ); // these tests exercise the granular tools
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        startup.send_replace(StdioStartup::Ready(loading_server()));
        front.index_seen_ready.store(true, Ordering::Release);
        let mut client = connect(front);
        client.initialize().await;

        let reply = client.call(2, "get_repo_map", None).await;
        assert_eq!(outcome_class(&reply), &json!("internal_failure"), "{reply}");
        let text = tool_text(&reply);
        assert!(text.starts_with("Index is loading"), "{text}");
        assert!(
            !text.contains("large-repo") && !text.contains("began opening it"),
            "{text}"
        );
    }

    /// A startup task that stopped because the client left reports nothing.
    #[tokio::test]
    async fn a_startup_task_stopped_by_the_client_leaving_is_not_a_failure() {
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        let (client_left, shutdown) = watch::channel(false);
        client_left.send_replace(true);
        drop(StartupGuard(Arc::new(startup), shutdown));
        assert!(matches!(&*front.startup.borrow(), StdioStartup::Starting));
    }

    /// #874 on the stdio path: `SYMFORGE_TOOLS` narrows `tools/list`, the front
    /// refuses an unlisted tool with a recoverable message, and `status` shows
    /// the list and the unknown names stderr alone would hide.
    #[tokio::test]
    async fn stdio_tool_allow_list_lists_refuses_and_reports_unknown_names() {
        use crate::protocol::surface_probe::SurfaceEnvVarGuard;
        let _tools = SurfaceEnvVarGuard::set(
            "SYMFORGE_TOOLS",
            Some("status, get_symbol,search_text,bogus"),
        );
        let _surface = SurfaceEnvVarGuard::set("SYMFORGE_SURFACE", None);
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/repo"));
        startup.send_replace(StdioStartup::Ready(Arc::new(real_server())));
        let mut client = connect(front);
        client.initialize().await;

        let tools = client.request(2, "tools/list", json!({})).await;
        let names: Vec<&str> = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            vec!["get_symbol", "search_text", "status"],
            "{tools}"
        );

        let refused = client.call(3, "get_repo_map", None).await;
        let message = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("'get_repo_map'")
                && message.contains("SYMFORGE_TOOLS")
                && message.contains("get_symbol, search_text, status"),
            "{refused}"
        );

        let status = client.call(4, "status", None).await;
        let text = tool_text(&status);
        assert!(
            text.contains("tools_allowed: 3 of 43: get_symbol, search_text, status"),
            "{text}"
        );
        assert!(text.contains("tools_allowed_unknown: bogus"), "{text}");
    }

    /// `batch_edit`'s structural mode is no separate tool: an allow-list
    /// without `batch_edit` refuses a `rewrite` call like any batch edit, and
    /// one listing it lets the call through to the handler.
    #[tokio::test]
    async fn structural_rewrite_is_callable_only_where_batch_edit_is_allowed() {
        use crate::protocol::surface_probe::SurfaceEnvVarGuard;
        let rewrite = json!({
            "rewrite": {"pattern": "old($A)", "template": "new($A)"},
            "dry_run": true
        });
        for (allowed, refused) in [("status, get_symbol", true), ("status, batch_edit", false)] {
            let _tools = SurfaceEnvVarGuard::set("SYMFORGE_TOOLS", Some(allowed));
            let _surface = SurfaceEnvVarGuard::set("SYMFORGE_SURFACE", None);
            let (front, startup) = DeferredStdioServer::new(Path::new("/work/repo"));
            startup.send_replace(StdioStartup::Ready(Arc::new(real_server())));
            let mut client = connect(front);
            client.initialize().await;
            let reply = client
                .call_with(2, "batch_edit", rewrite.clone(), None)
                .await;
            let message = reply["error"]["message"].as_str().unwrap_or_default();
            assert_eq!(
                message.contains("'batch_edit'") && message.contains("SYMFORGE_TOOLS"),
                refused,
                "{allowed}: {reply}"
            );
            if !refused {
                assert!(reply.get("result").is_some(), "{reply}");
            }
        }
    }

    /// The readiness probe calls `status` through the gated `call_tool`. With
    /// `status` off the allow-list the probe is refused, yet a loading index is
    /// still answered with the loading notice, not a wrong result.
    #[tokio::test]
    async fn loading_notice_survives_an_allow_list_without_status() {
        use crate::protocol::surface_probe::SurfaceEnvVarGuard;
        let _tools = SurfaceEnvVarGuard::set("SYMFORGE_TOOLS", Some("get_repo_map"));
        let _surface = SurfaceEnvVarGuard::set("SYMFORGE_SURFACE", None);
        let (front, startup) = DeferredStdioServer::new(Path::new("/work/large-repo"));
        startup.send_replace(StdioStartup::Ready(loading_server()));
        let mut client = connect(front.with_readiness_wait(Duration::from_millis(600)));
        client.initialize().await;

        let loading = client.call(2, "get_repo_map", None).await;
        assert_eq!(loading["result"]["isError"], json!(true), "{loading}");
        assert!(
            tool_text(&loading).contains(INDEXING_IN_PROGRESS),
            "{loading}"
        );
    }

    /// Every negotiated revision, oldest first, as a stdio client opens it:
    /// `initialize` up to 2025-11-25, inline `_meta` on 2026-07-28.
    const REVISIONS: [&str; 5] = [
        "2024-11-05",
        "2025-03-26",
        "2025-06-18",
        "2025-11-25",
        "2026-07-28",
    ];

    fn inline_meta(revision: &str) -> Option<Value> {
        (revision >= "2026-07-28").then(|| {
            json!({
                "io.modelcontextprotocol/protocolVersion": revision,
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": {"name": "deferred-stdio-test", "version": "0"},
            })
        })
    }

    /// Open `revision` and return the server capabilities it was offered.
    async fn open_at(client: &mut Client, revision: &str) -> Value {
        if let Some(meta) = inline_meta(revision) {
            let discover = client
                .request(1, "server/discover", json!({"_meta": meta}))
                .await;
            return discover["result"]["capabilities"].clone();
        }
        let init = client
            .request(
                1,
                "initialize",
                json!({
                    "protocolVersion": revision,
                    "capabilities": {},
                    "clientInfo": {"name": "deferred-stdio-test", "version": "0"}
                }),
            )
            .await;
        assert_eq!(init["result"]["protocolVersion"], json!(revision), "{init}");
        client
            .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        init["result"]["capabilities"].clone()
    }

    fn with_meta(mut params: Value, revision: &str) -> Value {
        if let Some(meta) = inline_meta(revision) {
            params["_meta"] = meta;
        }
        params
    }

    #[tokio::test]
    async fn ledger_mcp_6_unknown_skill_file_is_invalid_params_on_every_revision() {
        for revision in REVISIONS {
            let (front, _startup) = DeferredStdioServer::new(Path::new("/work/repo"));
            let mut client = connect(front);
            open_at(&mut client, revision).await;
            let reply = client
                .request(
                    2,
                    "resources/read",
                    with_meta(
                        json!({"uri": "skill://code-mode/references/absent.md"}),
                        revision,
                    ),
                )
                .await;
            assert_eq!(reply["error"]["code"], -32602, "{revision}: {reply}");
        }
    }

    /// No revision is offered a capability this server cannot honour: no
    /// logging, no resource subscriptions, no list-changed notifications, and
    /// only the SEP-2640 skills extension on `full`.
    #[tokio::test]
    async fn every_revision_is_offered_exactly_tools_prompts_and_resources() {
        use crate::protocol::surface_probe::SurfaceEnvVarGuard;
        let _tools = SurfaceEnvVarGuard::set("SYMFORGE_TOOLS", None);
        let _surface = SurfaceEnvVarGuard::set("SYMFORGE_SURFACE", Some("full"));
        for revision in REVISIONS {
            let (front, _startup) = DeferredStdioServer::new(Path::new("/work/repo"));
            let mut client = connect(front);
            let capabilities = open_at(&mut client, revision).await;
            let mut keys: Vec<&str> = capabilities
                .as_object()
                .unwrap_or_else(|| panic!("{revision}: {capabilities}"))
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                ["extensions", "prompts", "resources", "tools"],
                "{revision}"
            );
            let mut ext_keys: Vec<&str> = capabilities["extensions"]
                .as_object()
                .unwrap_or_else(|| panic!("{revision}: {capabilities}"))
                .keys()
                .map(String::as_str)
                .collect();
            ext_keys.sort_unstable();
            assert_eq!(ext_keys, ["io.modelcontextprotocol/skills"], "{revision}");
            for (area, flag) in [
                ("tools", "listChanged"),
                ("prompts", "listChanged"),
                ("resources", "listChanged"),
                ("resources", "subscribe"),
            ] {
                assert!(
                    capabilities[area].get(flag).is_none(),
                    "{revision}: {area}.{flag} must stay unadvertised: {capabilities}"
                );
            }
        }
    }

    #[tokio::test]
    async fn structured_output_is_served_only_to_revisions_that_define_it() {
        use crate::protocol::surface_probe::{STRUCTURED_OUTPUT_TOOLS, SurfaceEnvVarGuard};
        let _tools = SurfaceEnvVarGuard::set("SYMFORGE_TOOLS", None);
        let _surface = SurfaceEnvVarGuard::set("SYMFORGE_SURFACE", Some("full"));
        let mut status_texts = Vec::new();
        for revision in REVISIONS {
            let defines = revision >= "2025-06-18";
            let (front, startup) = DeferredStdioServer::new(Path::new("/work/repo"));
            startup.send_replace(StdioStartup::Ready(Arc::new(real_server())));
            let mut client = connect(front);
            open_at(&mut client, revision).await;

            let list = client
                .request(2, "tools/list", with_meta(json!({}), revision))
                .await;
            let tools = list["result"]["tools"].as_array().expect("tools");
            let names: Vec<_> = tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, crate::stel::CODE_TOOL_NAMES, "{revision}");
            for tool in tools {
                let name = tool["name"].as_str().unwrap();
                let expected_schema =
                    (defines && name == "status").then(|| json!({"type": "object"}));
                assert_eq!(
                    tool.get("outputSchema"),
                    expected_schema.as_ref(),
                    "{revision} {name}"
                );
            }

            for (id, tool) in (3u64..).zip(STRUCTURED_OUTPUT_TOOLS) {
                let reply = client
                    .request(
                        id,
                        "tools/call",
                        with_meta(json!({"name": tool, "arguments": {}}), revision),
                    )
                    .await;
                let result = &reply["result"];
                assert_ne!(result["isError"], json!(true), "{revision} {tool}: {reply}");
                if defines {
                    let structured = &result["structuredContent"];
                    assert!(structured.is_object(), "{revision} {tool}: {reply}");
                    assert_eq!(
                        structured, &result["_meta"]["symforge/project_evidence"],
                        "{revision} {tool}: structured output is the observed evidence"
                    );
                } else {
                    assert!(
                        result.get("structuredContent").is_none(),
                        "{revision} {tool}: {reply}"
                    );
                }
                if tool == "status" {
                    status_texts.push(result["content"].clone());
                }
            }

            // A refused call is a refusal: no structured output rides on it.
            let refused = client
                .request(
                    9,
                    "tools/call",
                    with_meta(
                        json!({"name": "status", "arguments": {"no_such_argument": 1}}),
                        revision,
                    ),
                )
                .await;
            assert_eq!(refused["result"]["isError"], json!(true), "{refused}");
            assert!(
                refused["result"].get("structuredContent").is_none(),
                "{revision}: {refused}"
            );
        }
        assert!(
            status_texts.windows(2).all(|pair| pair[0] == pair[1]),
            "status text is identical on every revision: {status_texts:?}"
        );
    }

    /// The attach seam never edits content, and skips other tools, legacy
    /// revisions, error results and results without evidence.
    #[test]
    fn attach_structured_output_never_touches_text() {
        let v_new = ProtocolVersion::V_2025_06_18;
        let v_old = ProtocolVersion::V_2025_03_26;
        let evidence = json!({"project_id": "p", "index_state": "Ready"});
        let make = |is_error: bool, with_evidence: bool| {
            let content = vec![ContentBlock::text("status text")];
            let mut result = if is_error {
                CallToolResult::error(content)
            } else {
                CallToolResult::success(content)
            };
            if with_evidence {
                let mut meta = rmcp::model::JsonObject::new();
                meta.insert(PROJECT_EVIDENCE_META_KEY.to_string(), evidence.clone());
                result = result.with_meta(Some(rmcp::model::MetaObject(meta)));
            }
            CallToolResponse::Complete(result)
        };
        let structured = |response: &CallToolResponse| match response {
            CallToolResponse::Complete(result) => result.structured_content.clone(),
            _ => unreachable!(),
        };
        let content = |response: &CallToolResponse| match response {
            CallToolResponse::Complete(result) => serde_json::to_value(&result.content).unwrap(),
            _ => unreachable!(),
        };

        let mut served = make(false, true);
        let before = content(&served);
        crate::protocol::attach_structured_output("status", Some(&v_new), &mut served);
        assert_eq!(structured(&served), Some(evidence.clone()));
        assert_eq!(content(&served), before, "text bytes unchanged");

        for (tool, version, is_error, with_evidence) in [
            ("search_text", Some(&v_new), false, true),
            ("status", Some(&v_old), false, true),
            ("status", None, false, true),
            ("status", Some(&v_new), true, true),
            ("status", Some(&v_new), false, false),
        ] {
            let mut response = make(is_error, with_evidence);
            crate::protocol::attach_structured_output(tool, version, &mut response);
            assert_eq!(structured(&response), None, "{tool} {version:?} {is_error}");
        }
    }
}

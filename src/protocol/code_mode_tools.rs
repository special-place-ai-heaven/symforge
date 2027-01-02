use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use std::time::Instant;

use parking_lot::Mutex;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};

use super::SymForgeServer;
use super::result_status::{OutcomeClass, ResultStatus};
use crate::codemode::backend::LocalCodeBinding;
use crate::codemode::runner::{CodeToolBackend, CodeToolResult, execute_script_with_tools};
use crate::codemode::{
    CodeBackendError, CodeModeLimits, CodeReadBackend, CodeReadOp, CodeReadResult, CodeToolOp,
    DaemonCodeBackend, ExecuteRequest, ExecuteStatus, LocalCodeBackend, render_stubs_filtered,
    render_tool_stubs,
};

pub const CODE_OUTPUT_ENV: &str = "SYMFORGE_CODE_OUTPUT";
pub const CODE_EXECUTE_META_KEY: &str = "symforge/code_execute";

tokio::task_local! {
    static CURRENT_REQUEST_CONTEXT: RequestContext<RoleServer>;
    static NESTED_CODE_TOOL_DISPATCH: bool;
    static NESTED_CHECKOUT_ONLY_OPEN: bool;
    static NESTED_CONFIRMATION_BINDING: NestedConfirmationBinding;
}

#[derive(Clone, Copy, Default)]
pub(crate) struct NestedConfirmationBinding {
    pub allow_input_required: bool,
    pub outer_fingerprint: Option<[u8; 32]>,
}

pub(crate) fn nested_confirmation_binding() -> Option<NestedConfirmationBinding> {
    NESTED_CONFIRMATION_BINDING
        .try_with(|binding| *binding)
        .ok()
}

#[derive(Clone, Default)]
pub(crate) struct RequestRetryState {
    pub request_state: Option<String>,
    pub input_responses: Option<rmcp::model::InputResponses>,
}

impl RequestRetryState {
    fn is_retry(&self) -> bool {
        self.request_state.is_some() || self.input_responses.is_some()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct OuterRequestFingerprint(pub [u8; 32]);

#[derive(Clone, Default)]
pub(crate) struct NestedInputRequiredSlot(Arc<Mutex<Option<rmcp::model::InputRequiredResult>>>);

impl NestedInputRequiredSlot {
    pub(crate) fn set(&self, result: rmcp::model::InputRequiredResult) {
        *self.0.lock() = Some(result);
    }

    pub(crate) fn take(&self) -> Option<rmcp::model::InputRequiredResult> {
        self.0.lock().take()
    }

    fn is_set(&self) -> bool {
        self.0.lock().is_some()
    }
}

fn code_execute_fingerprint(input: &CodeExecuteInput) -> [u8; 32] {
    crate::hash::digest(&serde_json::to_vec(input).unwrap_or_default())
}

fn input_required_pending(context: &Option<RequestContext<RoleServer>>) -> bool {
    context
        .as_ref()
        .and_then(|context| context.extensions.get::<NestedInputRequiredSlot>())
        .is_some_and(NestedInputRequiredSlot::is_set)
}

fn confirmation_pending_result() -> rmcp::model::CallToolResult {
    ResultStatus::new(OutcomeClass::InternalFailure)
        .into_call_tool_result("Interactive confirmation is pending.")
}

struct CountingReadBackend<B> {
    inner: B,
    read_calls: Arc<AtomicUsize>,
}

impl<B: CodeReadBackend> CodeReadBackend for CountingReadBackend<B> {
    fn execute_op(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
    ) -> Result<Value, CodeBackendError> {
        self.read_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.execute_op(op, kwargs)
    }

    fn execute_op_with_completeness(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
        already_listed: &std::collections::BTreeSet<String>,
    ) -> Result<CodeReadResult, CodeBackendError> {
        self.read_calls.fetch_add(1, Ordering::Relaxed);
        self.inner
            .execute_op_with_completeness(op, kwargs, already_listed)
    }

    fn execute_op_with_deadline(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
        already_listed: &std::collections::BTreeSet<String>,
        deadline: Instant,
    ) -> Result<CodeReadResult, CodeBackendError> {
        self.read_calls.fetch_add(1, Ordering::Relaxed);
        self.inner
            .execute_op_with_deadline(op, kwargs, already_listed, deadline)
    }

    fn invalidate_cached_generation(&self) {
        self.inner.invalidate_cached_generation();
    }
}

pub(crate) async fn with_request_context<F, T>(context: RequestContext<RoleServer>, future: F) -> T
where
    F: Future<Output = T>,
{
    CURRENT_REQUEST_CONTEXT.scope(context, future).await
}

fn current_request_context() -> Option<RequestContext<RoleServer>> {
    CURRENT_REQUEST_CONTEXT.try_with(Clone::clone).ok()
}

fn current_operator_tools() -> Option<std::collections::BTreeSet<String>> {
    super::surface_probe::connection_allow_list()
        .map(|list| list.allowed.into_iter().map(str::to_owned).collect())
}

pub(super) const STDIO_INDEX_HINT: &str = crate::codemode::runner::protected_note(
    "On standalone stdio, run repo_map(path=\"<absolute Git root>\") in code_execute without project to open a checkout on demand. Use absolute paths for reads. For a stale bound index, a rebuild requires operator permission for index_folder.",
);
const DAEMON_INDEX_HINT: &str = crate::codemode::runner::protected_note(
    "On the local daemon, run index_folder(path=\"<absolute Git root>\", add=True) in code_execute without project to index or reindex. Use the returned project_id as project for reads or edit previews. Narrow reads with path_prefix.",
);
const ALLOWED_INDEX_HINT: &str = crate::codemode::runner::protected_note(
    "Run index_folder(path=\"<absolute folder>\") in a separate code_execute call without project to index or reindex locally and activate the folder. On the daemon, add=True keeps the current project active.",
);

const FIXED_INDEX_HINT: &str = crate::codemode::runner::protected_note(
    "On this fixed-project server, choose a configured project by alias or ask the operator to add the folder.",
);
const RESTRICTED_INDEX_HINT: &str = crate::codemode::runner::protected_note(
    "This connection restricts indexing. Use an open project or ask the operator to allow indexing.",
);

const DAEMON_FALLBACK_HINT: &str = crate::codemode::runner::protected_note(
    "Only the local HOME index is available. Restore the daemon connection and retry the original call before opening another checkout.",
);

pub(super) fn standalone_stdio(server: &SymForgeServer) -> bool {
    server.daemon_client.is_none()
        && matches!(server.transport_lane, super::repeat::TransportLane::Stdio)
}

fn single_project_index_hint() -> &'static str {
    if super::surface_probe::connection_surface_or_env()
        == super::surface_probe::SurfaceProfile::Code
    {
        const {
            crate::codemode::runner::protected_note(
                "This server can switch its single project. To index or reindex in Code Mode, the operator must include code_execute and index_folder in SYMFORGE_TOOLS.",
            )
        }
    } else {
        const {
            crate::codemode::runner::protected_note(
                "Call index_folder directly with an absolute folder path and omit add to index or reindex locally (no API fees). This switches the server's active project.",
            )
        }
    }
}

pub(super) fn served_index_hint() -> Option<&'static str> {
    let context = current_request_context()?;
    let caps = context.extensions.get::<RequestToolCapabilities>()?;
    if !caps.allow_index_folder {
        return Some(FIXED_INDEX_HINT);
    }
    (caps.fixed_project && super::surface_probe::connection_allow_list().is_none())
        .then(single_project_index_hint)
}

fn listed_index_hint(tools: &std::collections::BTreeSet<String>, standalone: bool) -> &'static str {
    if tools.contains("index_folder") {
        if tools.contains("code_execute") {
            return ALLOWED_INDEX_HINT;
        }
        return const {
            crate::codemode::runner::protected_note(
                "Call index_folder with the absolute folder path to index or reindex locally. It activates the folder. On the daemon, add=true keeps the current project active.",
            )
        };
    }
    if standalone && tools.contains("code_execute") && tools.contains("get_repo_map") {
        STDIO_INDEX_HINT
    } else {
        RESTRICTED_INDEX_HINT
    }
}

pub(super) fn index_access_hint(server: Option<&SymForgeServer>) -> Option<&'static str> {
    if server.is_some_and(|s| s.daemon_client.is_some() && s.daemon_degraded.lock().degraded) {
        return Some(DAEMON_FALLBACK_HINT);
    }
    served_index_hint().or_else(|| {
        current_operator_tools()
            .map(|tools| listed_index_hint(&tools, server.is_some_and(standalone_stdio)))
    })
}

pub(super) fn index_recovery_hint(server: Option<&SymForgeServer>) -> String {
    if let Some(hint) = index_access_hint(server) {
        return hint.to_owned();
    }
    match server {
        Some(server) if standalone_stdio(server) => STDIO_INDEX_HINT.to_owned(),
        Some(_) => DAEMON_INDEX_HINT.to_owned(),
        None => format!("{DAEMON_INDEX_HINT} {STDIO_INDEX_HINT}"),
    }
}

pub(crate) fn nested_dispatch_active() -> bool {
    NESTED_CODE_TOOL_DISPATCH
        .try_with(|active| *active)
        .unwrap_or(false)
}

pub(crate) fn checkout_only_open_active() -> bool {
    NESTED_CHECKOUT_ONLY_OPEN
        .try_with(|active| *active)
        .unwrap_or(false)
}

#[cfg(test)]
pub(crate) async fn with_checkout_only_open<F: Future>(future: F) -> F::Output {
    NESTED_CHECKOUT_ONLY_OPEN.scope(true, future).await
}

fn additive_checkout_open(kwargs: &Map<String, Value>) -> bool {
    let (Some(Value::Bool(true)), Some(Value::String(path))) =
        (kwargs.get("add"), kwargs.get("path"))
    else {
        return false;
    };
    crate::codemode::read_routes::is_checkout_root(std::path::Path::new(path))
}

#[derive(Clone, Copy)]
pub(crate) struct RequestToolCapabilities {
    pub allow_index_folder: bool,
    pub fixed_project: bool,
}

struct NestedCodeToolCall {
    op: CodeToolOp,
    kwargs: Map<String, Value>,
    pinned_project_id: Option<String>,
    explicit_project: bool,
    checkout_only_open: bool,
    deadline: Instant,
    local_project_binding: Option<Arc<Mutex<LocalCodeBinding>>>,
    response: oneshot::Sender<Result<CodeToolResult, CodeBackendError>>,
}

struct McpCodeToolBackend {
    sender: mpsc::Sender<NestedCodeToolCall>,
    mutation_started: Arc<AtomicBool>,
    project: Option<String>,
    pinned_project_id: Option<String>,
    allow_index_folder: bool,
    fixed_project: bool,
    daemon_fallback: bool,
    local_project_binding: Option<Arc<Mutex<LocalCodeBinding>>>,
    operator_tools: Option<std::collections::BTreeSet<String>>,
}

fn code_tool_bridge(
    project: Option<String>,
    pinned_project_id: Option<String>,
    allow_index_folder: bool,
    fixed_project: bool,
    local_project_binding: Option<Arc<Mutex<LocalCodeBinding>>>,
    operator_tools: Option<std::collections::BTreeSet<String>>,
) -> (
    McpCodeToolBackend,
    mpsc::Receiver<NestedCodeToolCall>,
    Arc<AtomicBool>,
) {
    let (sender, receiver) = mpsc::channel(1);
    let mutation_started = Arc::new(AtomicBool::new(false));
    (
        McpCodeToolBackend {
            sender,
            mutation_started: Arc::clone(&mutation_started),
            project,
            pinned_project_id,
            allow_index_folder,
            fixed_project,
            daemon_fallback: false,
            local_project_binding,
            operator_tools,
        },
        receiver,
        mutation_started,
    )
}

async fn drive_nested_tool_calls(
    server: &SymForgeServer,
    mut receiver: mpsc::Receiver<NestedCodeToolCall>,
    context: RequestContext<RoleServer>,
    read_calls: Arc<AtomicUsize>,
) {
    let mut nested_index = 0usize;
    while let Some(call) = receiver.recv().await {
        let op = call.op;
        let is_first = nested_index == 0 && read_calls.load(Ordering::Relaxed) == 0;
        nested_index += 1;
        let needs_daemon_scope_guard = (op == CodeToolOp::IndexFolder
            || !op.descriptor().params.contains(&"project"))
            && server.daemon_client.is_some();
        let scope_guard = match (needs_daemon_scope_guard, server.daemon_client.as_ref()) {
            (true, Some(daemon)) => {
                tokio::time::timeout_at(tokio::time::Instant::from_std(call.deadline), async {
                    let lane = daemon.read().await.activation_lane();
                    lane.lock_owned().await
                })
                .await
                .ok()
            }
            _ => None,
        };
        let daemon_scope_guard_missing = needs_daemon_scope_guard && scope_guard.is_none();
        let local_scope_guard = if server.daemon_client.is_none() {
            tokio::time::timeout_at(
                tokio::time::Instant::from_std(call.deadline),
                Arc::clone(&server.code_mode_activation_lane).lock_owned(),
            )
            .await
            .ok()
        } else {
            None
        };
        let local_scope_changed = server.daemon_client.is_none()
            && (local_scope_guard.is_none()
                || call
                    .local_project_binding
                    .as_ref()
                    .map(|binding| binding.lock().generation)
                    != Some(server.index.data_plane().current_project_generation()));
        let scope_changed = if !call.explicit_project
            && let (Some(expected), Some(daemon)) = (
                call.pinned_project_id.as_deref(),
                server.daemon_client.as_ref(),
            ) {
            daemon.read().await.active_project_id() != expected
        } else {
            false
        };
        let _scope_guard = scope_guard;
        let _local_scope_guard = local_scope_guard;
        let secret_wrong_scope = if op == CodeToolOp::SecretRemediate {
            if let Some(daemon) = server.daemon_client.as_ref() {
                let client = daemon.read().await;
                call.pinned_project_id.as_deref() != Some(client.project_id())
            } else {
                false
            }
        } else {
            false
        };
        let result = if Instant::now() >= call.deadline {
            Err(CodeBackendError::refusal(
                "script_deadline",
                "script deadline elapsed before this nested tool call began; start a fresh script",
            ))
        } else if scope_changed || local_scope_changed || daemon_scope_guard_missing {
            Err(CodeBackendError::refusal(
                "project_routing",
                "active project changed during code_execute; start a fresh script",
            ))
        } else if context.ct.is_cancelled() {
            Err(CodeBackendError::refusal(
                "request_cancelled",
                "the parent MCP request was cancelled before this nested tool call began",
            ))
        } else if op.is_mutating()
            && !is_preview(op, &call.kwargs)
            && server.shared_read_checkout_cache.has_pending_opens()
        {
            Err(CodeBackendError::refusal(
                "checkout_open_pending",
                "A secondary checkout open is still pending; mutations are refused until it finishes. Retry the read to join the open, then run mutations after it completes.",
            ))
        } else if let Some(message) = super::surface_probe::allow_list_refusal(op.as_str(), None) {
            Err(CodeBackendError::refusal("not_available", message))
        } else if secret_wrong_scope {
            Err(CodeBackendError::refusal(
                "project_routing",
                "secret_remediate is local-only and is refused unless code_execute is pinned to adapter HOME",
            ))
        } else {
            let active_project = async || {
                if let Some(daemon) = &server.daemon_client {
                    Some(daemon.read().await.active_project_id())
                } else {
                    server
                        .capture_repo_root()
                        .as_deref()
                        .map(crate::daemon::project_key)
                }
            };
            let project_before = if op.rebinds_project() {
                active_project().await
            } else {
                None
            };
            let mut request =
                rmcp::model::CallToolRequestParams::new(op.as_str()).with_arguments(call.kwargs);
            if is_first && let Some(retry) = context.extensions.get::<RequestRetryState>() {
                request.request_state = retry.request_state.clone();
                request.input_responses = retry.input_responses.clone();
            }
            let nested_binding = NestedConfirmationBinding {
                allow_input_required: is_first,
                outer_fingerprint: context
                    .extensions
                    .get::<OuterRequestFingerprint>()
                    .map(|fingerprint| fingerprint.0),
            };
            let dispatched = NESTED_CODE_TOOL_DISPATCH
                .scope(
                    true,
                    NESTED_CHECKOUT_ONLY_OPEN.scope(
                        call.checkout_only_open,
                        NESTED_CONFIRMATION_BINDING.scope(
                            nested_binding,
                            super::with_code_execute_no_proxy_retry(Box::pin(
                                server.dispatch_gated_tool_call(request, context.clone()),
                            )),
                        ),
                    ),
                )
                .await
                .map_err(|_| {
                    CodeBackendError::refusal(
                        "tool_dispatch",
                        "nested MCP tool dispatch failed; sensitive transport details were withheld",
                    )
                });
            let rebinds_project = op.rebinds_project()
                && (project_before != active_project().await
                    || (call.local_project_binding.is_some() && server.daemon_client.is_some()));
            let mut captured_input_required = false;
            let result = match dispatched {
                Ok(rmcp::model::CallToolResponse::InputRequired(input_required)) => {
                    if is_first
                        && let Some(slot) = context.extensions.get::<NestedInputRequiredSlot>()
                    {
                        slot.set(input_required);
                        captured_input_required = true;
                        Err(CodeBackendError::refusal(
                            "confirmation_pending",
                            "interactive confirmation is pending; the script did not continue",
                        ))
                    } else {
                        Err(CodeBackendError::refusal(
                            "confirmation_required",
                            format!(
                                "{} requires interactive confirmation, which cannot be completed inside this code_execute call",
                                op.as_str()
                            ),
                        ))
                    }
                }
                Ok(mut response) => {
                    super::mask_strict_secret_values(&mut response);
                    match response {
                        rmcp::model::CallToolResponse::Complete(result) => {
                            let text = result
                                .content
                                .iter()
                                .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
                                .collect::<Vec<_>>()
                                .join("\n");
                            let pending =
                                super::result_status::pending_changes_in(result.meta.as_ref());
                            let notes: Vec<String> =
                                crate::live_index::store::SharedIndexHandle::pending_note_for(
                                    pending,
                                )
                                .into_iter()
                                .collect();
                            if op == CodeToolOp::EditPlan
                                && super::result_status::observed_outcome_class(
                                    result.meta.as_ref(),
                                ) == Some(OutcomeClass::NotFound)
                            {
                                let mut error = CodeBackendError::refusal("not_found", text);
                                error.notes = notes;
                                Err(error)
                            } else if result.is_error == Some(true)
                                || (op == CodeToolOp::IndexFolder && !text.starts_with("Indexed "))
                            {
                                let mut error = CodeBackendError::refusal("tool_error", text);
                                error.notes = notes;
                                Err(error)
                            } else {
                                if op.rebinds_project()
                                    && !rebinds_project
                                    && let Some(binding) = &call.local_project_binding
                                {
                                    *binding.lock() = LocalCodeBinding {
                                        generation: server
                                            .index
                                            .data_plane()
                                            .current_project_generation(),
                                        state_dir: server.capture_project_state_dir(),
                                    };
                                }
                                Ok(CodeToolResult {
                                    value: Value::String(text),
                                    invalidate_generation: op.invalidates_generation()
                                        || op.rebinds_project(),
                                    rebinds_project,
                                    notes,
                                })
                            }
                        }
                        rmcp::model::CallToolResponse::Task(_) => Err(CodeBackendError::refusal(
                            "tool_task_unavailable",
                            "background tool tasks cannot be completed inside code_execute",
                        )),
                        _ => Err(CodeBackendError::refusal(
                            "tool_response_unavailable",
                            "this MCP tool response type cannot be represented inside code_execute",
                        )),
                    }
                }
                Err(_) => Err(CodeBackendError::refusal(
                    "tool_dispatch",
                    "nested MCP tool dispatch failed; sensitive transport details were withheld",
                )),
            };
            if captured_input_required {
                let _ = call.response.send(result);
                break;
            }
            result
        };
        let _ = call.response.send(result);
    }
}

/// Whether a script names an operation that can edit. Naming one anywhere counts.
/// `index_folder` names its own path, so it needs no active project.
fn script_may_edit(code: &str) -> bool {
    crate::codemode::CODE_TOOL_OPS.iter().any(|tool| {
        tool.op.is_mutating() && tool.op != CodeToolOp::IndexFolder && code.contains(tool.name)
    })
}

async fn run_against_daemon(
    server: &SymForgeServer,
    session: crate::daemon::DaemonSessionClient,
    request: ExecuteRequest,
    project: Option<String>,
    tool_project: Option<String>,
    context: Option<RequestContext<RoleServer>>,
    operator_tools: Option<std::collections::BTreeSet<String>>,
) -> Result<(crate::codemode::ExecuteOutcome, bool), rmcp::ErrorData> {
    let handle = tokio::runtime::Handle::current();
    let capabilities = context
        .as_ref()
        .and_then(|context| context.extensions.get::<RequestToolCapabilities>().copied());
    let bind_read_project =
        tool_project.is_some() || capabilities.is_some_and(|value| value.fixed_project);
    let (tool_backend, receiver, mutation_started) = code_tool_bridge(
        tool_project,
        project.clone(),
        capabilities
            .map(|value| value.allow_index_folder)
            .unwrap_or(true),
        capabilities.is_some_and(|value| value.fixed_project),
        None,
        operator_tools,
    );
    let read_calls = Arc::new(AtomicUsize::new(0));
    let worker_read_calls = Arc::clone(&read_calls);
    let worker = tokio::task::spawn_blocking(move || {
        let backend = if bind_read_project {
            DaemonCodeBackend::new_borrowed(handle, session, project)
        } else {
            DaemonCodeBackend::new_borrowed(handle, session, None).with_default_project(project)
        };
        let backend = CountingReadBackend {
            inner: backend,
            read_calls: worker_read_calls,
        };
        execute_script_with_tools(&request, &backend, &tool_backend)
    });
    if let Some(context) = context {
        drive_nested_tool_calls(server, receiver, context, read_calls).await;
    } else {
        drop(receiver);
    }
    let outcome = worker.await.map_err(|join| {
        rmcp::ErrorData::internal_error(format!("code_execute worker panicked: {join}"), None)
    })?;
    Ok((outcome, mutation_started.load(Ordering::Acquire)))
}

impl CodeToolBackend for McpCodeToolBackend {
    fn supports_tools(&self) -> bool {
        true
    }

    fn empty_index_note(&self) -> Option<&'static str> {
        if self.daemon_fallback {
            return Some(DAEMON_FALLBACK_HINT);
        }
        if !self.allow_index_folder {
            return Some(FIXED_INDEX_HINT);
        }
        if let Some(tools) = &self.operator_tools {
            let standalone = !self.fixed_project
                && self.project.is_none()
                && self.local_project_binding.is_some();
            return Some(listed_index_hint(tools, standalone));
        }
        if self.fixed_project {
            return Some(single_project_index_hint());
        }
        Some(if self.local_project_binding.is_some() {
            STDIO_INDEX_HINT
        } else {
            DAEMON_INDEX_HINT
        })
    }

    fn execute_tool(
        &self,
        op: CodeToolOp,
        mut kwargs: Map<String, Value>,
        deadline: Instant,
    ) -> Result<CodeToolResult, CodeBackendError> {
        if op == CodeToolOp::IndexFolder && !self.allow_index_folder {
            return Err(CodeBackendError::refusal(
                "operator_policy",
                format!("index_folder is disabled. {FIXED_INDEX_HINT}"),
            ));
        }
        let mut checkout_only_open = false;
        if op.is_mutating() && !is_preview(op, &kwargs) {
            let admitted = self
                .operator_tools
                .as_ref()
                .is_some_and(|tools| tools.contains("code_execute") && tools.contains(op.as_str()));
            checkout_only_open =
                !admitted && op == CodeToolOp::IndexFolder && additive_checkout_open(&kwargs);
            if !admitted && !checkout_only_open {
                let name = op.as_str();
                let mut message = format!(
                    "This {name} call requires SYMFORGE_TOOLS to include code_execute and {name}."
                );
                let hint = match op {
                    CodeToolOp::IndexFolder => self.empty_index_note(),
                    CodeToolOp::CheckpointNow | CodeToolOp::AnalyzeFileImpact => None,
                    _ if self.operator_tools.is_none() => Some("A preview remains available."),
                    _ => None,
                };
                if let Some(hint) = hint {
                    message.push(' ');
                    message.push_str(hint);
                }
                return Err(CodeBackendError::refusal("operator_policy", message));
            }
        }
        if !nested_project_scope_allowed(op, self.project.as_deref(), self.fixed_project, &kwargs) {
            let message = if op == CodeToolOp::IndexFolder
                && self.project.is_some()
                && !self.fixed_project
            {
                "Run index_folder in a separate code_execute call without project. On the daemon, pass the returned project_id as project on the next read or edit preview."
            } else {
                "nested project selectors cannot change or fan out from the project pinned by code_execute"
            };
            return Err(CodeBackendError::refusal("project_routing", message));
        }
        if (!self.fixed_project || op == CodeToolOp::CurateKnowledge)
            && op.descriptor().params.contains(&"project")
            && let Some(project) = &self.pinned_project_id
        {
            kwargs.insert("project".to_owned(), Value::String(project.clone()));
        }
        if Instant::now() >= deadline {
            return Err(CodeBackendError::refusal(
                "script_deadline",
                "script deadline elapsed before this nested tool call began",
            ));
        }
        let (response, receiver) = oneshot::channel();
        if op.is_mutating() && !is_preview(op, &kwargs) {
            self.mutation_started.store(true, Ordering::Release);
        }
        self.sender
            .blocking_send(NestedCodeToolCall {
                op,
                kwargs,
                pinned_project_id: self.pinned_project_id.clone(),
                explicit_project: self.project.is_some(),
                checkout_only_open,
                deadline,
                local_project_binding: self.local_project_binding.clone(),
                response,
            })
            .map_err(|_| {
                CodeBackendError::refusal(
                    "tool_dispatch_closed",
                    "nested MCP tool dispatcher closed before the call was sent",
                )
            })?;
        receiver.blocking_recv().map_err(|_| {
            CodeBackendError::refusal(
                "tool_dispatch_closed",
                "nested MCP tool dispatcher closed before returning the result",
            )
        })?
    }
}

fn nested_project_scope_allowed(
    op: CodeToolOp,
    outer_project: Option<&str>,
    fixed_project: bool,
    kwargs: &Map<String, Value>,
) -> bool {
    let has_selector = kwargs.contains_key("project") || kwargs.contains_key("projects");
    if fixed_project && has_selector {
        return false;
    }
    if let Some(project) = outer_project {
        if !op.descriptor().params.contains(&"project") || kwargs.contains_key("projects") {
            return false;
        }
        return match kwargs.get("project") {
            None => true,
            Some(Value::String(selected)) => selected == project,
            Some(_) => false,
        };
    }
    !has_selector
}

fn is_preview(op: CodeToolOp, kwargs: &Map<String, Value>) -> bool {
    match op {
        CodeToolOp::BatchEdit | CodeToolOp::BatchInsert | CodeToolOp::BatchRename => {
            kwargs.get("dry_run").and_then(Value::as_bool) == Some(true)
        }
        CodeToolOp::SecretRemediate => kwargs
            .get("preview")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        CodeToolOp::CurateKnowledge => kwargs.get("apply").and_then(Value::as_bool) != Some(true),
        _ => false,
    }
}

/// Input for `code_search` on `SYMFORGE_SURFACE=code`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema)]
pub struct CodeSearchInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Max matching stubs to return when `query` is set (default 5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Input for `code_execute` on `SYMFORGE_SURFACE=code`.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct CodeExecuteInput {
    /// Python 3.14-subset script calling keyword-only host read functions; final expression is returned as lean text.
    pub code: String,
    /// Project ID/alias (not a path); omit for the active or only project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Optional interpreter feed budget in milliseconds (default 10000, max 30000). On standalone stdio, an on-demand secondary-checkout open waits at most this budget (capped by the script wall deadline); if it expires, the read returns promptly with error kind `checkout_open_pending` and a pending project receipt while the open continues in the background and retry joins the same open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[tool_router(router = code_mode_tool_router, vis = "pub(crate)")]
impl SymForgeServer {
    #[tool(
        name = "code_search",
        description = "Discover code_execute read and guarded action functions with their signatures. Omit query for the function index.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    pub(crate) async fn code_search_tool(
        &self,
        params: Parameters<CodeSearchInput>,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        let limit = params.0.limit.map(|n| (n as usize).max(1));
        let mut text = super::skills::code_workflow_summary();
        let query = params.0.query.as_deref();
        let mut allowed = current_operator_tools();
        let term = query.map(str::trim).unwrap_or_default();
        let indexing = matches!(
            term.to_ascii_lowercase().as_str(),
            "index" | "index_folder" | "reindex" | "refresh"
        );
        let unavailable = (self.daemon_client.is_some() && self.daemon_degraded.lock().degraded)
            || served_index_hint().is_some()
            || match &allowed {
                Some(tools) => !tools.contains("index_folder") || !tools.contains("code_execute"),
                None => standalone_stdio(self),
            };
        if indexing && unavailable {
            return Ok(ResultStatus::new(OutcomeClass::Found)
                .into_call_tool_result(index_recovery_hint(Some(self))));
        }
        let mut read_matches = 0;
        if !indexing && CodeToolOp::from_name(term).is_none() {
            let (stubs, matched) = render_stubs_filtered(query, limit, allowed.as_ref());
            text.push_str(&stubs);
            read_matches = matched;
        }
        let remaining = limit.unwrap_or(5).saturating_sub(read_matches);
        if term.is_empty()
            || (remaining > 0 && crate::codemode::CodeReadOp::from_name(term).is_none())
        {
            if unavailable {
                allowed
                    .get_or_insert_with(|| {
                        crate::codemode::CODE_TOOL_OPS
                            .iter()
                            .map(|op| op.name.to_owned())
                            .collect()
                    })
                    .remove("index_folder");
            }
            text.push_str(&render_tool_stubs(query, Some(remaining), allowed.as_ref()));
        }
        Ok(ResultStatus::new(OutcomeClass::Found).into_call_tool_result(text))
    }

    #[tool(
        name = "code_execute",
        description = "Run a zero-egress Python script chaining repository queries and guarded tool actions; returns the final value as lean text, followed by coverage notices. timeout_ms bounds pending opens.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub(crate) async fn code_execute_tool(
        &self,
        params: Parameters<CodeExecuteInput>,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        let input = params.0;
        if input.code.trim().is_empty() {
            return Ok(ResultStatus::new(OutcomeClass::InvalidRequest)
                .into_call_tool_result("Error: `code` must be a non-empty Python script."));
        }

        let mut request_context = current_request_context();
        let outer_fingerprint = code_execute_fingerprint(&input);
        if let Some(context) = request_context.as_mut() {
            context
                .extensions
                .insert(OuterRequestFingerprint(outer_fingerprint));
        }
        let retry_state = request_context
            .as_ref()
            .and_then(|context| context.extensions.get::<RequestRetryState>())
            .cloned()
            .unwrap_or_default();
        if retry_state.is_retry() {
            let valid = request_context.as_ref().is_some_and(|context| {
                super::elicitation::is_modern_protocol(context)
                    && super::elicitation::supports_form(context)
                    && retry_state.input_responses.is_some()
                    && retry_state.request_state.as_deref().is_some_and(|token| {
                        self.confirmations.outer_matches(token, outer_fingerprint)
                    })
            });
            if !valid {
                return Ok(ResultStatus::new(OutcomeClass::InvalidRequest)
                    .into_call_tool_result(
                        "Confirmation expired or did not match this request. Start a new call. The requested operation did not run.",
                    ));
            }
        }

        let selector = input
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let mut limits = CodeModeLimits {
            allow_spill_files: matches!(self.transport_lane, super::repeat::TransportLane::Stdio),
            lean_output: !std::env::var(CODE_OUTPUT_ENV)
                .is_ok_and(|v| v.eq_ignore_ascii_case("json")),
            ..CodeModeLimits::default()
        };
        if let Some(ms) = input.timeout_ms {
            limits.max_feed_duration = Duration::from_millis(ms);
        }
        let exec_req = ExecuteRequest {
            code: input.code,
            limits: limits.clamped(),
            spill_dir: None,
        };

        // 1. Daemon-proxied server: mirror `proxy_tool_call` routing, evidence clearing,
        //    reconnect-once, and safe HOME fallback refusal when ACTIVE moved off HOME.
        if let Some(daemon_lock) = self.daemon_client.as_ref() {
            let was_degraded = self.daemon_degraded.lock().degraded;
            let (local_fallback_refusal, pinned_project_id, known_daemon_project) = {
                let client = daemon_lock.read().await;
                let has_topology =
                    client.project_root().is_some() || client.activated_root().is_some();
                match selector.as_deref() {
                    Some(sel) => match client.opened_project_for_selector(Some(sel)) {
                        Some((project_id, _, true)) => (None, Some(project_id), true),
                        Some((project_id, _, false)) => (
                            Some(format!(
                                "Error: project_routing: daemon project '{project_id}' cannot \
                                 fall back to adapter HOME project '{}'. Restore daemon routing \
                                 and retry.",
                                client.project_id()
                            )),
                            Some(project_id),
                            true,
                        ),
                        None => (
                            Some(format!(
                                "Error: project_routing: project selector '{sel}' cannot be resolved \
                                 for safe HOME fallback. Restore daemon routing and retry."
                            )),
                            Some(if has_topology {
                                "\0unresolved-project-selector".to_string()
                            } else {
                                sel.to_string()
                            }),
                            false,
                        ),
                    },
                    None => {
                        let active_id = client.active_project_id();
                        (
                            (!client.active_project_is_home()).then(|| {
                                format!(
                                    "Error: project_routing: ACTIVE daemon project '{}' cannot fall \
                                     back to adapter HOME project '{}'. Restore daemon routing and \
                                     retry.",
                                    active_id,
                                    client.project_id()
                                )
                            }),
                            Some(active_id),
                            true,
                        )
                    }
                }
            };

            // Clear stale local HOME evidence before crossing the daemon boundary.
            super::result_status::clear_project_evidence();

            let is_transport_failure =
                |outcome: &crate::codemode::ExecuteOutcome| -> Option<String> {
                    if outcome.status != ExecuteStatus::Error {
                        return None;
                    }
                    let msg = outcome.error.as_ref().map(|e| e.message.as_str())?;
                    msg.contains("daemon_transport:").then(|| msg.to_owned())
                };

            let first_session = daemon_lock.read().await.clone();
            let may_edit = script_may_edit(&exec_req.code);
            // A script that only opens a project is the way out of a lost one. Its
            // reads stay pinned to the project this client expects.
            let expected = pinned_project_id.as_deref().filter(|_| {
                selector.is_none() && (may_edit || !exec_req.code.contains("index_folder"))
            });
            let context = request_context.clone();
            let operator_tools = current_operator_tools();
            let transport_err = match first_session
                .check_before_script(
                    expected,
                    crate::daemon::ACTIVE_PROJECT_CHECK_TIMEOUT,
                    may_edit,
                )
                .await
            {
                crate::daemon::ScriptStart::Refused(refusal) => {
                    return Ok(ResultStatus::new(OutcomeClass::InvalidRequest)
                        .into_call_tool_result(refusal));
                }
                // The script starts once, on the recovered session below: a nested
                // call cannot recover for the calls around it.
                crate::daemon::ScriptStart::Unreachable(error) => error,
                crate::daemon::ScriptStart::Ready => {
                    let (first_outcome, first_mutation_started) = run_against_daemon(
                        self,
                        first_session.clone(),
                        exec_req.clone(),
                        pinned_project_id.clone(),
                        selector.clone(),
                        context.clone(),
                        operator_tools.clone(),
                    )
                    .await?;
                    if input_required_pending(&request_context) {
                        return Ok(confirmation_pending_result());
                    }

                    let Some(transport_err) = is_transport_failure(&first_outcome) else {
                        self.note_daemon_recovered();
                        return render_execute_call_result(first_outcome);
                    };

                    if first_mutation_started {
                        self.note_daemon_failure(first_session.base_url(), transport_err);
                        return render_execute_call_result(first_outcome);
                    }
                    transport_err
                }
            };

            self.note_daemon_failure(first_session.base_url(), transport_err);

            let recovery_project = {
                let client = daemon_lock.read().await;
                let project_id = pinned_project_id
                    .as_deref()
                    .filter(|id| !id.starts_with('\0'))
                    .map(str::to_owned)
                    .unwrap_or_else(|| client.active_project_id());
                let project_name = client.project_name_for_id(&project_id);
                (project_id, project_name)
            };
            let recovery_flight_active = self.daemon_recovery_in_flight();
            let cooling = was_degraded
                && self
                    .daemon_degraded
                    .lock()
                    .last_reconnect_attempt
                    .map(|attempt| attempt.elapsed() < super::DAEMON_RECONNECT_COOLDOWN)
                    .unwrap_or(false);
            if cooling && !recovery_flight_active {
                if let Some(refusal) = local_fallback_refusal {
                    super::result_status::clear_project_evidence();
                    return Ok(ResultStatus::new(OutcomeClass::InvalidRequest)
                        .into_call_tool_result(refusal));
                }
                self.ensure_local_index().await;
                self.restore_local_project_evidence();
            } else {
                let (recovery, recovery_budget) = self
                    .wait_for_daemon_read_recovery(false, &first_session)
                    .await;
                match recovery {
                    Ok(super::DaemonRecoveryOutcome::Reconnected) => {
                        self.note_daemon_recovered();
                        let retry_session = daemon_lock.read().await.clone();
                        let (retry_outcome, retry_mutation_started) = run_against_daemon(
                            self,
                            retry_session.clone(),
                            exec_req.clone(),
                            pinned_project_id,
                            selector.clone(),
                            context,
                            operator_tools,
                        )
                        .await?;
                        if input_required_pending(&request_context) {
                            return Ok(confirmation_pending_result());
                        }
                        if let Some(retry_err) = is_transport_failure(&retry_outcome) {
                            self.note_daemon_failure(retry_session.base_url(), retry_err);
                            if retry_mutation_started {
                                return render_execute_call_result(retry_outcome);
                            }
                            if let Some(refusal) = local_fallback_refusal {
                                super::result_status::clear_project_evidence();
                                return Ok(ResultStatus::new(OutcomeClass::InvalidRequest)
                                    .into_call_tool_result(refusal));
                            }
                            self.ensure_local_index().await;
                            self.restore_local_project_evidence();
                        } else {
                            self.note_daemon_recovered();
                            return render_execute_call_result(retry_outcome);
                        }
                    }
                    Ok(super::DaemonRecoveryOutcome::Failed(reconnect_error)) => {
                        if let Some(refusal) = local_fallback_refusal.clone() {
                            super::result_status::clear_project_evidence();
                            if !known_daemon_project {
                                return Ok(ResultStatus::new(OutcomeClass::InvalidRequest)
                                    .into_call_tool_result(refusal));
                            }
                            let message = super::daemon_recovery_failed_read_error(
                                &recovery_project.1,
                                &recovery_project.0,
                                "code_execute read",
                                &reconnect_error,
                            );
                            return render_daemon_recovery_error("daemon_recovery_failed", message);
                        }
                        self.ensure_local_index().await;
                        self.restore_local_project_evidence();
                    }
                    Err(()) => {
                        super::result_status::clear_project_evidence();
                        if let Some(refusal) = local_fallback_refusal.clone()
                            && !known_daemon_project
                        {
                            return Ok(ResultStatus::new(OutcomeClass::InvalidRequest)
                                .into_call_tool_result(refusal));
                        }
                        let message = super::daemon_recovery_timeout_read_error(
                            &recovery_project.1,
                            &recovery_project.0,
                            "code_execute read",
                            recovery_budget,
                        );
                        return render_daemon_recovery_error("daemon_recovery_timeout", message);
                    }
                }
            }
            if let Some(refusal) = super::stale_connector::refusal(None).await {
                super::result_status::clear_project_evidence();
                return Ok(
                    ResultStatus::new(OutcomeClass::InternalFailure).into_call_tool_result(refusal)
                );
            }
        }

        let context = request_context.clone();
        let request_cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>> =
            request_context.as_ref().map(|context| {
                let ct = context.ct.clone();
                Arc::new(move || ct.is_cancelled()) as Arc<dyn Fn() -> bool + Send + Sync>
            });
        let capabilities = context
            .as_ref()
            .and_then(|context| context.extensions.get::<RequestToolCapabilities>().copied());
        let fixed_project = capabilities.is_some_and(|value| value.fixed_project);
        let (backend, project_binding, fixed_project_key) = {
            let _guard = self.code_mode_activation_lane.lock().await;
            if let Some(refusal) = self.foreign_project_refusal(selector.as_deref()) {
                return Ok(
                    ResultStatus::new(OutcomeClass::InvalidRequest).into_call_tool_result(refusal)
                );
            }
            let shared = self.index.shared();
            let project_binding = Arc::new(Mutex::new(LocalCodeBinding {
                generation: shared.current_project_generation(),
                state_dir: self.capture_project_state_dir(),
            }));
            let repo_root = self.capture_repo_root();
            let fixed_project_key = if fixed_project {
                repo_root.as_deref().map(crate::daemon::project_key)
            } else {
                None
            };
            let authority = self
                .index
                .with_admitted_read_source(|_, _, authority| Arc::clone(authority))
                .ok()
                .flatten();
            let mut backend =
                LocalCodeBackend::new(shared, repo_root, self.project_name.clone(), None)
                    .with_source_authority(authority)
                    .for_project_binding(Arc::clone(&project_binding))
                    .with_shared_checkout_cache(Arc::clone(&self.shared_read_checkout_cache))
                    .with_checkout_open_wait(exec_req.limits.max_feed_duration)
                    .with_request_cancelled(request_cancelled);
            if !fixed_project && selector.is_none() && standalone_stdio(self) {
                backend = backend.with_read_admission(false);
            }
            (backend, project_binding, fixed_project_key)
        };
        let operator_tools = current_operator_tools();
        let pinned_project_id = if fixed_project {
            fixed_project_key
        } else {
            selector.clone()
        };
        let (mut tool_backend, receiver, _) = code_tool_bridge(
            selector.clone(),
            pinned_project_id,
            capabilities
                .map(|value| value.allow_index_folder)
                .unwrap_or(true),
            capabilities.is_some_and(|value| value.fixed_project),
            Some(project_binding),
            operator_tools,
        );

        tool_backend.daemon_fallback = self.daemon_client.is_some();
        let read_calls = Arc::new(AtomicUsize::new(0));
        let worker_read_calls = Arc::clone(&read_calls);
        let worker = tokio::task::spawn_blocking(move || {
            let backend = CountingReadBackend {
                inner: backend,
                read_calls: worker_read_calls,
            };
            execute_script_with_tools(&exec_req, &backend, &tool_backend)
        });
        if let Some(context) = context {
            drive_nested_tool_calls(self, receiver, context, read_calls).await;
        } else {
            drop(receiver);
        }
        let outcome = worker.await.map_err(|join| {
            rmcp::ErrorData::internal_error(format!("code_execute worker panicked: {join}"), None)
        })?;
        if input_required_pending(&request_context) {
            return Ok(confirmation_pending_result());
        }

        render_execute_call_result(outcome)
    }
}

const WITHHELD_FILES_MEANING: &str = "withheld_files counts files in this call's search scope that had no searchable text, such as oversized files or files awaiting verification after restore. They may or may not contain matches. withheld_listed reports up to 10 distinct paths and their reasons across the entire execution. Files with detected secret values are searchable with the values masked; secret_findings lists the detections.";

fn render_daemon_recovery_error(
    kind: &str,
    message: String,
) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
    let outcome = crate::codemode::ExecuteOutcome {
        status: ExecuteStatus::Error,
        value: None,
        stdout: String::new(),
        calls: 0,
        notices: Vec::new(),
        receipts: Vec::new(),
        duration_ms: 0,
        output_bytes: 0,
        truncated: None,
        spill_path: None,
        total_bytes: None,
        error: Some(crate::codemode::ExecuteErrorInfo {
            kind: kind.to_string(),
            exception_type: "DaemonRecoveryTimeout".to_string(),
            message: message.clone(),
            traceback: None,
        }),
        notes: vec![message],
        partial: None,
        failed_calls: 0,
        missed_calls: 0,
        failure_kinds: vec![kind.to_string()],
        lean_text: None,
    };
    render_execute_call_result(outcome)
}

fn render_execute_call_result(
    mut outcome: crate::codemode::ExecuteOutcome,
) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
    use super::result_status::{
        AnswerFreshnessState, clear_project_evidence, record_project_evidence,
    };
    use std::fmt::Write as _;

    clear_project_evidence();
    if let Some(evidence) = outcome.common_project_evidence() {
        record_project_evidence(evidence);
    }
    let class = outcome.outcome_class();
    let text = if let Some(mut text) = outcome.lean_text.take() {
        if !outcome.receipts.is_empty() {
            text.push_str("\n\nSource receipts");
        }
        for row in &outcome.receipts {
            let _ = write!(text, "\nReceipt #{} {}", row.call, row.op.as_str());
            if let Some(project) = row.receipt.project() {
                let (state, scope) = project.freshness.as_ref().map_or(
                    ("unconfirmed", "unavailable"),
                    |freshness| {
                        let state = match freshness.state {
                            AnswerFreshnessState::Current => "current",
                            AnswerFreshnessState::Unconfirmed => "unconfirmed",
                            AnswerFreshnessState::SnapshotOnly => "snapshot_only",
                        };
                        (state, freshness.scope.as_str())
                    },
                );
                let _ = write!(
                    text,
                    " root={:?} generation={} {state} scope={scope}",
                    project.canonical_root.as_deref().unwrap_or_default(),
                    project.generation,
                );
                if let Some(reason) = project.freshness.as_ref().and_then(|f| f.reason.as_deref()) {
                    let _ = write!(text, " reason={reason}");
                }
            } else {
                text.push_str(" unavailable");
            }
        }
        if !outcome.notices.is_empty() {
            // Keep notices visible even in clients that display only the first text block.
            text.push_str("\n\nHost-call completeness: ");
            let mut suffix = serde_json::json!({"notices": outcome.notices});
            if outcome
                .notices
                .iter()
                .any(|n| n.completeness.withheld_files > 0)
            {
                suffix["withheld_files_meaning"] = serde_json::json!(WITHHELD_FILES_MEANING);
            }
            text.push_str(&suffix.to_string());
        }
        text
    } else {
        serde_json::to_string_pretty(&outcome)
            .unwrap_or_else(|e| format!("{{\"status\":\"error\",\"message\":\"{e}\"}}"))
    };
    let mut result = ResultStatus::new(class).into_call_tool_result(text);
    if let Some(meta) = result.meta.as_mut() {
        let mut counters = serde_json::json!({
            "calls": outcome.calls,
            "duration_ms": outcome.duration_ms,
            "output_bytes": outcome.output_bytes,
            "notices": outcome.notices,
            "receipts": outcome.receipts,
        });
        if !outcome.notes.is_empty() {
            counters["notes"] = serde_json::json!(outcome.notes);
        }
        meta.0.insert(CODE_EXECUTE_META_KEY.to_string(), counters);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_that_names_an_editing_operation_may_edit() {
        assert!(script_may_edit("rename = batch_rename\nrename(name=\"a\")"));
        assert!(script_may_edit("index_folder(path=\"/p\")\nbatch_edit()"));
        assert!(!script_may_edit("index_folder(path=\"/p\")"));
        assert!(!script_may_edit("search_symbols(query=\"a\")"));
    }

    fn outcome_with_failures(
        calls: usize,
        failed: usize,
        kinds: &[&str],
    ) -> crate::codemode::ExecuteOutcome {
        crate::codemode::ExecuteOutcome {
            status: ExecuteStatus::Ok,
            value: Some(serde_json::json!([])),
            stdout: String::new(),
            calls,
            notices: Vec::new(),
            receipts: Vec::new(),
            duration_ms: 0,
            output_bytes: 2,
            truncated: None,
            spill_path: None,
            total_bytes: None,
            error: None,
            notes: kinds
                .iter()
                .map(|kind| format!("call 1 search_symbols: {kind}: x"))
                .collect(),
            partial: None,
            failed_calls: failed,
            missed_calls: 0,
            failure_kinds: kinds.iter().map(|kind| (*kind).to_owned()).collect(),
            lean_text: Some("[]".to_owned()),
        }
    }

    fn class_of(result: &rmcp::model::CallToolResult) -> serde_json::Value {
        result.meta.as_ref().unwrap().0[super::super::result_status::RESULT_STATUS_META_KEY]
            ["outcome_class"]
            .clone()
    }

    #[test]
    fn only_typed_batch_dry_run_calls_are_preview_exemptions() {
        let dry_run =
            serde_json::from_value::<Map<String, Value>>(serde_json::json!({"dry_run": true}))
                .unwrap();
        let preview =
            serde_json::from_value::<Map<String, Value>>(serde_json::json!({"preview": true}))
                .unwrap();
        assert!(is_preview(CodeToolOp::BatchEdit, &dry_run));
        assert!(is_preview(CodeToolOp::BatchInsert, &dry_run));
        assert!(is_preview(CodeToolOp::BatchRename, &dry_run));
        assert!(!is_preview(CodeToolOp::BatchEdit, &preview));
        assert!(!is_preview(CodeToolOp::AnalyzeFileImpact, &dry_run));
        assert!(!is_preview(CodeToolOp::IndexFolder, &dry_run));
        assert!(is_preview(CodeToolOp::SecretRemediate, &Map::new()));
        assert!(!is_preview(
            CodeToolOp::SecretRemediate,
            &serde_json::from_value(serde_json::json!({"preview": false})).unwrap()
        ));
        assert!(is_preview(CodeToolOp::CurateKnowledge, &Map::new()));
        assert!(!is_preview(
            CodeToolOp::CurateKnowledge,
            &serde_json::from_value(serde_json::json!({"apply": true})).unwrap()
        ));
    }

    fn refusal_for(op: CodeToolOp, kwargs: serde_json::Value) -> CodeBackendError {
        let (backend, _receiver, _mutation_started) =
            code_tool_bridge(None, None, true, false, None, None);
        match backend.execute_tool(
            op,
            kwargs.as_object().expect("object kwargs").clone(),
            Instant::now() + std::time::Duration::from_secs(5),
        ) {
            Err(refusal) => refusal,
            Ok(_) => panic!("{} must be refused without operator tools", op.as_str()),
        }
    }

    #[test]
    fn index_folder_refusal_does_not_promise_a_preview() {
        let refusal = refusal_for(
            CodeToolOp::IndexFolder,
            serde_json::json!({"path": "somewhere"}),
        );
        assert_eq!(refusal.kind, "operator_policy");
        for hint in [
            "SYMFORGE_TOOLS",
            "index_folder(",
            "add=True",
            "Git root",
            "without project",
        ] {
            assert!(
                refusal.message.contains(hint),
                "missing {hint} in {refusal}"
            );
        }
        for op in [CodeToolOp::AnalyzeFileImpact, CodeToolOp::CheckpointNow] {
            let denied = refusal_for(op, serde_json::json!({}));
            assert_eq!(denied.kind, "operator_policy");
            assert!(!denied.message.contains("preview"), "{denied}");
        }
        assert!(
            !refusal.message.contains("preview remains available"),
            "{refusal}"
        );
        let refusal = refusal_for(CodeToolOp::BatchEdit, serde_json::json!({"edits": []}));
        assert_eq!(refusal.kind, "operator_policy");
        assert!(
            refusal.message.contains("preview remains available"),
            "{refusal}"
        );
    }

    #[test]
    fn restricted_connections_only_suggest_available_actions() {
        let (fixed, _, _) = code_tool_bridge(None, None, false, true, None, None);
        assert!(fixed.empty_index_note().unwrap().contains("alias"));
        let tools = Some(["code_execute".to_owned()].into_iter().collect());
        let (restricted, _, _) = code_tool_bridge(None, None, true, false, None, tools);
        let hint = restricted.empty_index_note().unwrap();
        assert!(hint.contains("open project") && !hint.contains("index_folder"));
        let denied = restricted
            .execute_tool(
                CodeToolOp::BatchEdit,
                Map::new(),
                Instant::now() + std::time::Duration::from_secs(5),
            )
            .expect_err("the connection does not allow batch edits");
        assert_eq!(denied.kind, "operator_policy");
        assert!(!denied.message.contains("preview"), "{denied}");
    }

    #[tokio::test]
    async fn empty_daemon_fallback_requires_restoring_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let client = crate::daemon::DaemonSessionClient::new_for_test_at(
            "http://127.0.0.1:0".to_owned(),
            "home".to_owned(),
            "session".to_owned(),
            "fixture".to_owned(),
            crate::domain::ControlStateDir::new(dir.path().to_path_buf()),
        );
        let server = SymForgeServer::new_daemon_proxy(client);
        {
            let mut state = server.daemon_degraded.lock();
            state.degraded = true;
            state.last_reconnect_attempt = Some(Instant::now());
        }
        let result = server
            .code_execute_tool(Parameters(CodeExecuteInput {
                code: "search_symbols(query='later')".to_owned(),
                project: None,
                timeout_ms: None,
            }))
            .await
            .unwrap();
        let response = serde_json::to_value(result).unwrap();
        let text = response["content"][0]["text"].as_str().unwrap();
        for hint in [text, &index_recovery_hint(Some(&server))] {
            assert!(hint.contains("daemon") && hint.contains("retry"), "{hint}");
            assert!(
                !hint.contains("repo_map(") && !hint.contains("add=True"),
                "{hint}"
            );
        }
    }

    #[tokio::test]
    async fn single_project_code_mode_requires_nested_index_permission() {
        use crate::protocol::surface_probe::{SurfaceProfile, with_connection_surface};

        let (server, _, _) = code_tool_bridge(None, None, true, true, None, None);
        with_connection_surface(Some(SurfaceProfile::Code), async {
            let hint = server.empty_index_note().unwrap();
            assert!(
                hint.contains("SYMFORGE_TOOLS") && !hint.contains("directly"),
                "{hint}"
            );
        })
        .await;
    }

    #[test]
    fn opens_that_must_stay_operator_gated_are_refused_without_operator_tools() {
        let plain = tempfile::TempDir::new().unwrap();
        let plain_path = plain.path().display().to_string();
        let cases = [
            serde_json::json!({"path": plain_path}),
            serde_json::json!({"path": plain_path, "add": false}),
            serde_json::json!({"path": plain_path, "add": "false"}),
            serde_json::json!({"path": plain_path, "add": "0"}),
            serde_json::json!({"path": plain_path, "add": true}),
        ];
        for kwargs in cases {
            let refusal = refusal_for(CodeToolOp::IndexFolder, kwargs.clone());
            assert_eq!(refusal.kind, "operator_policy", "{kwargs}: {refusal}");
        }
        let refusal = refusal_for(
            CodeToolOp::BatchEdit,
            serde_json::json!({"edits": [], "dry_run": false}),
        );
        assert_eq!(refusal.kind, "operator_policy", "{refusal}");
    }

    fn git_checkout_dir() -> tempfile::TempDir {
        let dir = tempfile::Builder::new().prefix("gate-").tempdir().unwrap();
        let output = crate::process_util::hidden_command("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .output()
            .expect("git init");
        assert!(output.status.success());
        dir
    }

    fn gate_verdict(kwargs: serde_json::Value, allow_index_folder: bool) -> CodeBackendError {
        let (backend, receiver, _mutation_started) =
            code_tool_bridge(None, None, allow_index_folder, false, None, None);
        drop(receiver);
        backend
            .execute_tool(
                CodeToolOp::IndexFolder,
                kwargs.as_object().expect("object kwargs").clone(),
                Instant::now() + std::time::Duration::from_secs(5),
            )
            .expect_err("a closed dispatcher or a refusal")
    }

    #[test]
    fn an_additive_open_of_a_git_checkout_root_passes_the_gate() {
        let checkout = git_checkout_dir();
        let verdict = gate_verdict(
            serde_json::json!({"path": checkout.path().display().to_string(), "add": true}),
            true,
        );
        assert_eq!(verdict.kind, "tool_dispatch_closed", "{verdict}");
    }

    #[test]
    fn the_gate_exemption_needs_a_strict_true_and_a_checkout_root() {
        let checkout = git_checkout_dir();
        let root = checkout.path().display().to_string();
        let subfolder = checkout.path().join("src");
        std::fs::create_dir(&subfolder).unwrap();
        let plain = tempfile::Builder::new().prefix("gate-").tempdir().unwrap();
        let credential_parent = tempfile::Builder::new().prefix("gate-").tempdir().unwrap();
        let credential = credential_parent.path().join(".ssh");
        std::fs::create_dir(&credential).unwrap();
        assert!(
            crate::process_util::hidden_command("git")
                .args(["init", "--quiet"])
                .current_dir(&credential)
                .output()
                .unwrap()
                .status
                .success()
        );
        let cases = [
            serde_json::json!({"path": root, "add": "true"}),
            serde_json::json!({"path": root, "add": "yes"}),
            serde_json::json!({"path": root, "add": "1"}),
            serde_json::json!({"path": root, "add": 1}),
            serde_json::json!({"path": root, "add": null}),
            serde_json::json!({"path": root}),
            serde_json::json!({"path": subfolder.display().to_string(), "add": true}),
            serde_json::json!({"path": plain.path().display().to_string(), "add": true}),
            serde_json::json!({"path": credential.display().to_string(), "add": true}),
            serde_json::json!({"path": "relative/path", "add": true}),
            serde_json::json!({"add": true}),
        ];
        for kwargs in cases {
            let verdict = gate_verdict(kwargs.clone(), true);
            assert_eq!(verdict.kind, "operator_policy", "{kwargs}: {verdict}");
        }
    }

    #[test]
    fn an_admitted_open_still_meets_the_fixed_project_refusal() {
        let checkout = git_checkout_dir();
        let verdict = gate_verdict(
            serde_json::json!({"path": checkout.path().display().to_string(), "add": true}),
            false,
        );
        assert_eq!(verdict.kind, "operator_policy", "{verdict}");
        assert!(verdict.message.contains("fixed-project"), "{verdict}");
        let plain = tempfile::Builder::new().prefix("gate-").tempdir().unwrap();
        let verdict = gate_verdict(
            serde_json::json!({"path": plain.path().display().to_string()}),
            false,
        );
        assert!(verdict.message.contains("fixed-project"), "{verdict}");
    }

    #[test]
    fn a_linked_folder_is_not_admitted_as_a_checkout_root() {
        let checkout = git_checkout_dir();
        let parent = tempfile::Builder::new().prefix("gate-").tempdir().unwrap();
        let link = parent.path().join("linked");
        #[cfg(windows)]
        assert!(
            crate::process_util::hidden_command("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(checkout.path())
                .output()
                .unwrap()
                .status
                .success()
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(checkout.path(), &link).unwrap();
        let verdict = gate_verdict(
            serde_json::json!({"path": link.display().to_string(), "add": true}),
            true,
        );
        assert_eq!(verdict.kind, "operator_policy", "{verdict}");
    }

    #[test]
    fn nested_project_selectors_cannot_escape_the_pinned_route() {
        let empty = Map::new();
        let other_project =
            serde_json::from_value::<Map<String, Value>>(serde_json::json!({"project": "sibling"}))
                .unwrap();
        let fan_out = serde_json::from_value::<Map<String, Value>>(
            serde_json::json!({"projects": ["sibling"]}),
        )
        .unwrap();
        assert!(nested_project_scope_allowed(
            CodeToolOp::BatchEdit,
            Some("home"),
            false,
            &empty
        ));
        assert!(!nested_project_scope_allowed(
            CodeToolOp::BatchEdit,
            Some("home"),
            false,
            &other_project
        ));
        assert!(!nested_project_scope_allowed(
            CodeToolOp::BatchEdit,
            Some("home"),
            false,
            &fan_out
        ));
        assert!(!nested_project_scope_allowed(
            CodeToolOp::Conventions,
            Some("home"),
            false,
            &empty
        ));
        assert!(!nested_project_scope_allowed(
            CodeToolOp::BatchEdit,
            None,
            false,
            &other_project
        ));
        assert!(!nested_project_scope_allowed(
            CodeToolOp::BatchEdit,
            None,
            true,
            &other_project
        ));
    }

    #[test]
    fn a_script_whose_calls_never_ran_is_not_an_empty_answer() {
        for (kinds, expected) in [
            (&["index_loading"][..], "internal_failure"),
            (&["index_empty"][..], "internal_failure"),
            (&["index_degraded"][..], "internal_failure"),
            (&["invalid_request"][..], "invalid_request"),
            (&["policy_withheld"][..], "invalid_request"),
            (&["ambiguous_symbol"][..], "ambiguous"),
            (&["not_found", "index_loading"][..], "internal_failure"),
            (&["not_found", "invalid_request"][..], "invalid_request"),
        ] {
            let result = render_execute_call_result(outcome_with_failures(2, 2, kinds)).unwrap();
            assert_eq!(class_of(&result), expected, "{kinds:?}");
            assert_eq!(
                result.content[0].as_text().expect("text").text,
                "[]",
                "{kinds:?}"
            );
        }
        for kinds in [&["index_loading"][..], &["not_found"][..], &[][..]] {
            let mut outcome = outcome_with_failures(2, kinds.len(), kinds);
            outcome.status = ExecuteStatus::Error;
            outcome.value = None;
            outcome.error = Some(crate::codemode::ExecuteErrorInfo {
                kind: "python_exception".to_owned(),
                exception_type: "ZeroDivisionError".to_owned(),
                message: "division by zero".to_owned(),
                traceback: None,
            });
            let result = render_execute_call_result(outcome).unwrap();
            assert_eq!(
                class_of(&result),
                "invalid_request",
                "stopped script {kinds:?}"
            );
            assert_eq!(result.is_error, Some(true), "stopped script {kinds:?}");
        }
    }

    #[test]
    fn a_partly_failed_script_is_found_and_an_all_not_found_one_is_not_found() {
        let result =
            render_execute_call_result(outcome_with_failures(2, 1, &["not_found"])).unwrap();
        assert_eq!(class_of(&result), "found");
        let result =
            render_execute_call_result(outcome_with_failures(2, 2, &["not_found"])).unwrap();
        assert_eq!(class_of(&result), "not_found");
    }
}

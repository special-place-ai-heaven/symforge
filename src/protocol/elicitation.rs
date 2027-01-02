use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ClientResult, ElicitRequest, ElicitRequestParams,
    ElicitResult, ElicitationAction, ElicitationSchema, InputRequest, InputRequiredResult,
    ProtocolVersion, ServerRequest,
};
use rmcp::service::{PeerRequestOptions, RequestContext, RoleServer};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use crate::live_index::LiveIndex;
use crate::live_index::query::{SymbolSelectorMatch, resolve_symbol_selector};
use crate::stel::{StelEditOp, StelEditRequest};

use super::SymForgeServer;
use super::edit::{
    BatchEditInput, BatchInsertInput, BatchRenameInput, DeleteSymbolInput, EditOperation,
    EditWithinSymbolInput, InsertSymbolInput, ReplaceSymbolBodyInput,
};
use super::result_status::{self, OutcomeClass, ResultStatus};
use super::tools::{IndexFolderInput, resolve_index_folder_binding};

const CONFIRMATION: &str = "confirm";
const CONFIRMATION_TTL: Duration = Duration::from_secs(120);
const MAX_PENDING: usize = 128;
const EDIT_LINES: usize = 200;
const EDIT_BYTES: usize = 64 * 1024;
const EDIT_TARGETS: usize = 20;
const INDEX_FILES: usize = 1_000;
const INDEX_ENTRIES: usize = 4_000;
const MAX_PROMPT_CHARS: usize = 2_048;
const MAX_PROMPT_PATH_CHARS: usize = 512;
const LARGE_EDIT: &str = "Apply this structural edit? Its requested or indexed scope exceeds the confirmation threshold.";
const UNMEASURED_EDIT: &str =
    "Apply this structural edit? The existing source scope could not be measured in this session.";

struct PendingConfirmation {
    fingerprint: [u8; 32],
    outer: Option<[u8; 32]>,
    expiry: Instant,
}

#[derive(Default)]
pub(super) struct Confirmations {
    pending: Mutex<HashMap<String, PendingConfirmation>>,
}

impl Confirmations {
    fn issue(&self, fingerprint: [u8; 32], outer: Option<[u8; 32]>) -> Option<String> {
        let db = rusqlite::Connection::open_in_memory().ok()?;
        let token = db
            .query_row("SELECT lower(hex(randomblob(32)))", [], |row| {
                row.get::<_, String>(0)
            })
            .ok()?;
        let now = Instant::now();
        let mut pending = self.pending.lock();
        pending.retain(|_, entry| entry.expiry > now);
        if pending.len() >= MAX_PENDING {
            return None;
        }
        pending.insert(
            token.clone(),
            PendingConfirmation {
                fingerprint,
                outer,
                expiry: now + CONFIRMATION_TTL,
            },
        );
        Some(token)
    }

    fn consume(&self, token: &str, fingerprint: [u8; 32]) -> bool {
        let mut pending = self.pending.lock();
        if pending
            .get(token)
            .is_some_and(|entry| entry.fingerprint == fingerprint && entry.expiry > Instant::now())
        {
            pending.remove(token);
            return true;
        }
        false
    }

    pub(super) fn outer_matches(&self, token: &str, outer: [u8; 32]) -> bool {
        self.pending
            .lock()
            .get(token)
            .is_some_and(|entry| entry.outer == Some(outer) && entry.expiry > Instant::now())
    }
}

pub(super) fn is_modern_protocol(context: &RequestContext<RoleServer>) -> bool {
    context
        .protocol_version()
        .as_ref()
        .is_some_and(|version| version >= &ProtocolVersion::V_2026_07_28)
}

pub(super) fn supports_form(context: &RequestContext<RoleServer>) -> bool {
    let modern = is_modern_protocol(context);
    let legacy_stdio = context
        .protocol_version()
        .as_ref()
        .is_some_and(|version| version >= &ProtocolVersion::V_2025_06_18)
        && context
            .extensions
            .get::<axum::http::request::Parts>()
            .is_none();
    (modern || legacy_stdio)
        && context
            .client_capabilities()
            .and_then(|capabilities| capabilities.elicitation)
            .is_some_and(|capability| capability.form.is_some() || capability.url.is_none())
}

struct ProbeStopGuard(Arc<AtomicBool>);

impl Drop for ProbeStopGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) async fn confirm(
    server: &SymForgeServer,
    request: &CallToolRequestParams,
    context: &RequestContext<RoleServer>,
) -> Option<CallToolResponse> {
    let tool = request.name.as_ref();
    if !matches!(
        tool,
        "index_folder"
            | "symforge_edit"
            | "replace_symbol_body"
            | "insert_symbol"
            | "delete_symbol"
            | "edit_within_symbol"
            | "batch_edit"
            | "batch_insert"
            | "batch_rename"
    ) {
        return None;
    }
    let modern = is_modern_protocol(context);
    let supports_form = supports_form(context);
    let retry = request.request_state.is_some() || request.input_responses.is_some();
    if !retry && (!supports_form || operator_approved_everything()) {
        return None;
    }

    let probe_stop = (tool == "index_folder").then(|| Arc::new(AtomicBool::new(false)));
    let _probe_stop_guard = probe_stop
        .as_ref()
        .map(|stop| ProbeStopGuard(Arc::clone(stop)));

    let target = confirmation_target(server, request).await;
    let nested = crate::protocol::code_mode_tools::nested_confirmation_binding();
    let outer = nested.and_then(|binding| binding.outer_fingerprint);
    let fingerprint = || {
        let bytes =
            serde_json::to_vec(&(tool, &request.arguments, target.as_deref()?, outer)).ok()?;
        Some(crate::hash::digest(&bytes))
    };
    let reply: Result<(), String> = if retry {
        let matched = modern
            && supports_form
            && fingerprint().is_some_and(|digest| {
                request
                    .request_state
                    .as_deref()
                    .is_some_and(|token| server.confirmations.consume(token, digest))
            });
        if !matched {
            Err("Confirmation expired or did not match this request. Start a new call.".to_owned())
        } else {
            let result = request
                .input_responses
                .as_ref()
                .and_then(|responses| responses.get(CONFIRMATION))
                .and_then(|response| ElicitResult::deserialize(response).ok());
            answer(result).map_err(str::to_owned)
        }
    } else {
        let root = target.as_deref()?;
        let message = if tool == "index_folder" {
            let path = root.to_path_buf();
            let stop = Arc::clone(probe_stop.as_ref().expect("index_folder probe stop flag"));
            let probe_stop = Arc::clone(&stop);
            let probe = tokio::task::spawn_blocking(move || probe_index_root(&path, &probe_stop));
            let reason = match tokio::time::timeout(Duration::from_secs(5), probe).await {
                Ok(Ok(Some(reason))) => reason,
                Ok(Ok(None)) => return None,
                Ok(Err(_)) => {
                    stop.store(true, Ordering::Release);
                    "Index this directory? The size check could not complete."
                }
                Err(_) => {
                    stop.store(true, Ordering::Release);
                    "Index this directory? The size check did not finish within its time limit."
                }
            };
            index_confirmation_message(reason, root)
        } else {
            let index = server.index.data_plane().read();
            let local = (index.indexed_root.as_deref() == Some(root)).then_some(index.as_ref());
            edit_confirmation(tool, request.arguments.as_ref()?, local, Some(root))?
        };
        let params = ElicitRequestParams::FormElicitationParams {
            meta: None,
            message: message.to_string(),
            requested_schema: ElicitationSchema::new(Default::default()),
        };
        let form = ElicitRequest::new(params);
        if context.ct.is_cancelled() {
            Err("Confirmation was canceled.".to_owned())
        } else if modern {
            if nested.is_some_and(|binding| !binding.allow_input_required) {
                Err(format!(
                    "{message} Code Mode cannot request interactive confirmation after earlier host operations; run {tool} by itself in a fresh code_execute call."
                ))
            } else {
                let issued =
                    fingerprint().and_then(|digest| server.confirmations.issue(digest, outer));
                match issued {
                    Some(token) => {
                        let input =
                            [(CONFIRMATION.to_string(), InputRequest::Elicitation(form))].into();
                        return Some(InputRequiredResult::new(Some(input), Some(token)).into());
                    }
                    None => Err("Confirmation could not be issued. Start a new call.".to_owned()),
                }
            }
        } else {
            let result = tokio::select! {
                biased;
                _ = context.ct.cancelled() => None,
                result = async {
                    context.peer
                        .send_request_with_option(
                            ServerRequest::ElicitRequest(form),
                            PeerRequestOptions::with_timeout(CONFIRMATION_TTL),
                        )
                        .await
                        .ok()?
                        .await_response()
                        .await
                        .ok()
                } => result,
            };
            match result {
                Some(ClientResult::ElicitResult(result)) => {
                    if confirmation_target(server, request).await != target {
                        Err(
                            "The target changed while awaiting confirmation. Start a new call."
                                .to_owned(),
                        )
                    } else {
                        answer(Some(result)).map_err(str::to_owned)
                    }
                }
                _ => answer(None).map_err(str::to_owned),
            }
        }
    };
    let error = if context.ct.is_cancelled() {
        "Confirmation was canceled.".to_owned()
    } else {
        reply.err()?
    };
    let evidence = server
        .initial_project_evidence_for_call(request.arguments.as_ref())
        .await;
    let result = result_status::with_project_evidence_scope(evidence, async {
        ResultStatus::new(OutcomeClass::InvalidRequest)
            .into_call_tool_result(format!("{error} The requested operation did not run."))
    })
    .await;
    Some(result.into())
}

fn answer(result: Option<ElicitResult>) -> Result<(), &'static str> {
    match result.map(|result| result.action) {
        Some(ElicitationAction::Accept) => Ok(()),
        Some(ElicitationAction::Decline) => Err("Confirmation was declined."),
        Some(ElicitationAction::Cancel) => Err("Confirmation was canceled."),
        _ => Err(
            "Confirmation was not received. The operator can approve every confirmation \
             beforehand: see SYMFORGE_CONFIRMATIONS in the README.",
        ),
    }
}

/// The operator's standing yes, for clients that never answer a prompt. It is
/// read on each call, so it takes effect without a restart.
fn operator_approved_everything() -> bool {
    std::env::var("SYMFORGE_CONFIRMATIONS").map_or_else(
        |_| {
            crate::paths::global_symforge_home()
                .is_ok_and(|home| confirmations_file_says_never(&home))
        },
        |value| value.trim() == "never",
    )
}

fn confirmations_file_says_never(home: &Path) -> bool {
    std::fs::read_to_string(home.join("confirmations"))
        .is_ok_and(|text| text.trim_start_matches('\u{feff}').trim() == "never")
}

async fn confirmation_target(
    server: &SymForgeServer,
    request: &CallToolRequestParams,
) -> Option<PathBuf> {
    let arguments = request.arguments.as_ref()?;
    if request.name.as_ref() == "index_folder" {
        let input: IndexFolderInput = decode(arguments)?;
        if input.add == Some(true) && server.daemon_client.is_none() {
            return None;
        }
        return resolve_index_folder_binding(&input)
            .ok()
            .map(|binding| binding.canonical_root);
    }
    let selector = arguments.get("project").and_then(Value::as_str);
    if let Some(client) = server.daemon_client.as_ref() {
        return client
            .read()
            .await
            .opened_project_for_selector(selector)
            .map(|(_, root, _)| root);
    }
    if server.foreign_project_refusal(selector).is_some() {
        return None;
    }
    server.capture_repo_root()
}

fn index_confirmation_message(reason: &str, root: &Path) -> String {
    let folder = bounded_prompt_path(
        &dunce::simplified(root).to_string_lossy(),
        MAX_PROMPT_PATH_CHARS,
    );
    finalize_prompt(format!("{reason} Folder: {folder}."))
}

fn is_unicode_format(ch: char) -> bool {
    matches!(
        ch as u32,
        0x00AD | 0x061C | 0x06DD | 0x070F | 0x08E2 | 0x180E | 0xFEFF | 0x110BD | 0x110CD | 0xE0001
    ) || matches!(
        ch as u32,
        0x0600..=0x0605
            | 0x0890..=0x0891
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFFF9..=0xFFFB
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0020..=0xE007F
    )
}

fn sanitize_prompt_text(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_control() || is_unicode_format(ch) {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

fn bounded_prompt_path(raw: &str, max_chars: usize) -> String {
    let clean = sanitize_prompt_text(raw);
    let count = clean.chars().count();
    let max_chars = max_chars.max(8);
    if count <= max_chars {
        return clean;
    }
    let keep = max_chars - 3;
    let head_chars = keep / 2;
    let tail_chars = keep - head_chars;
    let head: String = clean.chars().take(head_chars).collect();
    let tail: String = clean.chars().skip(count - tail_chars).collect();
    format!("{head}...{tail}")
}

fn finalize_prompt(message: String) -> String {
    let clean = sanitize_prompt_text(&message);
    if clean.chars().count() <= MAX_PROMPT_CHARS {
        clean
    } else {
        clean.chars().take(MAX_PROMPT_CHARS).collect()
    }
}

fn probe_index_root(root: &Path, stop: &Arc<AtomicBool>) -> Option<&'static str> {
    let candidate_root = root.to_path_buf();
    let matcher = crate::discovery::load_ignore_matcher(root);
    let filter_stop = Arc::clone(stop);
    let mut walk = ignore::WalkBuilder::new(root);
    walk.standard_filters(false).filter_entry(move |entry| {
        if filter_stop.load(Ordering::Acquire) {
            return true;
        }
        let Ok(relative) = entry.path().strip_prefix(&candidate_root) else {
            return false;
        };
        !crate::discovery::path_is_hard_scope_excluded(relative)
            && !crate::discovery::is_under_repo_root_build_dir(&relative.to_string_lossy(), None)
            && !matcher.as_ref().is_some_and(|matcher| {
                let directory = entry.file_type().is_some_and(|kind| kind.is_dir());
                matcher.admission.lock().is_ignored(relative, directory)
            })
    });
    let mut inspected = 0usize;
    let mut files = 0usize;
    for entry in walk.build() {
        if stop.load(Ordering::Acquire) {
            return None;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        if relative.as_os_str().is_empty() {
            continue;
        }
        inspected += 1;
        if inspected >= INDEX_ENTRIES {
            return Some("Index this directory? The size check reached its inspection limit.");
        }
        if entry.file_type().is_some_and(|kind| kind.is_file()) {
            files += 1;
            if files > INDEX_FILES {
                return Some("Index this directory with more than 1,000 candidate files?");
            }
        }
    }
    None
}

fn decode<T: DeserializeOwned>(args: &Map<String, Value>) -> Option<T> {
    serde_json::from_value(Value::Object(args.clone())).ok()
}

#[derive(Clone, Copy, Default)]
struct EditSize {
    lines: usize,
    bytes: usize,
}

impl EditSize {
    fn of(text: &str) -> Self {
        Self {
            lines: text.lines().take(EDIT_LINES + 1).count(),
            bytes: text.len(),
        }
    }

    fn add(self, other: Self) -> Self {
        Self {
            lines: self.lines.saturating_add(other.lines),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }

    fn repeated(self, count: usize) -> Self {
        Self {
            lines: self.lines.saturating_mul(count),
            bytes: self.bytes.saturating_mul(count),
        }
    }

    fn large(self) -> bool {
        self.lines > EDIT_LINES || self.bytes > EDIT_BYTES
    }
}

fn indexed_symbol<'a>(
    index: Option<&'a LiveIndex>,
    path: &str,
    name: &str,
    kind: Option<&str>,
    line: Option<u32>,
) -> Option<&'a str> {
    let file = index?.get_file(path)?;
    let SymbolSelectorMatch::Selected(_, symbol) = resolve_symbol_selector(file, name, kind, line)
    else {
        return None;
    };
    let (start, end) = symbol.byte_range;
    std::str::from_utf8(file.content.get(start as usize..end as usize)?).ok()
}

fn working_index<'a>(
    index: Option<&'a LiveIndex>,
    working_directory: Option<&str>,
) -> Option<&'a LiveIndex> {
    index.filter(|index| {
        working_directory
            .is_none_or(|directory| index.indexed_root.as_deref() == Some(Path::new(directory)))
    })
}

fn distinct_prompt_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut distinct = Vec::new();
    for path in paths {
        if seen.insert(path) {
            distinct.push(path.to_owned());
        }
    }
    distinct
}

fn prompt_file_count(count: usize) -> String {
    format!("{count} file{}", if count == 1 { "" } else { "s" })
}

fn edit_prompt_operation_and_paths(tool: &str, args: &Map<String, Value>) -> (String, Vec<String>) {
    let single_path = |path: String| (tool.to_owned(), vec![path]);
    match tool {
        "symforge_edit" => decode::<StelEditRequest>(args)
            .map(|input| {
                let op = match input.op.unwrap_or_default() {
                    StelEditOp::Replace => "replace",
                    StelEditOp::InsertBefore => "insert_before",
                    StelEditOp::InsertAfter => "insert_after",
                    StelEditOp::EditWithin => "edit_within",
                };
                (format!("symforge_edit {op}"), vec![input.path])
            })
            .unwrap_or_else(|| (tool.to_owned(), Vec::new())),
        "replace_symbol_body" => decode::<ReplaceSymbolBodyInput>(args)
            .map(|input| single_path(input.path))
            .unwrap_or_else(|| (tool.to_owned(), Vec::new())),
        "insert_symbol" => decode::<InsertSymbolInput>(args)
            .map(|input| single_path(input.path))
            .unwrap_or_else(|| (tool.to_owned(), Vec::new())),
        "delete_symbol" => decode::<DeleteSymbolInput>(args)
            .map(|input| single_path(input.path))
            .unwrap_or_else(|| (tool.to_owned(), Vec::new())),
        "edit_within_symbol" => decode::<EditWithinSymbolInput>(args)
            .map(|input| single_path(input.path))
            .unwrap_or_else(|| (tool.to_owned(), Vec::new())),
        "batch_insert" => decode::<BatchInsertInput>(args)
            .map(|input| {
                let paths =
                    distinct_prompt_paths(input.targets.iter().map(|target| target.path.as_str()));
                (
                    format!("batch_insert ({})", prompt_file_count(paths.len())),
                    paths,
                )
            })
            .unwrap_or_else(|| (tool.to_owned(), Vec::new())),
        "batch_rename" => decode::<BatchRenameInput>(args)
            .map(|input| single_path(input.path))
            .unwrap_or_else(|| (tool.to_owned(), Vec::new())),
        "batch_edit" => decode::<BatchEditInput>(args)
            .map(|input| {
                if let Some(rewrite) = input.rewrite {
                    let limit = rewrite.limit.map_or(
                        crate::edit_safety::structural_rewrite::DEFAULT_REWRITE_LIMIT,
                        |limit| limit as usize,
                    );
                    let paths: Vec<String> = rewrite.path_prefix.into_iter().collect();
                    (format!("batch_edit rewrite (up to {limit} targets)"), paths)
                } else {
                    let paths =
                        distinct_prompt_paths(input.edits.iter().map(|edit| edit.path.as_str()));
                    (
                        format!("batch_edit ({})", prompt_file_count(paths.len())),
                        paths,
                    )
                }
            })
            .unwrap_or_else(|| (tool.to_owned(), Vec::new())),
        _ => (tool.to_owned(), Vec::new()),
    }
}

fn resolved_checkout_folder(raw: &str) -> String {
    let path = Path::new(raw);
    let resolved = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    dunce::simplified(&resolved).to_string_lossy().into_owned()
}

fn edit_prompt_checkout_folders(
    tool: &str,
    args: &Map<String, Value>,
    resolved_project_root: Option<&Path>,
) -> Vec<String> {
    let mut raw_directories = Vec::new();
    let mut push = |directory: Option<String>| {
        if let Some(directory) = directory.filter(|value| !value.trim().is_empty()) {
            raw_directories.push(directory);
        }
    };
    match tool {
        "symforge_edit" => {
            if let Some(input) = decode::<StelEditRequest>(args) {
                push(input.working_directory);
            }
        }
        "replace_symbol_body" => {
            if let Some(input) = decode::<ReplaceSymbolBodyInput>(args) {
                push(input.working_directory);
            }
        }
        "insert_symbol" => {
            if let Some(input) = decode::<InsertSymbolInput>(args) {
                push(input.working_directory);
            }
        }
        "delete_symbol" => {
            if let Some(input) = decode::<DeleteSymbolInput>(args) {
                push(input.working_directory);
            }
        }
        "edit_within_symbol" => {
            if let Some(input) = decode::<EditWithinSymbolInput>(args) {
                push(input.working_directory);
            }
        }
        "batch_rename" => {
            if let Some(input) = decode::<BatchRenameInput>(args) {
                push(input.working_directory);
            }
        }
        "batch_insert" => {
            if let Some(input) = decode::<BatchInsertInput>(args) {
                push(input.working_directory);
                for target in input.targets {
                    push(target.working_directory);
                }
            }
        }
        "batch_edit" => {
            if let Some(input) = decode::<BatchEditInput>(args) {
                push(input.working_directory);
                for edit in input.edits {
                    push(edit.working_directory);
                }
            }
        }
        _ => {}
    }
    if args
        .get("project")
        .and_then(Value::as_str)
        .is_some_and(|selector| !selector.trim().is_empty())
        && let Some(root) = resolved_project_root
    {
        push(Some(dunce::simplified(root).to_string_lossy().into_owned()));
    }
    let mut seen = HashSet::new();
    let mut folders = Vec::new();
    for raw in raw_directories {
        let folder = resolved_checkout_folder(&raw);
        if seen.insert(folder.clone()) {
            folders.push(folder);
        }
    }
    folders
}

fn edit_confirmation_message(
    reason: &str,
    tool: &str,
    args: &Map<String, Value>,
    resolved_project_root: Option<&Path>,
) -> String {
    let (operation, paths) = edit_prompt_operation_and_paths(tool, args);
    let mut message = format!("{reason} Operation: {operation}.");
    if !paths.is_empty() {
        let total = paths.len();
        let shown: Vec<String> = paths
            .iter()
            .take(2)
            .map(|path| bounded_prompt_path(path, MAX_PROMPT_PATH_CHARS))
            .collect();
        let mut targets = shown.join(", ");
        if total > shown.len() {
            targets.push_str(&format!(" and {} more", total - shown.len()));
        }
        message.push_str(" Target file(s): ");
        message.push_str(&targets);
        message.push('.');
    }
    let folders = edit_prompt_checkout_folders(tool, args, resolved_project_root);
    if !folders.is_empty() {
        let total = folders.len();
        let shown: Vec<String> = folders
            .iter()
            .take(2)
            .map(|folder| bounded_prompt_path(folder, MAX_PROMPT_PATH_CHARS))
            .collect();
        let mut text = shown.join(", ");
        if total > shown.len() {
            text.push_str(&format!(" and {} more", total - shown.len()));
        }
        message.push_str(if total == 1 {
            " Checkout folder: "
        } else {
            " Checkout folders: "
        });
        message.push_str(&text);
        message.push('.');
    }
    finalize_prompt(message)
}

fn edit_confirmation(
    tool: &str,
    args: &Map<String, Value>,
    index: Option<&LiveIndex>,
    resolved_project_root: Option<&Path>,
) -> Option<String> {
    let working_directory = args.get("working_directory").and_then(Value::as_str);
    let batch_index = index;
    let index = working_index(index, working_directory);
    let unmeasured = Cell::new(false);
    let original = |text: Option<&str>, measured: bool| {
        if text.is_none() && !measured {
            unmeasured.set(true);
        }
        EditSize::of(text.unwrap_or_default())
    };
    let within = |old: &str, new: &str, symbol: Option<&str>, all: bool| {
        let occurrences = if all && !old.is_empty() {
            if symbol.is_none() && index.is_none() {
                unmeasured.set(true);
            }
            symbol.map_or(1, |code| code.matches(old).take(EDIT_LINES + 1).count())
        } else {
            1
        };
        EditSize::of(old)
            .add(EditSize::of(new))
            .repeated(occurrences)
    };
    let large = match tool {
        "symforge_edit" => decode::<StelEditRequest>(args).is_some_and(|input| {
            if input.apply != Some(true)
                || crate::stel::edit_planner::validate_edit_request(&input).is_err()
            {
                return false;
            }
            let symbol = || {
                indexed_symbol(
                    index,
                    &input.path,
                    input.symbol.as_deref().unwrap_or_default(),
                    None,
                    None,
                )
            };
            let body = EditSize::of(input.body.as_deref().unwrap_or_default());
            match input.op.unwrap_or_default() {
                StelEditOp::Replace => body.add(original(symbol(), index.is_some())).large(),
                StelEditOp::InsertBefore | StelEditOp::InsertAfter => body.large(),
                StelEditOp::EditWithin => within(
                    input.old_text.as_deref().unwrap_or_default(),
                    input.new_text.as_deref().unwrap_or_default(),
                    symbol(),
                    input.replace_all == Some(true),
                )
                .large(),
            }
        }),
        "replace_symbol_body" => decode::<ReplaceSymbolBodyInput>(args).is_some_and(|input| {
            input.dry_run != Some(true)
                && EditSize::of(&input.new_body)
                    .add(original(
                        indexed_symbol(
                            index,
                            &input.path,
                            &input.name,
                            input.kind.as_deref(),
                            input.symbol_line,
                        ),
                        index.is_some(),
                    ))
                    .large()
        }),
        "insert_symbol" => decode::<InsertSymbolInput>(args).is_some_and(|input| {
            input.dry_run != Some(true) && EditSize::of(&input.content).large()
        }),
        "delete_symbol" => decode::<DeleteSymbolInput>(args).is_some_and(|input| {
            input.dry_run != Some(true)
                && original(
                    indexed_symbol(
                        index,
                        &input.path,
                        &input.name,
                        input.kind.as_deref(),
                        input.symbol_line,
                    ),
                    index.is_some(),
                )
                .large()
        }),
        "edit_within_symbol" => decode::<EditWithinSymbolInput>(args).is_some_and(|input| {
            input.dry_run != Some(true)
                && within(
                    &input.old_text,
                    &input.new_text,
                    indexed_symbol(
                        index,
                        &input.path,
                        &input.name,
                        input.kind.as_deref(),
                        input.symbol_line,
                    ),
                    input.replace_all,
                )
                .large()
        }),
        "batch_insert" => decode::<BatchInsertInput>(args).is_some_and(|input| {
            input.dry_run != Some(true)
                && (input.targets.len() > EDIT_TARGETS
                    || EditSize::of(&input.content)
                        .repeated(input.targets.len())
                        .large())
        }),
        "batch_rename" => decode::<BatchRenameInput>(args).is_some_and(|input| {
            if input.dry_run == Some(true) {
                return false;
            }
            if index.is_none() {
                unmeasured.set(true);
            }
            index
                .and_then(|index| index.reverse_index.get(&input.name))
                .is_some_and(|references| references.len() >= EDIT_TARGETS)
        }),
        "batch_edit" => decode::<BatchEditInput>(args).is_some_and(|input| {
            if input.dry_run == Some(true) {
                return false;
            }
            if let Some(rewrite) = input.rewrite {
                let limit = rewrite.limit.map_or(
                    crate::edit_safety::structural_rewrite::DEFAULT_REWRITE_LIMIT,
                    |limit| limit as usize,
                );
                return limit > EDIT_TARGETS
                    || EditSize::of(&rewrite.template).repeated(limit).large();
            }
            input.edits.len() > EDIT_TARGETS
                || input
                    .edits
                    .iter()
                    .map(|edit| {
                        let scope = working_index(
                            batch_index,
                            edit.working_directory.as_deref().or(working_directory),
                        );
                        let symbol = || {
                            original(
                                indexed_symbol(
                                    scope,
                                    &edit.path,
                                    &edit.name,
                                    edit.kind.as_deref(),
                                    edit.symbol_line,
                                ),
                                scope.is_some(),
                            )
                        };
                        match &edit.operation {
                            EditOperation::Replace { new_body } => {
                                EditSize::of(new_body).add(symbol())
                            }
                            EditOperation::Delete => symbol(),
                            EditOperation::InsertBefore { content }
                            | EditOperation::InsertAfter { content } => EditSize::of(content),
                            EditOperation::EditWithin { old_text, new_text } => {
                                within(old_text, new_text, None, false)
                            }
                        }
                    })
                    .fold(EditSize::default(), EditSize::add)
                    .large()
        }),
        _ => false,
    };
    let reason = if large {
        LARGE_EDIT
    } else if unmeasured.get() {
        UNMEASURED_EDIT
    } else {
        return None;
    };
    Some(edit_confirmation_message(
        reason,
        tool,
        args,
        resolved_project_root,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_confirmations_file_that_says_never_approves_everything() {
        let home = tempfile::tempdir().unwrap();
        assert!(!confirmations_file_says_never(home.path()));
        for (text, approved) in [
            ("never\r\n", true),
            ("\u{feff}never", true),
            ("ask\n", false),
            ("", false),
        ] {
            std::fs::write(home.path().join("confirmations"), text).unwrap();
            assert_eq!(
                confirmations_file_says_never(home.path()),
                approved,
                "{text:?}"
            );
        }
    }

    #[test]
    fn ledger_mcp_4_unmeasured_old_scope_prompts_but_small_insert_and_preview_do_not() {
        let cases = [
            (
                "replace_symbol_body",
                json!({"path": "lib.rs", "name": "target", "new_body": "fn target() {}"}),
            ),
            ("delete_symbol", json!({"path": "lib.rs", "name": "target"})),
            (
                "edit_within_symbol",
                json!({"path": "lib.rs", "name": "target", "old_text": "one", "new_text": "two", "replace_all": true}),
            ),
            (
                "batch_rename",
                json!({"path": "lib.rs", "name": "target", "new_name": "renamed"}),
            ),
        ];
        for (tool, args) in cases {
            let args = args.as_object().unwrap();
            let message =
                edit_confirmation(tool, args, None, None).expect("unmeasured edit questions");
            assert!(message.contains(UNMEASURED_EDIT), "{message}");
            assert!(message.contains(tool), "{message}");
            assert!(message.contains("lib.rs"), "{message}");
            let mut preview = args.clone();
            preview.insert("dry_run".to_string(), json!(true));
            assert_eq!(edit_confirmation(tool, &preview, None, None), None);
        }

        let insert = json!({"path": "lib.rs", "name": "target", "content": "fn inserted() {}"});
        assert_eq!(
            edit_confirmation("insert_symbol", insert.as_object().unwrap(), None, None),
            None
        );
        let local = LiveIndex::empty().read();
        let replace = json!({
            "path": "lib.rs", "symbol": "target", "body": "fn target() {}", "apply": true,
            "working_directory": "linked-worktree", "if_match": "fn target() {}",
        });
        let message = edit_confirmation(
            "symforge_edit",
            replace.as_object().unwrap(),
            Some(local.as_ref()),
            None,
        )
        .expect("unmeasured scoped edit questions");
        assert!(message.contains(UNMEASURED_EDIT), "{message}");
        assert!(message.contains("lib.rs"), "{message}");
    }
}

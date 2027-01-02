//! #875: the operator-fixed repositories of one `symforge serve` process.
//!
//! The server `/mcp` dispatches through holds this registry; every tool call and
//! resource read is routed to one entry by its `project` alias before the entry's
//! own dispatch runs, so each answer is judged and labelled by its own repository.
//! A client value is only ever matched against the fixed alias set, never used as
//! a path. The set cannot change at runtime: `index_folder` is refused unless the
//! operator passed `--allow-index-folder`, which startup admits for one repository
//! only.

use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Resource,
    ResourceTemplate,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer};
use serde_json::{Map, Value};

use super::SymForgeServer;
use super::result_status::{OutcomeClass, RESULT_STATUS_META_KEY, ResultStatus};
use super::tool_contract;
use crate::live_index::view::{BaseKey, CommitId, IndexBase, WorkingSet};

/// One served repository: its operator alias and its own server (own index,
/// watcher, ledger and knowledge state; nothing is shared between entries).
pub(crate) struct ServedRepo {
    pub(crate) alias: String,
    pub(crate) server: SymForgeServer,
}

pub(crate) struct ServeProjects {
    /// Operator order; the first entry also owns the process-level stores.
    repos: Vec<ServedRepo>,
    allow_index_folder: bool,
    /// The `--project` roots worktree rerouting may write to; `None` when serve
    /// runs on its working directory, where rerouting behaves as before.
    fixed_roots: Option<crate::worktree::ServeRoots>,
}

impl ServeProjects {
    /// `repos` must be non-empty; startup refuses an empty or invalid list.
    pub(crate) fn new(
        repos: Vec<ServedRepo>,
        allow_index_folder: bool,
        fixed_roots: Option<crate::worktree::ServeRoots>,
    ) -> Self {
        debug_assert!(!repos.is_empty(), "serve always has one repository");
        Self {
            repos,
            allow_index_folder,
            fixed_roots,
        }
    }

    pub(crate) fn repos(&self) -> &[ServedRepo] {
        &self.repos
    }

    pub(crate) fn aliases(&self) -> Vec<String> {
        self.repos.iter().map(|repo| repo.alias.clone()).collect()
    }

    fn alias_list(&self) -> String {
        self.aliases().join(", ")
    }

    /// Whether more than one repository is served (the routing-required case).
    pub(crate) fn serves_several(&self) -> bool {
        self.repos.len() > 1
    }

    /// Prompts name one repository and link its resources; on a multi-repository
    /// server they cannot say which, so they are refused rather than emitted.
    pub(crate) fn prompts_refusal(&self) -> String {
        format!(
            "prompts are not served when this server serves several repositories ({}); use \
             the tools with project instead.",
            self.alias_list()
        )
    }

    /// Aliases match case-insensitively, the same folding the startup duplicate
    /// check uses, so no two aliases can match one value.
    fn find(&self, alias: &str) -> Option<&ServedRepo> {
        let folded = alias.to_lowercase();
        self.repos
            .iter()
            .find(|repo| repo.alias.to_lowercase() == folded)
    }

    fn lookup(&self, alias: &str) -> Option<&SymForgeServer> {
        self.find(alias).map(|repo| &repo.server)
    }

    fn missing_project(&self) -> String {
        format!(
            "Error: project_routing: this server serves several repositories; pass project with \
             one of: {}.",
            self.alias_list()
        )
    }

    fn unknown_project(&self, given: &str) -> String {
        format!(
            "Error: project_routing: unknown project '{given}'; this server serves: {}. Pass \
             project with one of those aliases.",
            self.alias_list()
        )
    }

    /// The repository a call names, or the refusal text.
    fn select(&self, project: Option<&str>) -> Result<&SymForgeServer, String> {
        match project {
            Some(alias) => self
                .lookup(alias)
                .ok_or_else(|| self.unknown_project(alias)),
            None if self.repos.len() == 1 => Ok(&self.repos[0].server),
            None => Err(self.missing_project()),
        }
    }

    /// Route one `tools/call` (already past the surface gate) to its repository.
    pub(crate) async fn route_tool_call(
        &self,
        front: &SymForgeServer,
        mut request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let tool = request.name.to_string();
        if tool == "index_folder" && !self.allow_index_folder {
            return Ok(refusal(format!(
                "Error: index_folder refused: the repositories of this server are fixed by the \
                 operator ({}). Pass project to choose one; the operator changes the set by \
                 restarting serve with --project ALIAS=PATH.",
                self.alias_list()
            )));
        }
        let had_arguments = request.arguments.is_some();
        let arguments = request.arguments.get_or_insert_with(Map::new);
        let (project, projects) = match take_selectors(arguments) {
            Ok(selectors) => selectors,
            Err(message) => return Ok(refusal(format!("Error: project_routing: {message}"))),
        };
        if let Some(projects) = projects {
            return Ok(self
                .fan_out(front, &tool, project, projects, arguments.clone())
                .await);
        }
        if project.is_none()
            && self.serves_several()
            && matches!(tool.as_str(), "status" | "health" | "health_compact")
        {
            let version = context.protocol_version();
            return Ok(self.server_view_call(front, &tool, arguments, version.as_ref()));
        }
        let target = match self.select(project.as_deref()) {
            Ok(target) => target,
            Err(message) => return Ok(refusal(message)),
        };
        context
            .extensions
            .insert(super::code_mode_tools::RequestToolCapabilities {
                allow_index_folder: self.allow_index_folder,
                fixed_project: true,
            });
        if !had_arguments && arguments.is_empty() {
            request.arguments = None;
        }
        // Boxed: this future sits inside `call_tool`'s own future.
        let call = Box::pin(target.dispatch_gated_tool_call(request, context));
        match self.fixed_roots.as_ref() {
            Some(roots) => crate::worktree::with_serve_roots(Arc::clone(roots), call).await,
            None => call.await,
        }
    }

    /// `projects` fan-out over the fixed repositories, rebuilt per call from each
    /// one's current published index (so it is never staler than the entries).
    /// Only the code-read verbs: their answers are budgeted inline (no CCR
    /// handle) and typed from the search itself.
    async fn fan_out(
        &self,
        front: &SymForgeServer,
        tool: &str,
        project: Option<String>,
        projects: Vec<String>,
        params: Map<String, Value>,
    ) -> CallToolResponse {
        if !FAN_OUT_TOOLS.contains(&tool) {
            return refusal(format!(
                "Error: project_routing: projects is supported here only on {}; for '{tool}' \
                 pass project with one of: {}.",
                FAN_OUT_TOOLS.join(", "),
                self.alias_list()
            ));
        }
        let mut targeted = Vec::with_capacity(projects.len());
        for alias in &projects {
            if alias == "*" {
                targeted.push(alias.clone());
                continue;
            }
            match self.find(alias) {
                Some(repo) => targeted.push(repo.alias.clone()),
                None => return refusal(self.unknown_project(alias)),
            }
        }
        let targets = match crate::daemon::resolve_targets(project.as_deref(), Some(&targeted), "")
        {
            Ok(targets) => targets,
            Err(message) => return refusal(format!("Error: project_routing: {message}")),
        };
        // The same argument checks a routed call gets.
        let mut arguments = Some(params);
        let (selected_modes, value_notes) =
            match front.refuse_invalid_arguments(tool, &mut arguments) {
                Ok(selected) => selected,
                Err(refused) => return CallToolResponse::Complete(refused),
            };
        let mut working_set = WorkingSet::new();
        let mut pending = 0;
        for repo in &self.repos {
            let root = repo.server.capture_repo_root().unwrap_or_default();
            let count = if targeted.iter().any(|t| *t == repo.alias || t == "*") {
                repo.server.index.data_plane().pending_paths().len()
            } else {
                0
            };
            pending += count;
            let generation = repo.server.index.data_plane().published_generation();
            let mut base = IndexBase::from_publication(
                BaseKey::new(root, CommitId::Dirtyless),
                &repo.alias,
                &generation,
            );
            if let Some(evidence) = base.evidence.as_mut() {
                evidence.pending_changes = (count > 0).then_some(count);
            }
            working_set.add(repo.alias.clone(), Arc::new(base));
        }
        let evidence = crate::daemon::cross_project_evidence(&targets, &working_set);
        let tool = tool.to_string();
        let params = Value::Object(arguments.unwrap_or_default());
        let outcome = tokio::task::spawn_blocking(move || {
            crate::daemon::execute_cross_project_read(&tool, params, targets, &working_set)
        })
        .await;
        match outcome {
            Ok(Ok((text, outcome))) => {
                let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
                attach_status(&mut result, outcome.class());
                super::result_status::attach_project_evidence_set_meta(&mut result.meta, &evidence);
                tool_contract::append_selection_note(&mut result, &selected_modes);
                tool_contract::append_value_notes(&mut result, &value_notes);
                if let Some(note) =
                    crate::live_index::store::SharedIndexHandle::pending_note_for(pending)
                {
                    result.content.push(ContentBlock::text(note));
                }
                CallToolResponse::Complete(result)
            }
            Ok(Err(error)) => refusal(format!("Error: {error:#}")),
            Err(join) => refusal(format!("Error: cross-project read failed: {join}")),
        }
    }

    /// `status`, `health` and `health_compact` without `project` on a
    /// multi-repository server. Arguments pass the same checks as any call; one
    /// that acts on or pages a single repository is refused, since this view
    /// has none to apply it to.
    fn server_view_call(
        &self,
        front: &SymForgeServer,
        tool: &str,
        arguments: &mut Map<String, Value>,
        version: Option<&rmcp::model::ProtocolVersion>,
    ) -> CallToolResponse {
        let mut checked = Some(std::mem::take(arguments));
        if let Err(refused) = front.refuse_invalid_arguments(tool, &mut checked) {
            return CallToolResponse::Complete(refused);
        }
        let checked = checked.unwrap_or_default();
        if let Some(name) = checked.iter().find_map(|(name, value)| {
            let view_only = tool == "status" && name == "detail";
            (!view_only && !value.is_null()).then_some(name)
        }) {
            return refusal(format!(
                "Error: project_routing: '{name}' applies to one repository; pass project with \
                 one of: {}.",
                self.alias_list()
            ));
        }
        // No project evidence: this answer describes every repository, each row
        // naming its own, so no single repository's evidence would be true. Its
        // structured form is those rows, so a revision that lists an
        // `outputSchema` for this tool still gets the structured result it promises.
        let (text, rows) = self.server_view();
        let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
        if super::surface_probe::defines_structured_output(version)
            && super::surface_probe::STRUCTURED_OUTPUT_TOOLS.contains(&tool)
        {
            result.structured_content = Some(rows);
        }
        attach_status(&mut result, OutcomeClass::Found);
        CallToolResponse::Complete(result)
    }

    /// The server view as text and as the `structuredContent` object, both from
    /// one read of each repository so the two never disagree.
    fn server_view(&self) -> (String, Value) {
        let mut lines = vec!["── served repositories ──".to_string()];
        let mut rows = Vec::with_capacity(self.repos.len());
        for repo in &self.repos {
            let published = repo.server.index.data_plane().published_state();
            let root = repo
                .server
                .capture_repo_root()
                .map(|root| root.display().to_string());
            let index = format!("{:?}", published.status).to_lowercase();
            let watcher = format!("{:?}", repo.server.watcher_info.lock().state).to_lowercase();
            lines.push(format!(
                "name={} root={} index={index} files={} symbols={} watcher={watcher}",
                repo.alias,
                root.as_deref().unwrap_or("(unbound)"),
                published.file_count,
                published.symbol_count
            ));
            rows.push(serde_json::json!({
                "name": repo.alias,
                "root": root,
                "index": index,
                "files": published.file_count,
                "symbols": published.symbol_count,
                "watcher": watcher,
            }));
        }
        lines.push("Pass project=ALIAS for the full report of one repository.".to_string());
        (
            lines.join("\n"),
            serde_json::json!({ "repositories": rows }),
        )
    }

    /// `resources/list` on a multi-repository server: each repository-bound
    /// resource once per alias, carrying `?project=`, so every listed URI reads.
    /// Static resources (tool catalog, glossary) stay listed once.
    pub(crate) fn per_alias_resources(&self, resources: Vec<Resource>) -> Vec<Resource> {
        let mut listed = Vec::new();
        for resource in resources {
            if !resource.uri.starts_with("symforge://repo/") {
                listed.push(resource);
                continue;
            }
            for repo in &self.repos {
                let mut routed = resource.clone();
                if let Ok(mut url) = reqwest::Url::parse(&resource.uri) {
                    url.query_pairs_mut().append_pair("project", &repo.alias);
                    routed.uri = url.to_string();
                }
                routed.name = format!("{} ({})", resource.name, repo.alias);
                listed.push(routed);
            }
        }
        listed
    }

    /// `resources/templates/list` on a multi-repository server: every template
    /// takes the repository as a `project` parameter.
    pub(crate) fn project_templates(
        &self,
        templates: Vec<ResourceTemplate>,
    ) -> Vec<ResourceTemplate> {
        templates
            .into_iter()
            .map(|mut template| {
                let separator = if template.uri_template.contains('?') {
                    '&'
                } else {
                    '?'
                };
                template.uri_template =
                    format!("{}{separator}project={{project}}", template.uri_template);
                template
            })
            .collect()
    }

    /// Route one `resources/read`: a `project` query parameter names the
    /// repository and is removed before the entry parses the URI.
    pub(crate) fn route_resource<'a>(
        &'a self,
        front: &'a SymForgeServer,
        uri: &str,
    ) -> Result<(&'a SymForgeServer, String), ErrorData> {
        let invalid = |message: String| ErrorData::invalid_request(message, None);
        let Ok(mut url) = reqwest::Url::parse(uri) else {
            // Let the entry report the malformed URI exactly as it always has.
            return Ok((front, uri.to_string()));
        };
        let mut project = None;
        let rest: Vec<(String, String)> = url
            .query_pairs()
            .into_owned()
            .filter(|(key, value)| {
                let is_project = key == "project";
                if is_project {
                    project = Some(value.clone());
                }
                !is_project
            })
            .collect();
        let Some(alias) = project else {
            if matches!(url.host_str(), Some("tools" | "glossary")) || self.repos.len() == 1 {
                return Ok((self.select(None).unwrap_or(front), uri.to_string()));
            }
            return Err(invalid(format!(
                "this server serves several repositories; add ?project=ALIAS to the resource \
                 URI with one of: {}.",
                self.alias_list()
            )));
        };
        let target = self
            .lookup(&alias)
            .ok_or_else(|| invalid(self.unknown_project(&alias)))?;
        if rest.is_empty() {
            url.set_query(None);
        } else {
            url.query_pairs_mut().clear().extend_pairs(rest);
        }
        Ok((target, url.to_string()))
    }
}

/// Remove and validate the `project` / `projects` selectors.
fn take_selectors(
    arguments: &mut Map<String, Value>,
) -> Result<(Option<String>, Option<Vec<String>>), String> {
    let project = match arguments.remove("project") {
        None | Some(Value::Null) => None,
        Some(Value::String(alias)) => Some(alias),
        Some(_) => return Err("project must be a string alias.".to_string()),
    };
    let projects = match arguments.remove("projects") {
        None | Some(Value::Null) => None,
        Some(Value::Array(entries)) => Some(
            entries
                .into_iter()
                .map(|entry| match entry {
                    Value::String(alias) => Ok(alias),
                    _ => Err("projects entries must all be string aliases.".to_string()),
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err("projects must be an array of aliases.".to_string()),
    };
    Ok((project, projects))
}

/// The code-read verbs `projects` fans out over on `serve`.
const FAN_OUT_TOOLS: [&str; 4] = [
    "search_symbols",
    "search_text",
    "find_references",
    "search_files",
];

fn attach_status(result: &mut CallToolResult, class: OutcomeClass) {
    result.meta.get_or_insert_with(Default::default).0.insert(
        RESULT_STATUS_META_KEY.to_string(),
        serde_json::to_value(ResultStatus::new(class))
            .expect("ResultStatus must serialize to JSON"),
    );
    if class.is_error() {
        result.is_error = Some(true);
    }
}

/// A typed `isError: true` refusal that names no repository (it judged none).
fn refusal(text: String) -> CallToolResponse {
    let mut result = CallToolResult::error(vec![ContentBlock::text(text)]);
    attach_status(&mut result, OutcomeClass::InvalidRequest);
    CallToolResponse::Complete(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    use parking_lot::Mutex;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn curation_repo(name: &str, memory_only: bool) -> (tempfile::TempDir, SymForgeServer) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("docs")).expect("create docs directory");
        std::fs::write(
            root.join("docs/current.md"),
            "# Current behavior\nThe repository serves byte-exact source.\n",
        )
        .expect("write knowledge fixture");
        std::fs::create_dir_all(root.join("src")).expect("create source directory");
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn byte_exact() -> bool { true }\n",
        )
        .expect("write source fixture");
        let index = crate::live_index::LiveIndex::load(&root).expect("load fixture index");
        let watcher_info = Arc::new(Mutex::new(crate::watcher::WatcherInfo::default()));
        let server = if memory_only {
            SymForgeServer::new_with_state_placement(
                index,
                name.to_string(),
                watcher_info,
                Some(root),
                None,
                None,
            )
        } else {
            SymForgeServer::new(index, name.to_string(), watcher_info, Some(root), None)
        };
        (dir, server)
    }

    fn curation_token(text: &str, name: &str) -> String {
        text.split_whitespace()
            .find_map(|field| field.strip_prefix(&format!("{name}=")))
            .map(|value| value.trim_end_matches([',', ']']).to_string())
            .unwrap_or_else(|| panic!("missing curation token {name}"))
    }

    fn curation_digest(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    async fn curation_preview_arguments(server: &SymForgeServer, root: &std::path::Path) -> Value {
        let review = server
            .dispatch_tool_for_tests(
                "review_knowledge",
                json!({"mode": "remediation", "source_scope": "current", "limit": 20}),
            )
            .await;
        let review_hash = curation_token(&review, "review_hash");
        let manifest_digest = curation_token(&review, "manifest_digest");
        let policy_digest = curation_token(&review, "policy_digest");
        let lines = review.lines().collect::<Vec<_>>();
        let dossier_starts = lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| line.starts_with("dossier unit=").then_some(index))
            .collect::<Vec<_>>();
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
            .find(|candidate| {
                candidate.contains("proposal.unmet_preconditions=[]")
                    || candidate.contains("proposal.unmet_preconditions=[requires_user_judgment]")
            })
            .expect("review includes an approvable curation dossier");
        let action_id = curation_token(&dossier, "action_id");
        let path = curation_token(&dossier, "unit");
        let content_hash = curation_token(&dossier, "content_hash");
        let range = curation_token(&dossier, "bytes");
        let (start, end) = range.split_once("..").expect("dossier byte range");
        let start = start.parse::<u32>().expect("range start");
        let end = end.parse::<u32>().expect("range end");
        let bytes = std::fs::read(root.join(&path)).expect("read reviewed unit");
        let unit_hash = curation_digest(
            bytes
                .get(start as usize..end as usize)
                .expect("reviewed unit range"),
        );
        json!({
            "actions": [{
                "action_id": action_id,
                "mutation": {
                    "operation": "upsert",
                    "entry": {
                        "entry_id": "serve-preview-entry",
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
            "if_source_review_hash": review_hash,
            "if_manifest_digest": manifest_digest,
            "if_policy_digest": policy_digest
        })
    }

    fn curation_script(arguments: &Value, foreign_project: Option<&str>) -> String {
        let foreign = foreign_project
            .map(|project| format!(", project={}", json!(project)))
            .unwrap_or_default();
        format!(
            "preview = curate_knowledge(actions={}, if_source_review_hash={}, if_manifest_digest={}, if_policy_digest={}{})\n{{\"preview\": preview}}",
            arguments["actions"],
            arguments["if_source_review_hash"],
            arguments["if_manifest_digest"],
            arguments["if_policy_digest"],
            foreign
        )
    }

    #[tokio::test]
    async fn release_review_medium_fixed_project_curation_preview_is_scoped() {
        let _surface = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_SURFACE",
            Some("full"),
        );
        let _tools = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_TOOLS",
            Some("code_execute,curate_knowledge"),
        );
        let _output = crate::protocol::surface_probe::SurfaceEnvVarGuard::set(
            "SYMFORGE_CODE_OUTPUT",
            Some("json"),
        );
        let (primary_dir, primary) = curation_repo("primary", false);
        let (secondary_dir, secondary) = curation_repo("secondary", true);
        let preview_arguments = curation_preview_arguments(&primary, primary_dir.path()).await;
        let policy_path = primary_dir.path().join(".symforge-knowledge.toml");
        let unavailable_arguments =
            curation_preview_arguments(&secondary, secondary_dir.path()).await;
        let unavailable_policy_path = secondary_dir.path().join(".symforge-knowledge.toml");
        let mut front = SymForgeServer::new(
            crate::live_index::LiveIndex::empty(),
            "serve-front".to_string(),
            Arc::new(Mutex::new(crate::watcher::WatcherInfo::default())),
            None,
            None,
        );
        front.serve_projects = Some(Arc::new(ServeProjects::new(
            vec![
                ServedRepo {
                    alias: "primary".to_string(),
                    server: primary,
                },
                ServedRepo {
                    alias: "secondary".to_string(),
                    server: secondary,
                },
            ],
            false,
            None,
        )));
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let service = rmcp::serve_server(front, server_io).await.unwrap();
            service.waiting().await.unwrap();
        });
        let (reader, mut writer) = tokio::io::split(client_io);
        let mut lines = BufReader::new(reader).lines();
        for request in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "serve-curation-test", "version": "0.1.0"},
            }}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        ] {
            writer
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            if request["id"].as_u64() == Some(1) {
                tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            }
        }

        let preview_script = curation_script(&preview_arguments, None);
        let preview_request = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "code_execute", "arguments": {"project": "primary", "code": preview_script},
        }});
        writer
            .write_all(format!("{preview_request}\n").as_bytes())
            .await
            .unwrap();
        let preview_line =
            tokio::time::timeout(std::time::Duration::from_secs(15), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        let preview: Value = serde_json::from_str(&preview_line).unwrap();
        let preview_text = preview["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(preview_text.contains("status=preview"));
        assert_eq!(preview["result"]["isError"], false);
        assert!(!policy_path.exists());

        let foreign_script = curation_script(&preview_arguments, Some("secondary"));
        let foreign_request = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
            "name": "code_execute", "arguments": {"project": "primary", "code": foreign_script},
        }});
        writer
            .write_all(format!("{foreign_request}\n").as_bytes())
            .await
            .unwrap();
        let foreign_line =
            tokio::time::timeout(std::time::Duration::from_secs(15), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        let foreign: Value = serde_json::from_str(&foreign_line).unwrap();
        let foreign_text = foreign["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(foreign_text.contains("nested project selectors cannot change or fan out"));
        assert_eq!(foreign["result"]["isError"], true);
        let foreign_outcome: Value = serde_json::from_str(foreign_text).unwrap();
        assert_eq!(
            foreign_outcome["value"]["preview"]["error"],
            "project_routing"
        );
        assert!(!policy_path.exists());

        let unavailable_script = curation_script(&unavailable_arguments, None).replacen(
            "curate_knowledge(",
            r#"curate_knowledge(apply=True, idempotency_key="memory-only-curation", "#,
            1,
        );
        let unavailable_request = json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
            "name": "code_execute", "arguments": {"project": "secondary", "code": unavailable_script},
        }});
        writer
            .write_all(format!("{unavailable_request}\n").as_bytes())
            .await
            .unwrap();
        let unavailable_line =
            tokio::time::timeout(std::time::Duration::from_secs(15), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        let unavailable: Value = serde_json::from_str(&unavailable_line).unwrap();
        let unavailable_text = unavailable["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(
            unavailable_text.contains("status=unavailable"),
            "{unavailable_text}"
        );
        assert_eq!(unavailable["result"]["isError"], true);
        assert_eq!(
            unavailable["result"]["_meta"]["symforge/result_status"]["outcome_class"],
            "internal_failure"
        );
        assert!(!unavailable_policy_path.exists());

        writer.shutdown().await.unwrap();
        drop(writer);
        drop(lines);
        server_task.await.unwrap();
    }

    #[test]
    fn a_fan_out_that_could_not_read_a_repository_is_an_error() {
        let status = |outcome: super::super::result_status::ReadOutcome| {
            let mut result = CallToolResult::success(Vec::new());
            attach_status(&mut result, outcome.class());
            result.is_error
        };
        use super::super::result_status::ReadOutcome;
        assert_eq!(
            status(ReadOutcome::Unavailable { retryable: true }),
            Some(true)
        );
        for answered in [ReadOutcome::Found, ReadOutcome::Empty] {
            assert_ne!(status(answered), Some(true));
        }
    }

    #[test]
    fn take_selectors_removes_both_and_rejects_non_strings() {
        let mut arguments = serde_json::json!({"query": "x", "project": "a", "projects": ["b"]})
            .as_object()
            .cloned()
            .expect("object");
        let (project, projects) = take_selectors(&mut arguments).expect("valid selectors");
        assert_eq!(project.as_deref(), Some("a"));
        assert_eq!(projects, Some(vec!["b".to_string()]));
        assert_eq!(arguments.len(), 1, "selectors are removed: {arguments:?}");

        let mut bad = serde_json::json!({"project": 3})
            .as_object()
            .cloned()
            .expect("object");
        assert!(take_selectors(&mut bad).is_err());
        let mut bad = serde_json::json!({"projects": [1]})
            .as_object()
            .cloned()
            .expect("object");
        assert!(take_selectors(&mut bad).is_err());
    }
}

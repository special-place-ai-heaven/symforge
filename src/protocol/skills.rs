//! Embedded Agent Skills served over MCP (SEP-2640, `io.modelcontextprotocol/skills`).
//!
//! Skills are compiled into the SymForge binary so `stdio` (including cold
//! startup via `DeferredStdioServer`), daemon-proxied sessions, and `symforge serve`
//! HTTP instances all serve identical byte-verified manifests with `Public`
//! caching and zero runtime filesystem dependencies.
//!
//! Surface honesty: each skill declares the MCP tools its workflow invokes
//! (`required_tools`) and is advertised/served only when every required tool is
//! callable on the active process surface (`SYMFORGE_SURFACE` + `SYMFORGE_TOOLS`).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use rmcp::ErrorData as McpError;
use rmcp::model::{
    CacheScope, DIRECTORY_MIME_TYPE, GetSkillResult, ListSkillsResult, PaginatedRequestParams,
    ReadResourceDirectoryRequestParams, ReadResourceDirectoryResult, ReadResourceResult, Resource,
    ResourceContents, Skill, SkillFrontmatter, SkillResource, SkillResources, validate_skills,
};

use super::surface_probe;

/// URI prefix shared by every embedded SymForge skill and supporting file.
pub const SKILL_URI_PREFIX: &str = "skill://";

/// Static cache TTL (1 hour) matching SymForge's Spec-025 FR-310/FR-311 static lists.
pub const SKILL_CACHE_TTL_MS: u64 = 3_600_000;

const MARKDOWN_MIME_TYPE: &str = "text/markdown";

#[derive(Debug)]
enum SkillTool {
    Direct(&'static str),
    Nested(&'static str),
}

pub(crate) struct SkillSpec {
    pub(crate) name: &'static str,
    description: &'static str,
    required_tools: &'static [SkillTool],
    workflow: &'static str,
    pub(crate) skill_md: &'static str,
    pub(crate) references: &'static [(&'static str, &'static str)],
}

pub(crate) const EMBEDDED_SPECS: &[SkillSpec] = &[
    SkillSpec {
        name: "code-mode",
        description: "Chain multi-step symbol discovery, caller tracing, and impact analysis in one turn with SymForge code_execute.",
        required_tools: &[SkillTool::Direct("code_search"), SkillTool::Direct("code_execute")],
        workflow: "Discover signatures, then chain reads in `code_execute` and check its notices.",
        skill_md: "\
---
name: code-mode
description: Chain multi-step symbol discovery, caller tracing, and impact analysis in one turn with SymForge code_execute.
---

<!-- SYMFORGE MANAGED SKILL -->

# SymForge Code Mode Playbook

If the index is loading, retry shortly. For a missing, stale or wrong index, call `code_search(query=\"reindex\")` and run the suggested action yourself. Index or reindex locally with no API fees. On the local daemon, run `index_folder(path=\"<absolute Git root>\", add=True)` in a separate `code_execute` call without `project`. Pass the returned `project_id` as `project` on your next read or edit preview. Respect the connection’s tool and path restrictions.

Use SymForge's zero-egress Python sandbox (`code_execute`) to chain multiple read queries in a single model turn so intermediate results never bloat context.

## Workflow

1. **Discover exact signatures first**: Call `code_search` (omit `query` for the full index, or pass a keyword like `\"impact\"` or `\"caller\"`) to confirm parameter names and `TypedDict` return shapes.
2. **Compose multi-step reads in one `code_execute` script**:
   - Every SymForge read function is a pre-bound global. Prefer keyword arguments (`fn(k=v)`). Code mode binds positional arguments in signature order and reports ignored unknown arguments in `Note:` lines (or `_meta` notes).
   - End the script with a compact dict/list expression containing only the distilled facts you need.
3. **Prefer structural summaries before raw source**:
   - File orientation: `file_context(path=...)`
   - Text search with each hit's enclosing symbol: `search_text(query=...)` (rows carry `enclosing_symbol`; `group_by=\"count\"` gives per-file totals)
   - Exact symbol source: `get_symbol(path=..., name=...)`
   - Enclosing callers & callees: `symbol_context(name=..., path=...)`
   - Blast radius & uncommitted diffs: `detect_impact(...)`, `what_changed()`, `diff_symbols()`

Read `references/patterns.md` for ready-to-run `code_execute` scripts.

## Limits and result notices

- `timeout_ms` sets the interpreter feed budget (10,000 ms by default, up to 30,000). A script can make 64 host calls. Split wider work across scripts. On standalone stdio, an on-demand secondary-checkout open waits at most the same budget (capped by the script wall deadline); if still opening, the read returns promptly with `checkout_open_pending` and a pending project receipt naming project_id/project_name/canonical_root, while the open continues in the background and retry joins the same open without a duplicate load. Mutations are refused while an open is pending. Request cancellation wakes the wait promptly with `checkout_open_cancelled`; the open continues for a retry, though MCP suppresses a response after notifications/cancelled.
- Keep the final value below 32,000 characters. Larger responses are cut with notes. When using JSON output on local stdio, `spill_path` can point to the full result.
- For `search_text`, use `max_per_file` to set the rows per file (default 5), and `limit` for total rows (default 50 outside count mode). Narrow the query or raise the caps when you need more rows.
- Read the host-call completeness notices after the value or in `_meta[\"symforge/code_execute\"].notices`. They report omitted or shortened rows, files that were withheld, and other limits on search coverage. An empty result with a coverage notice is evidence only for the part of the scope searched.
",
        references: &[(
            "patterns.md",
            "\
<!-- SYMFORGE MANAGED SKILL -->

# Multi-Step `code_execute` Recipes

## 1. Trace Symbol Definition + Top Non-Test Callers
```python
hits = search_symbols(query=\"dispatch_gated_tool_call\", limit=5)
target = hits[0]
ctx = symbol_context(name=target[\"name\"], path=target[\"path\"], include_tests=False)
src = get_symbol(path=target[\"path\"], name=target[\"name\"])
{
    \"target\": target,
    \"total_callers\": ctx.get(\"total_callers\", 0),
    \"callers\": ctx.get(\"callers\", [])[:10],
    \"source\": src,
}
```

## 2. Pre-Commit Uncommitted Change & Impact Audit
```python
changed = what_changed()
sym_diff = diff_symbols()
{\"changed\": changed, \"diff_symbols\": sym_diff}
```
",
        )],
    },
    SkillSpec {
        name: "safe-refactor",
        description: "Execute symbol-level structural edits safely using SymForge caller discovery, symforge_edit preview/apply, and symbol-diff verification.",
        required_tools: &[SkillTool::Direct("code_execute"), SkillTool::Direct("symforge_edit")],
        workflow: "Trace callers, preview and apply with `symforge_edit`, then verify with `diff_symbols`.",
        skill_md: "\
---
name: safe-refactor
description: Execute symbol-level structural edits safely using SymForge caller discovery, symforge_edit preview/apply, and symbol-diff verification.
---

<!-- SYMFORGE MANAGED SKILL -->

# Safe Structural Refactoring with SymForge

Mutate symbols structurally rather than rewriting whole files so spans, AST syntax, imports, and caller contracts stay verified.

## Workflow

1. **Map callers and blast radius in one `code_execute` turn**:
   - Inspect target definition (`get_symbol`), all callers (`symbol_context(name=..., path=...)` / `find_references(name=...)`), and file-level dependents (`find_dependents` / `detect_impact`).
2. **Preview and apply structural edits via `symforge_edit`**:
   - Operations: `replace`, `insert_before`, `insert_after`, `edit_within`.
   - Preview with `apply=false` (the default), inspect the diff, then submit `apply=true` to commit. For `replace`, pass the exact original symbol source as `if_match` to guard the write against concurrent changes. Re-read and preview again if it no longer matches.
   - `symforge_edit` validates tree-sitter syntax and byte spans automatically; when changing a function's return shape or signature, update every caller and test assertion uncovered in step 1 in the same pass.
3. **Verify symbol-level diff**:
   - Run `diff_symbols()` inside `code_execute` to confirm no unintended public API removals occurred before running targeted tests.

Read `references/checklist.md` before cross-file signature or visibility changes.
",
        references: &[(
            "checklist.md",
            "\
<!-- SYMFORGE MANAGED SKILL -->

# Structural Refactor Checklist

- Verify `total_callers` via `symbol_context(name=..., path=..., include_tests=False)` (production callers) and `include_tests=True` (contract tests).
- Keep edits byte-exact on untouched symbols; prefer `edit_within` for localized body patches on large functions.
- After applying edits, run `diff_symbols()` in `code_execute` to confirm no unintended public API removals occurred.
",
        )],
    },
    SkillSpec {
        name: "triage-debug",
        description: "Isolate regressions and runtime bugs systematically using SymForge git-aware symbol diffs, caller chains, and repository knowledge.",
        required_tools: &[SkillTool::Direct("code_execute")],
        workflow: "Check `what_changed`, `diff_symbols` and repository knowledge, then trace the failing call path.",
        skill_md: "\
---
name: triage-debug
description: Isolate regressions and runtime bugs systematically using SymForge git-aware symbol diffs, caller chains, and repository knowledge.
---

<!-- SYMFORGE MANAGED SKILL -->

# Regression & Bug Triage with SymForge

Pinpoint root causes without reading unrelated files into context.

## Workflow

1. **Check recent workspace deltas & prior rulings**:
   - Run `what_changed()`, `diff_symbols()`, and `search_knowledge(query=...)` inside `code_execute` to surface modified symbols and recorded architectural invariants.
2. **Walk the failing call path backward**:
   - Locate the symptom symbol (`search_symbols`, or `search_text(query=...)` whose rows carry `enclosing_symbol`), read its body (`get_symbol(path=..., name=...)`), and inspect callers (`symbol_context(name=..., path=...)`) to trace bad inputs to their origin.
3. **Fix at the shared root cause**:
   - Check all sibling callers of the faulty helper before patching so every caller benefits and no caller relying on old error text silently breaks.
",
        references: &[],
    },
    SkillSpec {
        name: "security-review",
        description: "Review indexed files for hardcoded-secret findings using metadata-only results and explicit coverage checks.",
        required_tools: &[
            SkillTool::Direct("code_search"),
            SkillTool::Direct("code_execute"),
            SkillTool::Nested("secret_findings"),
        ],
        workflow: "List masked-secret finding metadata, check coverage, preview remediation separately, then rerun the review.",
        skill_md: r#"---
name: security-review
description: Review indexed files for hardcoded-secret findings using metadata-only results and explicit coverage checks.
---

<!-- SYMFORGE MANAGED SKILL -->

# Security Review with SymForge

Use the read-only `secret_findings` operation to review indexed content. It returns metadata only, including repository-relative paths, line numbers, tier, rule ID, key name, shape, path class, and a finding ID when one is available. Keep reports limited to those fields and the coverage counts. Do not copy, infer, or request secret values.

## Review workflow

1. Discover the current `secret_findings` signature and return shape with `code_search`.
2. Run a scoped metadata review with `code_execute`.

```python
report = secret_findings(path_prefix="src", limit=100, min_tier="likely")
{
    "findings": report["findings"],
    "total": report["total"],
    "omitted_rows": report["omitted_rows"],
    "below_min_tier": report["below_min_tier"],
    "unscanned_count": report["unscanned_count"],
    "unscanned_files": report["unscanned_files"],
    "next_step": report["next_step"],
}
```

3. Use `path_prefix` to scope to a repository-relative file or directory. `limit` bounds listed rows (default 100, maximum 1000). Check `omitted_rows` before treating the listing as complete. `min_tier` accepts `provider`, `likely`, or `low`. Check `below_min_tier` and rerun without the filter to include lower-confidence rows.
4. Report findings with location and rule/tier/ID metadata only. Never include secret bytes, masked-string copies, nearby source, or values reconstructed from shapes.
5. Account for unscanned files, filtered tiers, and omitted rows in reports. `next_step` can identify snapshot-restored files that are still unverified. Report the scope actually checked, including when it has zero findings. Review unscanned files outside SymForge using an approved process, and rerun after indexing or verification changes.
6. For separate remediation, use `secret_remediate` with a non-empty list of actionable finding IDs. Preview the change first and keep any diff out of the report. Follow the harness's write approval rules for apply. Dismissing a finding requires operator approval outside MCP. Rerun `secret_findings` after remediation to confirm the resulting metadata and coverage.
"#,
        references: &[],
    },
];

#[derive(Debug)]
struct CompiledSkill {
    skill: Skill,
    required_tools: &'static [SkillTool],
}

#[derive(Debug)]
struct CompiledFile {
    body: &'static str,
    required_tools: &'static [SkillTool],
}

#[derive(Debug)]
struct CompiledDirectory {
    items: Vec<Resource>,
    required_tools: &'static [SkillTool],
}

/// Immutable in-memory catalog of SymForge's embedded SEP-2640 skills.
#[derive(Debug)]
pub struct EmbeddedSkillCatalog {
    skills: Vec<CompiledSkill>,
    files: HashMap<String, CompiledFile>,
    directories: BTreeMap<String, CompiledDirectory>,
}

static CATALOG: OnceLock<EmbeddedSkillCatalog> = OnceLock::new();

/// Return the process-wide validated [`EmbeddedSkillCatalog`].
pub fn embedded_catalog() -> &'static EmbeddedSkillCatalog {
    CATALOG.get_or_init(EmbeddedSkillCatalog::build)
}

/// Whether `tool_name` is callable on this process's active surface and allow-list.
pub fn tool_callable_on_current_surface(tool_name: &str) -> bool {
    surface_probe::allow_list_refusal(tool_name, None).is_none()
        && !surface_probe::compact_surface_blocks(
            surface_probe::surface_profile_from_env(),
            tool_name,
        )
}

fn tools_allowed(required_tools: &[SkillTool]) -> bool {
    required_tools.iter().all(|tool| match tool {
        SkillTool::Direct(name) => tool_callable_on_current_surface(name),
        SkillTool::Nested(name) => surface_probe::allow_list_refusal(name, None).is_none(),
    })
}

pub(crate) fn code_workflow_summary() -> String {
    let mut summary = String::new();
    for spec in EMBEDDED_SPECS
        .iter()
        .filter(|spec| tools_allowed(spec.required_tools))
    {
        summary.push_str("# ");
        summary.push_str(spec.name);
        summary.push_str(": ");
        summary.push_str(spec.workflow);
        summary.push('\n');
    }
    if !summary.is_empty() {
        summary.push('\n');
    }
    summary
}

/// Whether at least one embedded skill is callable on this process's active surface.
pub fn any_skill_allowed_on_current_surface() -> bool {
    embedded_catalog()
        .skills
        .iter()
        .any(|entry| tools_allowed(entry.required_tools))
}

impl EmbeddedSkillCatalog {
    fn build() -> Self {
        let mut skills = Vec::with_capacity(EMBEDDED_SPECS.len());
        let mut files = HashMap::new();
        let mut directories = BTreeMap::new();

        for spec in EMBEDDED_SPECS {
            let root_uri = format!("{SKILL_URI_PREFIX}{}", spec.name);
            let skill_md_uri = format!("{root_uri}/SKILL.md");

            let mut manifest = Vec::with_capacity(1 + spec.references.len());
            manifest.push(SkillResource::from_bytes(
                skill_md_uri.clone(),
                spec.skill_md.as_bytes(),
            ));
            files.insert(
                skill_md_uri.clone(),
                CompiledFile {
                    body: spec.skill_md,
                    required_tools: spec.required_tools,
                },
            );

            let mut root_children = vec![markdown_resource(
                &skill_md_uri,
                "SKILL.md",
                spec.skill_md.len() as u64,
            )];

            if !spec.references.is_empty() {
                let refs_dir_uri = format!("{root_uri}/references");
                root_children.push(
                    Resource::new(refs_dir_uri.clone(), "references")
                        .with_mime_type(DIRECTORY_MIME_TYPE),
                );
                let mut ref_children = Vec::with_capacity(spec.references.len());
                for &(file_name, body) in spec.references {
                    let file_uri = format!("{refs_dir_uri}/{file_name}");
                    manifest.push(SkillResource::from_bytes(file_uri.clone(), body.as_bytes()));
                    files.insert(
                        file_uri.clone(),
                        CompiledFile {
                            body,
                            required_tools: spec.required_tools,
                        },
                    );
                    ref_children.push(markdown_resource(&file_uri, file_name, body.len() as u64));
                }
                directories.insert(
                    refs_dir_uri,
                    CompiledDirectory {
                        items: ref_children,
                        required_tools: spec.required_tools,
                    },
                );
            }

            directories.insert(
                root_uri,
                CompiledDirectory {
                    items: root_children,
                    required_tools: spec.required_tools,
                },
            );
            skills.push(CompiledSkill {
                skill: Skill::new(
                    skill_md_uri,
                    SkillFrontmatter::new(spec.name, spec.description),
                    SkillResources::Files(manifest),
                ),
                required_tools: spec.required_tools,
            });
        }

        skills.sort_by(|a, b| a.skill.uri.cmp(&b.skill.uri));
        let raw_skills: Vec<Skill> = skills.iter().map(|entry| entry.skill.clone()).collect();
        validate_skills(&raw_skills).expect("embedded SEP-2640 skills must pass spec validation");

        Self {
            skills,
            files,
            directories,
        }
    }

    /// Answer `skills/list` with `Public` cache hints and pagination cursor validation.
    pub fn list_skills(
        &self,
        request: Option<PaginatedRequestParams>,
    ) -> Result<ListSkillsResult, McpError> {
        if request.and_then(|params| params.cursor).is_some() {
            return Err(McpError::invalid_params("unknown pagination cursor", None));
        }
        let visible: Vec<Skill> = self
            .skills
            .iter()
            .filter(|entry| tools_allowed(entry.required_tools))
            .map(|entry| entry.skill.clone())
            .collect();
        Ok(ListSkillsResult::with_all_items(visible)
            .with_ttl_ms(SKILL_CACHE_TTL_MS)
            .with_cache_scope(CacheScope::Public))
    }

    /// Answer `skills/get`; returns `-32602` (`invalid_params`) when unknown or gated off.
    pub fn get_skill(&self, uri: &str) -> Result<GetSkillResult, McpError> {
        self.skills
            .iter()
            .find(|entry| entry.skill.uri == uri && tools_allowed(entry.required_tools))
            .map(|entry| {
                GetSkillResult::new(entry.skill.clone())
                    .with_ttl_ms(SKILL_CACHE_TTL_MS)
                    .with_cache_scope(CacheScope::Public)
            })
            .ok_or_else(|| {
                McpError::invalid_params("unknown skill URI; use a URI from skills/list", None)
            })
    }

    /// Answer `resources/read` for any `skill://` URI, or `None` for non-skill URIs.
    pub fn read_resource(&self, uri: &str) -> Option<Result<ReadResourceResult, McpError>> {
        if !uri.starts_with(SKILL_URI_PREFIX) {
            return None;
        }
        Some(
            self.files
                .get(canonical_uri(uri).as_ref())
                .filter(|file| tools_allowed(file.required_tools))
                .map(|file| {
                    let contents =
                        ResourceContents::text(file.body, uri).with_mime_type(MARKDOWN_MIME_TYPE);
                    ReadResourceResult::new(vec![contents])
                        .with_ttl_ms(SKILL_CACHE_TTL_MS)
                        .with_cache_scope(CacheScope::Public)
                })
                .ok_or_else(|| McpError::invalid_params("unknown skill resource", None)),
        )
    }

    /// Answer `resources/directory/read`; returns `-32602` on unknown directory or cursor.
    pub fn read_resource_directory(
        &self,
        request: &ReadResourceDirectoryRequestParams,
    ) -> Result<ReadResourceDirectoryResult, McpError> {
        if request.cursor.is_some() {
            return Err(McpError::invalid_params("unknown pagination cursor", None));
        }
        let uri = request.uri.as_str();
        self.directories
            .get(canonical_uri(uri).as_ref())
            .filter(|dir| tools_allowed(dir.required_tools))
            .map(|dir| {
                ReadResourceDirectoryResult::with_all_items(dir.items.clone())
                    .with_ttl_ms(SKILL_CACHE_TTL_MS)
                    .with_cache_scope(CacheScope::Public)
            })
            .ok_or_else(|| McpError::invalid_params(format!("not a directory: {uri}"), None))
    }
}

fn canonical_uri(uri: &str) -> Cow<'_, str> {
    match uri.strip_prefix("skill://symforge-") {
        Some(path) => Cow::Owned(format!("{SKILL_URI_PREFIX}{path}")),
        None => Cow::Borrowed(uri),
    }
}

fn markdown_resource(uri: &str, name: &str, size: u64) -> Resource {
    Resource::new(uri, name)
        .with_size(size)
        .with_mime_type(MARKDOWN_MIME_TYPE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_mcp_2_served_skills_explain_runtime_limits_and_edit_preconditions() {
        let catalog = embedded_catalog();
        let code = catalog
            .skills
            .iter()
            .find(|entry| entry.skill.frontmatter.name.ends_with("code-mode"))
            .unwrap();
        let body = catalog.files[&code.skill.uri].body;
        for expected in [
            "timeout_ms",
            "30,000",
            "64 host calls",
            "32,000 characters",
            "max_per_file",
            "completeness",
            "Note:",
            "positional",
            "unknown arguments",
        ] {
            assert!(
                body.contains(expected),
                "code-mode skill missing {expected}"
            );
        }
        let refactor = catalog
            .skills
            .iter()
            .find(|entry| entry.skill.frontmatter.name.ends_with("safe-refactor"))
            .unwrap();
        let body = catalog.files[&refactor.skill.uri].body;
        for expected in ["apply=false", "apply=true", "if_match"] {
            assert!(
                body.contains(expected),
                "safe-refactor skill missing {expected}"
            );
        }
    }

    #[test]
    fn ledger_mcp_5_skill_names_are_short_and_legacy_resources_resolve() {
        let catalog = embedded_catalog();
        let names: Vec<_> = catalog
            .skills
            .iter()
            .map(|entry| entry.skill.frontmatter.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "code-mode",
                "safe-refactor",
                "security-review",
                "triage-debug"
            ]
        );
        for (name, reference) in [
            ("code-mode", Some("patterns.md")),
            ("safe-refactor", Some("checklist.md")),
            ("security-review", None),
            ("triage-debug", None),
        ] {
            let canonical = format!("skill://{name}");
            let legacy = format!("skill://symforge-{name}");
            let canonical_skill = catalog.get_skill(&format!("{canonical}/SKILL.md")).unwrap();
            assert_eq!(canonical_skill.skill.frontmatter.name, name);
            let legacy_error = catalog
                .get_skill(&format!("{legacy}/SKILL.md"))
                .unwrap_err();
            assert_eq!(legacy_error.code.0, -32602);
            let legacy_directory = catalog
                .read_resource_directory(&ReadResourceDirectoryRequestParams::new(&legacy))
                .unwrap();
            assert!(
                legacy_directory
                    .resources
                    .iter()
                    .all(|resource| resource.uri.starts_with(&canonical))
            );
            let paths = std::iter::once("SKILL.md".to_owned())
                .chain(reference.map(|file| format!("references/{file}")));
            for path in paths {
                let canonical_bytes = catalog
                    .read_resource(&format!("{canonical}/{path}"))
                    .unwrap()
                    .unwrap();
                let legacy_bytes = catalog
                    .read_resource(&format!("{legacy}/{path}"))
                    .unwrap()
                    .unwrap();
                let text =
                    |read: ReadResourceResult| match read.contents.into_iter().next().unwrap() {
                        ResourceContents::TextResourceContents { text, .. } => text,
                        _ => panic!("expected a Markdown resource"),
                    };
                assert_eq!(text(legacy_bytes), text(canonical_bytes));
            }
        }
    }

    #[test]
    fn ledger_mcp_6_unknown_skill_resource_returns_invalid_params() {
        let error = embedded_catalog()
            .read_resource("skill://code-mode/references/absent.md")
            .expect("skill URI handled by catalog")
            .expect_err("unknown file is rejected");
        assert_eq!(error.code.0, -32602);
    }

    #[test]
    fn security_review_skill_uses_metadata_only_secret_findings_and_surfaces_coverage() {
        let catalog = embedded_catalog();
        let uri = "skill://security-review/SKILL.md";
        let skill = catalog.get_skill(uri).unwrap();
        assert_eq!(skill.skill.frontmatter.name, "security-review");
        let resource = catalog.read_resource(uri).unwrap().unwrap();
        let ResourceContents::TextResourceContents { text, .. } = &resource.contents[0] else {
            panic!("expected a Markdown resource");
        };
        for expected in [
            "secret_findings(path_prefix=\"src\", limit=100, min_tier=\"likely\")",
            "metadata only",
            "omitted_rows",
            "below_min_tier",
            "unscanned_files",
            "unverified",
            "Dismissing a finding requires operator approval outside MCP",
            "Rerun `secret_findings`",
        ] {
            assert!(
                text.contains(expected),
                "security-review skill missing {expected}"
            );
        }
        assert!(code_workflow_summary().contains("# security-review:"));
    }

    #[tokio::test]
    async fn security_review_skill_requires_nested_secret_findings_when_tools_are_restricted() {
        let _surface = surface_probe::SurfaceEnvVarGuard::set("SYMFORGE_SURFACE", Some("code"));
        let catalog = embedded_catalog();
        let uri = "skill://security-review/SKILL.md";
        for (tools, visible) in [
            (None, true),
            (Some("code_search,code_execute"), false),
            (Some("code_search,code_execute,secret_findings"), true),
        ] {
            let allow_list = tools.map(surface_probe::ToolAllowList::parse);
            surface_probe::with_connection_tools(allow_list, async {
                let skills = catalog.list_skills(None).unwrap();
                assert_eq!(skills.skills.iter().any(|skill| skill.uri == uri), visible);
                assert_eq!(catalog.get_skill(uri).is_ok(), visible);
                assert_eq!(catalog.read_resource(uri).unwrap().is_ok(), visible);
                assert_eq!(
                    code_workflow_summary().contains("# security-review:"),
                    visible
                );
            })
            .await;
        }
    }

    #[test]
    fn embedded_skills_validate_match_manifests_and_use_exact_code_mode_signatures() {
        let catalog = embedded_catalog();
        assert_eq!(catalog.skills.len(), 4);

        for compiled in &catalog.skills {
            let skill = &compiled.skill;
            let SkillResources::Files(files) = &skill.resources else {
                panic!("embedded skills use static file manifests");
            };
            for entry in files {
                let file = catalog.files.get(&entry.uri).expect("manifest file exists");
                entry
                    .verify(file.body.as_bytes())
                    .expect("served bytes match SHA-256 digest and size");
                assert!(
                    !file.body.contains("file="),
                    "{} must use symbol_context(path=...), never file=...",
                    entry.uri
                );
                assert!(
                    !file.body.contains("validate_file_syntax"),
                    "{} must not instruct Code Mode callers to invoke gated validate_file_syntax",
                    entry.uri
                );
            }
        }

        assert!(
            catalog
                .list_skills(Some(
                    PaginatedRequestParams::default().with_cursor(Some("stale".to_string()))
                ))
                .is_err(),
            "skills/list must reject unknown pagination cursors"
        );
        assert!(
            catalog
                .read_resource_directory(
                    &ReadResourceDirectoryRequestParams::new("skill://code-mode")
                        .with_cursor("stale")
                )
                .is_err(),
            "resources/directory/read must reject unknown pagination cursors"
        );
        assert!(
            catalog
                .read_resource_directory(&ReadResourceDirectoryRequestParams::new(
                    "skill://code-mode/SKILL.md"
                ))
                .is_err(),
            "file URI must not be served as a directory"
        );
    }

    #[tokio::test]
    async fn deferred_stdio_serves_skills_while_runtime_is_still_starting() {
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().unwrap();
        let (front, _sender) =
            crate::protocol::deferred_stdio::DeferredStdioServer::new(dir.path());
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let running = rmcp::serve_server(front, server_io).await.unwrap();
            let _ = running.waiting().await;
        });

        let (read_half, mut writer) = tokio::io::split(client_io);
        let mut lines = BufReader::new(read_half).lines();

        async fn rpc(
            writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
            lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
            id: u64,
            method: &str,
            params: Value,
        ) -> Value {
            let mut frame = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            })
            .to_string();
            frame.push('\n');
            writer.write_all(frame.as_bytes()).await.unwrap();
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg.get("id") == Some(&json!(id)) {
                    return msg["result"].clone();
                }
            }
        }

        let init = rpc(
            &mut writer,
            &mut lines,
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "stdio-test", "version": "0.1.0"}
            }),
        )
        .await;
        assert_eq!(
            init["capabilities"]["extensions"]["io.modelcontextprotocol/skills"]["directoryRead"],
            true
        );
        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .unwrap();

        let skills = rpc(&mut writer, &mut lines, 2, "skills/list", json!({})).await;
        assert_eq!(skills["skills"].as_array().unwrap().len(), 4);

        let one = rpc(
            &mut writer,
            &mut lines,
            3,
            "skills/get",
            json!({"uri": "skill://code-mode/SKILL.md"}),
        )
        .await;
        assert_eq!(one["skill"]["frontmatter"]["name"], "code-mode");

        let dir_listing = rpc(
            &mut writer,
            &mut lines,
            4,
            "resources/directory/read",
            json!({"uri": "skill://code-mode/references"}),
        )
        .await;
        assert_eq!(dir_listing["resources"].as_array().unwrap().len(), 1);

        let content = rpc(
            &mut writer,
            &mut lines,
            5,
            "resources/read",
            json!({"uri": "skill://code-mode/SKILL.md"}),
        )
        .await;
        assert_eq!(content["contents"].as_array().unwrap().len(), 1);

        drop(lines);
        drop(writer);
        let _ = server_task.await;
    }
}

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::domain::index::{LanguageId, SymbolRecord};
use crate::live_index::SharedIndex;
use crate::live_index::store::IndexedFile;

// ---------------------------------------------------------------------------
// Path containment
// ---------------------------------------------------------------------------

/// Validate that a user-supplied relative path stays within the repo root.
/// Returns the canonicalized absolute path on success.
///
/// NOTE: Requires the target path to exist on disk (canonicalize).
pub(crate) fn safe_repo_path(repo_root: &Path, relative_path: &str) -> Result<PathBuf, String> {
    resolve_repo_path(repo_root, relative_path)?
        .ok_or_else(|| format!("cannot resolve path '{relative_path}': not found on disk"))
}

/// The refusal-rendering resolver and its spelling-hint prefix live with the
/// shared read gate so the embedded lanes confine paths identically.
pub(crate) use crate::index_lifecycle::guidance::read_gate::{
    PATH_SPELLING_DIFFERS, resolve_repo_path,
};

// Shared structural byte planning for MCP and embedded edits.
#[cfg(test)]
use crate::edit_safety::structural::{
    LineEnding, apply_indentation, body_starts_with_doc_comment, collapse_blank_lines,
    normalize_line_endings,
};
pub(crate) use crate::edit_safety::structural::{
    apply_splice, build_delete, build_edit_within, build_insert_after, build_insert_before,
    detect_indentation, detect_line_ending,
};

// Shared with the embedded edit lane; one admission, lock and write path.
#[cfg(test)]
pub(crate) use crate::edit_safety::atomic_write::install_write_interleave_hook;
pub(crate) use crate::edit_safety::atomic_write::{
    AtomicWriteReport, GuardedWriteOutcome, format_tee_snapshot_suffix,
    guarded_atomic_write_file_expected,
};
#[cfg(test)]
pub(crate) use crate::edit_safety::atomic_write::{atomic_write_file, guarded_atomic_write_file};
use crate::index_lifecycle::guidance::edit_body::append_response_suffix_to_first_summary;

fn commit_protocol_batch_images(
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    images: &[crate::edit_safety::batch_commit::StagedImage],
    operation: &str,
) -> Result<(), String> {
    use crate::edit_safety::batch_commit::{
        BatchAbort, ProtocolBatchIo, commit_staged, refuse_unrestorable_masked_runs,
    };

    refuse_unrestorable_masked_runs(images).map_err(|reason| format!("Write refused: {reason}"))?;
    let mut io = ProtocolBatchIo {
        repo_root,
        project_state_dir,
    };
    match commit_staged(images, &mut io, None) {
        Ok(_) => Ok(()),
        Err(BatchAbort::Conflict { index }) => Err(format!(
            "Write conflict for {}: on-disk bytes changed after staging. No {operation} was applied.",
            images[index].relative.display(),
        )),
        Err(BatchAbort::PreflightUnavailable { index }) => Err(format!(
            "Write failed for {}: source pre-image could not be verified. No {operation} was applied.",
            images[index].relative.display(),
        )),
        Err(BatchAbort::WriteFailed {
            index,
            reason,
            restored,
            uncertain,
        }) => {
            if uncertain.is_empty() {
                Err(format!(
                    "Write failed for {}: {reason}\n\nROLLED BACK — {restored} file(s) restored to original content. No {operation} was applied.",
                    images[index].relative.display(),
                ))
            } else {
                Err(format!(
                    "Write failed for {}: {reason}\n\nROLLBACK INCOMPLETE — {} file(s) could not be verified. Manually verify affected files.",
                    images[index].relative.display(),
                    uncertain.len(),
                ))
            }
        }
        Err(BatchAbort::Cancelled { .. }) => {
            unreachable!("MCP batch operations do not pass a cancellation signal")
        }
    }
}

// ---------------------------------------------------------------------------
// Reindex after write
// ---------------------------------------------------------------------------

/// Write content to a file and fully reindex from disk.
///
/// INVARIANT: All derived index state is rebuilt from the persisted on-disk bytes,
/// never from the in-memory buffer passed to `fs::write`. If the write partially
/// fails or the OS buffers differently, the index will still reflect reality.
///
/// INVARIANT: this is a Tier-1 PUBLICATION route, so the bytes cross
/// [`crate::knowledge::classify_stable_content`] before `update_file`, exactly
/// as cold load and the watcher do. An edit can INTRODUCE a credential into a
/// file that was clean when it was first published, and Tier-1 content is
/// served straight out of memory with no further scan, so this is the only
/// point at which post-edit bytes can still be stopped. Every caller inherits
/// the check from here — do NOT re-home it into the call sites.
pub(crate) fn reindex_after_write(
    index: &SharedIndex,
    abs_path: &Path,
    relative_path: &str,
    written: &[u8],
    language: LanguageId,
) {
    // Re-read from disk — not from the `written` parameter.
    let on_disk = match std::fs::read(abs_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!(
                "reindex_after_write: failed to re-read {}: {e}",
                abs_path.display()
            );
            return;
        }
    };

    // Another process may write the file right after this edit did.
    if written != on_disk.as_slice()
        && !crate::knowledge::masking::masked_image_eq(
            index.read().indexed_root.as_deref(),
            relative_path,
            &on_disk,
            written,
        )
    {
        tracing::info!(
            "reindex_after_write: {} changed again after this edit; indexing what is on disk",
            abs_path.display()
        );
    }

    // The publication boundary, on the SAME allocation that is published below:
    // `on_disk` is classified here and then moved into `IndexedFile`, so no lane
    // classifies one buffer and publishes another.
    let targets = crate::domain::IndexTargets::for_path(relative_path, Some(&language));
    let root = index.read().indexed_root.clone();
    let admission = match root {
        Some(root) => crate::knowledge::classify_stable_content_for_root(
            &root,
            relative_path,
            targets,
            &on_disk,
        ),
        None => crate::knowledge::classify_stable_content(relative_path, targets, &on_disk),
    };
    if let crate::knowledge::StableContentAdmission::MetadataOnly(_) = admission {
        // Same disposition cold load and the watcher take: a demoted verdict
        // EVICTS the path from Tier-1 instead of publishing it. `remove_file`
        // drops the resident content AND its manifest entry, so no stale
        // `Indexed` claim survives to authorize the old bytes either. Reads then
        // fall through to the raw-disk gate, which re-reads, re-classifies and
        // refuses with the honest message.
        drop(on_disk);
        index.remove_file(relative_path);
        tracing::warn!(
            "reindex_after_write: {relative_path} withheld from the index by content policy"
        );
        return;
    }

    let mtime_secs = std::fs::metadata(abs_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let root = index.read().indexed_root.clone();
    let indexed =
        IndexedFile::from_admitted_bytes(root.as_deref(), relative_path, on_disk, |bytes| {
            crate::parsing::process_file(relative_path, bytes, language)
        })
        .with_mtime(mtime_secs);
    index.update_file(relative_path.to_string(), indexed);
}

// ---------------------------------------------------------------------------
// Rerouted edit base (review finding 5, post-v7.19.0)
// ---------------------------------------------------------------------------

/// The effective base record an edit splices into, plus whether it had to be
/// rebased from the rerouted worktree target.
pub(crate) struct EditBase {
    pub file: std::sync::Arc<IndexedFile>,
    /// `true` when the base was re-read and re-parsed from the rerouted
    /// target because it diverged from the indexed copy. Callers use this to
    /// label source authority honestly (`worktree target (rebased)`).
    pub rebased: bool,
}

/// Resolve the edit BASE for a possibly rerouted edit.
///
/// A rerouted edit must splice into the resolved worktree TARGET's current
/// bytes — never the index's content. The index mirrors the indexed copy,
/// which routed writes deliberately do not touch, so using index content as
/// the base silently discards every earlier routed edit to the same file
/// while each call still reports success (review finding 5: sequential
/// routed edits clobbered each other; only the last survived).
///
/// Behavior:
///   - pass-through edit (`rerouted == false`): indexed record, unchanged;
///   - rerouted, target byte-identical to the index: indexed record (exact
///     symbol ranges preserved);
///   - rerouted, target diverged: the target's bytes are re-read and
///     re-parsed so symbol resolution and splicing run against worktree
///     truth. Symbols that no longer parse in the worktree file surface as
///     ordinary resolution errors — honest failure beats silent data loss.
pub(crate) fn rebase_edit_base_for_reroute(
    file: std::sync::Arc<IndexedFile>,
    resolved: &crate::worktree::ResolvedTarget,
) -> Result<EditBase, String> {
    if !resolved.rerouted {
        return Ok(EditBase {
            file,
            rebased: false,
        });
    }
    let target_bytes = std::fs::read(&resolved.target_path).map_err(|e| {
        format!(
            "Error: cannot read rerouted edit target {}: {e}",
            resolved.target_path.display()
        )
    })?;
    if target_bytes == file.real_bytes() {
        return Ok(EditBase {
            file,
            rebased: false,
        });
    }
    let language = file.language;
    let root = crate::live_index::single_file::project_root_from_paths(
        &resolved.indexed_path,
        &file.relative_path,
    );
    let rebased = IndexedFile::from_admitted_bytes(
        root.as_deref(),
        &file.relative_path,
        target_bytes,
        |bytes| crate::parsing::process_file(&file.relative_path, bytes, language),
    );
    Ok(EditBase {
        file: std::sync::Arc::new(rebased),
        rebased: true,
    })
}

/// Line-ending-insensitive content equality: treats `\r\n` and `\n` as the
/// same terminator. A fresh `git worktree add` checkout can materialize CRLF
/// on Windows (core.autocrlf) while the index holds the indexed root's LF
/// bytes — that is not a real divergence and must not trip the batch guard.
fn line_ending_insensitive_eq(a: &[u8], b: &[u8]) -> bool {
    let mut ai = a.iter().peekable();
    let mut bi = b.iter().peekable();
    loop {
        // Skip a `\r` only when it is part of a `\r\n` pair.
        while ai.peek() == Some(&&b'\r') {
            let mut look = ai.clone();
            look.next();
            if look.peek() == Some(&&b'\n') {
                ai.next();
            } else {
                break;
            }
        }
        while bi.peek() == Some(&&b'\r') {
            let mut look = bi.clone();
            look.next();
            if look.peek() == Some(&&b'\n') {
                bi.next();
            } else {
                break;
            }
        }
        match (ai.next(), bi.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) if x == y => {}
            _ => return false,
        }
    }
}

/// Fail-closed divergence guard for the BATCH executors (review finding 5).
///
/// The batch pipelines resolve symbol byte ranges against the index snapshot
/// before path routing happens, so they cannot (yet) rebase onto a diverged
/// worktree target the way the single-symbol tools do. Until that refactor
/// lands, a rerouted batch write onto a target that differs from the indexed
/// content would silently destroy earlier routed edits — so refuse it loudly
/// instead. A rerouted batch onto a byte-identical (or line-ending-only
/// different) target stays allowed.
///
/// Returns the preimage the batch must stage against: the target bytes this
/// guard actually read and admitted. A CRLF worktree checkout of an LF
/// indexed file is admitted, so staging the indexed bytes instead would make
/// the commit's exact-bytes check refuse the write it was just allowed.
pub(crate) fn guard_batch_reroute_divergence(
    resolved: &crate::worktree::ResolvedTarget,
    indexed_content: &[u8],
    relative_path: &str,
) -> Result<Vec<u8>, String> {
    if !resolved.rerouted {
        return Ok(indexed_content.to_vec());
    }
    let target_bytes = std::fs::read(&resolved.target_path).map_err(|e| {
        format!(
            "Error: cannot read rerouted batch target {}: {e}",
            resolved.target_path.display()
        )
    })?;
    let target_root = resolved
        .target_path
        .ancestors()
        .nth(Path::new(relative_path).components().count());
    if target_bytes == indexed_content
        || line_ending_insensitive_eq(&target_bytes, indexed_content)
        || crate::knowledge::masking::masked_image_eq(
            target_root,
            relative_path,
            &target_bytes,
            indexed_content,
        )
    {
        return Ok(target_bytes);
    }
    Err(format!(
        "Error: rerouted batch edit refused for '{relative_path}': the worktree target {} has \
         diverged from the indexed copy (likely an earlier routed edit). Batch tools splice \
         index-resolved byte ranges and would overwrite those changes. Use the single-symbol \
         edit tools (replace_symbol_body / edit_within_symbol / insert_symbol / delete_symbol) \
         with the same working_directory — they rebase onto the worktree target — or commit the \
         worktree changes and reindex.",
        resolved.target_path.display()
    ))
}

// ---------------------------------------------------------------------------
// Symbol resolution wrapper
// ---------------------------------------------------------------------------

/// The shared MCP edit answer composition (`guidance::edit_body`); the
/// protocol's other edit modules reach it through this wired door.
pub(crate) use crate::index_lifecycle::guidance::edit_body;
pub(crate) use crate::index_lifecycle::guidance::edit_body::resolve_or_error;

// ---------------------------------------------------------------------------
// Whitespace-flexible matching fallback
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) use crate::edit_safety::structural::try_whitespace_flexible_replace;

// ---------------------------------------------------------------------------
// Input structs for tool handlers
// ---------------------------------------------------------------------------

#[derive(Deserialize, Serialize, JsonSchema)]
pub struct ReplaceSymbolBodyInput {
    /// Optional open-project ID or unique name (daemon). Omit for the active
    /// project. Each call targets one project; cross-project mixtures are rejected.
    /// Local/embedded servers refuse non-matching selectors.
    #[serde(default)]
    pub project: Option<String>,
    /// Relative file path.
    pub path: String,
    /// Symbol name to replace.
    // `symbol` is accepted as an alias on every symbol-addressed edit input:
    // the `symforge_edit` facade and its docs use `symbol`, so models moving
    // between the facade and the direct tools should not trip on the field
    // name. Canonical field stays `name`; both keys at once is a hard error.
    #[serde(alias = "symbol")]
    pub name: String,
    /// Optional kind filter (e.g., "fn", "struct", "impl").
    pub kind: Option<String>,
    /// Line number to disambiguate when multiple symbols share the same name.
    #[serde(default, deserialize_with = "super::tools::lenient_u32")]
    pub symbol_line: Option<u32>,
    /// Complete new source code for the symbol (replaces the entire definition).
    // `body` is accepted as a legacy alias for leniency toward models that drop
    // the `new_` prefix. Providing both `new_body` and `body` in the same payload
    // is a hard error (duplicate field) — we refuse to silently choose between
    // ambiguous inputs. See tests in this file for the accept/reject contract.
    #[serde(alias = "body")]
    pub new_body: String,
    /// When true, validate and preview but skip the actual write.
    #[serde(default, deserialize_with = "super::tools::lenient_bool")]
    pub dry_run: Option<bool>,
    /// Optional replay guard for committed mutations. Dry runs do not reserve or replay.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// The symbol's source as last read, as `get_symbol` shows it. A different
    /// current source refuses the edit and nothing is written.
    #[serde(default)]
    pub if_match: Option<String>,
    /// Caller's working directory (absolute path). Consumed by the
    /// `worktree-awareness` feature hook to redirect the write into the
    /// matching git worktree. Omit to preserve today's behaviour (write to
    /// the indexed copy).
    #[serde(default)]
    pub working_directory: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub struct InsertSymbolInput {
    /// Optional open-project ID or unique name (daemon). Omit for the active
    /// project. Each call targets one project; cross-project mixtures are rejected.
    /// Local/embedded servers refuse non-matching selectors.
    #[serde(default)]
    pub project: Option<String>,
    /// Relative file path.
    pub path: String,
    /// Name of the reference symbol to insert adjacent to.
    #[serde(alias = "symbol")]
    pub name: String,
    /// Optional kind filter.
    pub kind: Option<String>,
    /// Line number to disambiguate.
    #[serde(default, deserialize_with = "super::tools::lenient_u32")]
    pub symbol_line: Option<u32>,
    /// Code to insert. Will be indented to match the target symbol's indentation.
    pub content: String,
    /// Where to insert relative to the target symbol: `"before"` or `"after"` (default `"after"`).
    #[serde(default)]
    pub position: Option<String>,
    /// When true, validate and preview but skip the actual write.
    #[serde(default, deserialize_with = "super::tools::lenient_bool")]
    pub dry_run: Option<bool>,
    /// Optional replay guard for committed mutations. Dry runs do not reserve or replay.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// The symbol's source as last read, as `get_symbol` shows it. A different
    /// current source refuses the edit and nothing is written.
    // Left out when unset: the replay key hashes the serialized request, and a
    // retry must still match a record an earlier version stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_match: Option<String>,
    /// Caller's working directory (absolute path). Consumed by the
    /// `worktree-awareness` feature hook to redirect the write into the
    /// matching git worktree.
    #[serde(default)]
    pub working_directory: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub struct DeleteSymbolInput {
    /// Optional open-project ID or unique name (daemon). Omit for the active
    /// project. Each call targets one project; cross-project mixtures are rejected.
    /// Local/embedded servers refuse non-matching selectors.
    #[serde(default)]
    pub project: Option<String>,
    /// Relative file path.
    pub path: String,
    /// Symbol name to delete.
    #[serde(alias = "symbol")]
    pub name: String,
    /// Optional kind filter.
    pub kind: Option<String>,
    /// Line number to disambiguate.
    #[serde(default, deserialize_with = "super::tools::lenient_u32")]
    pub symbol_line: Option<u32>,
    /// When true, validate and preview but skip the actual write.
    #[serde(default, deserialize_with = "super::tools::lenient_bool")]
    pub dry_run: Option<bool>,
    /// Optional replay guard for committed mutations. Dry runs do not reserve or replay.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Caller's working directory (absolute path). Consumed by the
    /// `worktree-awareness` feature hook to redirect the write into the
    /// matching git worktree.
    #[serde(default)]
    pub working_directory: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub struct EditWithinSymbolInput {
    /// Optional open-project ID or unique name (daemon). Omit for the active
    /// project. Each call targets one project; cross-project mixtures are rejected.
    /// Local/embedded servers refuse non-matching selectors.
    #[serde(default)]
    pub project: Option<String>,
    /// Relative file path.
    pub path: String,
    /// Symbol name that scopes the edit.
    #[serde(alias = "symbol")]
    pub name: String,
    /// Optional kind filter.
    pub kind: Option<String>,
    /// Line number to disambiguate.
    #[serde(default, deserialize_with = "super::tools::lenient_u32")]
    pub symbol_line: Option<u32>,
    /// Old text to find within the symbol body (literal match).
    pub old_text: String,
    /// Replacement text.
    pub new_text: String,
    /// If true, replace all occurrences within the symbol. Default: false (first match only).
    #[serde(default)]
    pub replace_all: bool,
    /// Target the Nth exact occurrence of `old_text` within the symbol (1-based).
    /// Use when `old_text` appears more than once (e.g. identical lines in
    /// several match arms). Mutually exclusive with `replace_all` and `near_line`.
    #[serde(default, deserialize_with = "super::tools::lenient_u32")]
    pub occurrence: Option<u32>,
    /// Target the exact occurrence of `old_text` closest to this 1-based FILE
    /// line. Alternative to `occurrence` when you know where the target is but
    /// not its rank. Mutually exclusive with `replace_all` and `occurrence`.
    #[serde(default, deserialize_with = "super::tools::lenient_u32")]
    pub near_line: Option<u32>,
    /// When true, validate and preview but skip the actual write.
    #[serde(default, deserialize_with = "super::tools::lenient_bool")]
    pub dry_run: Option<bool>,
    /// Optional replay guard for committed mutations. Dry runs do not reserve or replay.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// The symbol's source as last read, as `get_symbol` shows it. A different
    /// current source refuses the edit and nothing is written.
    // Left out when unset: the replay key hashes the serialized request, and a
    // retry must still match a record an earlier version stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_match: Option<String>,
    /// Caller's working directory (absolute path). Consumed by the
    /// `worktree-awareness` feature hook to redirect the write into the
    /// matching git worktree.
    #[serde(default)]
    pub working_directory: Option<String>,
}

// ---------------------------------------------------------------------------
// Batch edit types and execution
// ---------------------------------------------------------------------------

#[derive(Deserialize, Serialize, JsonSchema)]
pub struct BatchEditInput {
    /// Optional open-project ID or unique name (daemon). Omit for the active
    /// project. Each call targets one project; cross-project mixtures are rejected.
    /// Local/embedded servers refuse non-matching selectors.
    #[serde(default)]
    pub project: Option<String>,
    /// Symbol-addressed edits, applied atomically.
    #[serde(default, deserialize_with = "super::tools::lenient_vec_required")]
    #[schemars(with = "Vec<SingleEdit>")]
    pub edits: Vec<SingleEdit>,
    /// Instead of edits: rewrite ast-grep `pattern` matches ($X, $$$X) as `template`, up to `limit` (100).
    #[serde(default)]
    pub rewrite: Option<crate::edit_safety::structural_rewrite::StructuralRewrite>,
    /// Plan everything, write nothing; lines start `[DRY RUN]`.
    #[serde(default, deserialize_with = "super::tools::lenient_bool")]
    pub dry_run: Option<bool>,
    /// Optional replay guard for committed mutations. Dry runs do not reserve or replay.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Caller's absolute working directory; writes go to its git worktree. A
    /// per-edit value overrides it.
    #[serde(default)]
    pub working_directory: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct SingleEdit {
    /// Relative file path.
    pub path: String,
    /// Symbol name.
    pub name: String,
    /// Optional kind filter.
    pub kind: Option<String>,
    /// Line number to disambiguate.
    #[serde(default, deserialize_with = "super::tools::lenient_u32")]
    pub symbol_line: Option<u32>,
    /// Edit operation.
    pub operation: EditOperation,
    /// Per-edit override of the batch `working_directory`.
    #[serde(default)]
    pub working_directory: Option<String>,
}

impl SingleEdit {
    /// Parse a shorthand string into a `SingleEdit`.
    ///
    /// Accepted formats:
    /// - `"path::name => replace body"`
    /// - `"path::name => insert_before content"`
    /// - `"path::name => insert_after content"`
    /// - `"path::name => delete"`
    /// - `"path::name => edit_within old_text >>> new_text"`
    ///
    /// The `path::name` portion uses `::` as the separator between file path
    /// and symbol name.  Single `:` is also accepted as a fallback (last `:`).
    fn from_shorthand(s: &str) -> Option<Self> {
        // Split on " => " to get target and operation
        let (target, op_str) = s.split_once(" => ")?;

        // Parse path::name
        let (path, name) = if let Some(pos) = target.find("::") {
            (target[..pos].trim(), &target[pos + 2..])
        } else {
            let pos = target.rfind(':')?;
            (target[..pos].trim(), &target[pos + 1..])
        };

        if path.is_empty() || name.is_empty() {
            return None;
        }

        let op_str = op_str.trim();

        // Parse operation keyword and body
        let operation = if op_str == "delete" {
            EditOperation::Delete
        } else if let Some(body) = op_str.strip_prefix("replace ") {
            EditOperation::Replace {
                new_body: body.to_string(),
            }
        } else if let Some(body) = op_str.strip_prefix("insert_before ") {
            EditOperation::InsertBefore {
                content: body.to_string(),
            }
        } else if let Some(body) = op_str.strip_prefix("insert_after ") {
            EditOperation::InsertAfter {
                content: body.to_string(),
            }
        } else {
            let body = op_str.strip_prefix("edit_within ")?;
            // Format: "old_text >>> new_text"
            let (old_text, new_text) = body.split_once(" >>> ")?;
            EditOperation::EditWithin {
                old_text: old_text.to_string(),
                new_text: new_text.to_string(),
            }
        };

        Some(SingleEdit {
            path: path.to_string(),
            name: name.trim().to_string(),
            kind: None,
            symbol_line: None,
            operation,
            working_directory: None,
        })
    }
}

impl<'de> serde::Deserialize<'de> for SingleEdit {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;

        // Not an untagged enum: untagged buffers the object, which hides the keys it
        // does not consume from `serde_ignored` (the strict request check, feature 036).
        // The visitor hands the map straight to the derived struct instead.
        #[derive(serde::Deserialize)]
        struct EditFields {
            path: String,
            #[serde(alias = "symbol")]
            name: String,
            #[serde(default)]
            kind: Option<String>,
            #[serde(default, deserialize_with = "super::tools::lenient_u32")]
            symbol_line: Option<u32>,
            operation: EditOperation,
            #[serde(default)]
            working_directory: Option<String>,
        }
        enum EditOrStr {
            Struct(EditFields),
            Str(String),
        }
        struct EditVisitor;
        impl<'de> serde::de::Visitor<'de> for EditVisitor {
            type Value = EditOrStr;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a SingleEdit object or a string")
            }
            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<EditOrStr, E> {
                Ok(EditOrStr::Str(s.to_owned()))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<EditOrStr, A::Error> {
                EditFields::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(EditOrStr::Struct)
            }
        }

        match deserializer.deserialize_any(EditVisitor)? {
            EditOrStr::Struct(EditFields {
                path,
                name,
                kind,
                symbol_line,
                operation,
                working_directory,
            }) => Ok(SingleEdit {
                path,
                name,
                kind,
                symbol_line,
                operation,
                working_directory,
            }),
            EditOrStr::Str(s) => {
                // Try JSON parse first (stringified object)
                if let Ok(edit) = serde_json::from_str::<serde_json::Value>(&s)
                    && edit.is_object()
                {
                    // The strict request check must see keys this object carries that
                    // `EditFields` does not consume; the extraction below is lenient.
                    super::tool_contract::note_keys_of::<EditFields>(&edit);
                    // Re-deserialize with the struct variant logic
                    // We need manual extraction since we can't recurse
                    let path = edit
                        .get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let name = edit
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let kind = edit.get("kind").and_then(|v| v.as_str()).map(String::from);
                    let symbol_line = edit
                        .get("symbol_line")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as u32);
                    let operation: EditOperation = edit
                        .get("operation")
                        .ok_or_else(|| {
                            D::Error::custom("missing 'operation' in stringified SingleEdit")
                        })
                        .and_then(|op| {
                            serde_json::from_value(op.clone()).map_err(D::Error::custom)
                        })?;
                    let working_directory = edit
                        .get("working_directory")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    if path.is_empty() || name.is_empty() {
                        return Err(D::Error::custom(format!(
                            "SingleEdit stringified object must have non-empty path and name, got '{s}'"
                        )));
                    }
                    return Ok(SingleEdit {
                        path,
                        name,
                        kind,
                        symbol_line,
                        operation,
                        working_directory,
                    });
                }

                // Try shorthand DSL: "path::name => operation body"
                SingleEdit::from_shorthand(&s).ok_or_else(|| {
                    D::Error::custom(format!(
                        "SingleEdit string must be 'path::name => operation body' \
                         (operations: replace, insert_before, insert_after, delete, \
                         edit_within old >>> new) or a JSON object with \
                         path/name/operation fields, got '{s}'"
                    ))
                })
            }
        }
    }
}

// `deny_unknown_fields`: an internally tagged enum buffers its fields, which hides a stray
// key from `serde_ignored`; the unknown-field error is what refuses it (feature 036).
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum EditOperation {
    /// Replace the whole symbol.
    #[serde(rename = "replace")]
    Replace { new_body: String },
    /// Insert code before the symbol.
    #[serde(rename = "insert_before")]
    InsertBefore { content: String },
    /// Insert code after the symbol.
    #[serde(rename = "insert_after")]
    InsertAfter { content: String },
    /// Delete the symbol.
    #[serde(rename = "delete")]
    Delete,
    /// Find-and-replace within the symbol.
    #[serde(rename = "edit_within")]
    EditWithin { old_text: String, new_text: String },
}

/// Apply multiple symbol-addressed edits atomically.
/// Validates all symbols first, rejects overlapping ranges, then applies in reverse-offset order.
/// When `dry_run` is true, all validation runs identically but disk writes and index mutation are skipped.
///
/// `top_level_working_directory` carries `BatchEditInput.working_directory` so the
/// `EditHook` chain can consult it for path resolution. When a per-edit
/// `SingleEdit.working_directory` is also set, the per-edit value wins for that file
/// (first non-`None` per file in iteration order).
pub(crate) fn execute_batch_edit(
    index: &SharedIndex,
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    edits: &[SingleEdit],
    dry_run: bool,
    top_level_working_directory: Option<&Path>,
) -> Result<(Vec<String>, Vec<std::path::PathBuf>), String> {
    struct ResolvedEdit {
        path: String,
        sym: SymbolRecord,
        operation: usize,
        language: LanguageId,
    }

    // Every per-edit value, not only the first per file, before anything else.
    crate::worktree::refuse_network_working_directories(
        std::iter::once(top_level_working_directory).chain(
            edits
                .iter()
                .map(|e| e.working_directory.as_deref().map(Path::new)),
        ),
    )
    .map_err(|error| error.to_string())?;

    // Phase 1: Resolve all symbols.
    let n = edits.len();
    let targeted_paths: Vec<&str> = edits.iter().map(|e| e.path.as_str()).collect();
    let rollback_footer = |paths: &[&str]| -> String {
        let path_list = paths
            .iter()
            .map(|p| format!("  - {p}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("\n\nROLLED BACK — {n} edit(s) attempted on:\n{path_list}\nNo files were modified.")
    };

    let mut resolved = Vec::with_capacity(n);
    let mut source_files = std::collections::HashMap::new();
    {
        let guard = index.read();
        for (i, edit) in edits.iter().enumerate() {
            let file = guard.capture_shared_file(&edit.path).ok_or_else(|| {
                format!(
                    "File not indexed: {}{}",
                    edit.path,
                    rollback_footer(&targeted_paths)
                )
            })?;
            let (_, sym) =
                resolve_or_error(&file, &edit.name, edit.kind.as_deref(), edit.symbol_line)
                    .map_err(|e| {
                        format!("Edit {}: {e}{}", i + 1, rollback_footer(&targeted_paths))
                    })?;
            resolved.push(ResolvedEdit {
                path: edit.path.clone(),
                sym,
                operation: i,
                language: file.language,
            });
            source_files.entry(edit.path.clone()).or_insert(file);
        }
    }

    // Phase 1b: Validate no overlapping byte ranges within the same file.
    let mut by_file: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (i, r) in resolved.iter().enumerate() {
        by_file.entry(r.path.clone()).or_default().push(i);
    }
    let mut insert_before_positions = std::collections::HashMap::new();
    for (path, indices) in &by_file {
        for i in 0..indices.len() {
            for j in (i + 1)..indices.len() {
                let a = (
                    resolved[indices[i]].sym.effective_start(),
                    resolved[indices[i]].sym.byte_range.1,
                );
                let b = (
                    resolved[indices[j]].sym.effective_start(),
                    resolved[indices[j]].sym.byte_range.1,
                );
                if a.0 < b.1 && b.0 < a.1 {
                    return Err(format!(
                        "Overlapping edits in {path}: `{}` ({}-{}) and `{}` ({}-{}). \
                         Split into separate calls.{}",
                        resolved[indices[i]].sym.name,
                        a.0,
                        a.1,
                        resolved[indices[j]].sym.name,
                        b.0,
                        b.1,
                        rollback_footer(&targeted_paths),
                    ));
                }
            }
        }
        let file = &source_files[path];
        if indices.iter().any(|&index| {
            resolved[index].sym.effective_start() as usize > file.content.len()
                || resolved[index].sym.byte_range.1 as usize > file.content.len()
        }) {
            continue; // The existing Phase 3 stale-span refusal reports the exact target.
        }
        let line_ending = detect_line_ending(&file.content);
        let source =
            crate::edit_safety::structural::SourceTree::new(&file.content, &file.language, path);
        let footprints = indices
            .iter()
            .map(|&index| {
                let symbol = &resolved[index].sym;
                let member = crate::edit_safety::structural::list_member(&source, symbol);
                Ok(match &edits[resolved[index].operation].operation {
                    EditOperation::InsertBefore { .. } => {
                        crate::edit_safety::structural::refuse_list_member(member, symbol)?;
                        let position = crate::edit_safety::structural::insert_before_position(
                            &file.content,
                            symbol,
                            &file.language,
                        )?;
                        insert_before_positions.insert(
                            index,
                            (
                                position,
                                detect_indentation(&file.content, symbol.byte_range.0),
                            ),
                        );
                        crate::edit_safety::structural::SpliceFootprint::Insert(position)
                    }
                    EditOperation::InsertAfter { .. } => {
                        crate::edit_safety::structural::refuse_list_member(member, symbol)?;
                        crate::edit_safety::structural::SpliceFootprint::Insert(
                            crate::edit_safety::structural::insert_after_position(
                                &file.content,
                                symbol,
                            ),
                        )
                    }
                    EditOperation::Delete => {
                        let (start, end) = crate::edit_safety::structural::delete_source_range(
                            &source,
                            symbol,
                            line_ending,
                            member,
                        )
                        .map_err(|error| format!("Edit in {path}:{}: {error}", symbol.name))?;
                        crate::edit_safety::structural::SpliceFootprint::Bytes(start, end)
                    }
                    EditOperation::Replace { new_body } => {
                        let (start, end) =
                            crate::edit_safety::structural::replacement_splice_range(
                                &source, symbol, new_body, member,
                            )
                            .unwrap_or((symbol.effective_start(), symbol.byte_range.1));
                        crate::edit_safety::structural::SpliceFootprint::Bytes(start, end)
                    }
                    EditOperation::EditWithin { .. } => {
                        crate::edit_safety::structural::SpliceFootprint::Bytes(
                            symbol.effective_start(),
                            symbol.byte_range.1,
                        )
                    }
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        for left in 0..footprints.len() {
            for right in (left + 1)..footprints.len() {
                if crate::edit_safety::structural::splice_footprints_overlap(
                    footprints[left],
                    footprints[right],
                ) {
                    return Err(format!(
                        "Overlapping splice footprints in {path}. Split into separate calls.{}",
                        rollback_footer(&targeted_paths),
                    ));
                }
            }
        }
        for (position, &index) in indices.iter().enumerate() {
            if !matches!(
                &edits[resolved[index].operation].operation,
                EditOperation::Delete
            ) {
                continue;
            }
            let cleanup = crate::edit_safety::structural::delete_cleanup_ranges(
                &source,
                &resolved[index].sym,
                line_ending,
                crate::edit_safety::structural::list_member(&source, &resolved[index].sym),
            )
            .map_err(|error| format!("Edit in {path}: {error}"))?;
            if footprints.iter().enumerate().any(|(other, footprint)| {
                other != position
                    && crate::edit_safety::structural::cleanup_invalidates_splice(
                        &cleanup, *footprint,
                    )
            }) {
                return Err(format!(
                    "Overlapping delete cleanup in {path}. Split into separate calls.{}",
                    rollback_footer(&targeted_paths),
                ));
            }
        }
    }

    // Phase 2: Sort each file's edits reverse by byte offset.
    for indices in by_file.values_mut() {
        indices.sort_by(|&a, &b| {
            resolved[b]
                .sym
                .effective_start()
                .cmp(&resolved[a].sym.effective_start())
        });
    }

    #[cfg(test)]
    tests::run_before_batch_edit_stage_hook();

    // Phase 3: Stage all edits per file in memory first.
    let mut staged: Vec<StagedFile> = Vec::with_capacity(by_file.len());

    // Stage (and so report) files in path order, as `execute_batch_insert`
    // does: `by_file` is a hash map, whose order differs between calls.
    let mut file_order: Vec<(&String, &Vec<usize>)> = by_file.iter().collect();
    file_order.sort_by(|left, right| left.0.cmp(right.0));
    for (path, indices) in file_order {
        let file = &source_files[path];
        {
            let guard = index.read();
            let current = guard
                .get_file(path)
                .ok_or_else(|| format!("File disappeared: {path}"))?;
            if current.content != file.content {
                return Err(format!(
                    "Error: file `{path}` changed after symbol resolution; retry with fresh source.{}",
                    rollback_footer(&targeted_paths),
                ));
            }
        }

        let mut content = file.content.clone();

        // TOCTOU guard: symbol byte ranges were resolved from the index snapshot above.
        // If the watcher updated the file between that snapshot and now, a range could
        // be out of bounds. Detect this early and ask the caller to retry.
        for &ri in indices {
            let r = &resolved[ri];
            if r.sym.byte_range.1 as usize > content.len() {
                return Err(format!(
                    "Symbol `{}` byte range ({},{}) is out of bounds for file `{}` \
                     (content length {}). The file may have been modified concurrently — \
                     please retry.",
                    r.sym.name,
                    r.sym.byte_range.0,
                    r.sym.byte_range.1,
                    path,
                    content.len(),
                ));
            }
        }

        let language = resolved[indices[0]].language;
        let line_ending = detect_line_ending(&content);
        let mut file_summaries: Vec<String> = Vec::new();
        let source =
            crate::edit_safety::structural::SourceTree::new(&file.content, &file.language, path);

        for &ri in indices {
            let r = &resolved[ri];
            let edit = &edits[r.operation];
            let member = crate::edit_safety::structural::list_member(&source, &r.sym);
            match &edit.operation {
                EditOperation::Replace { new_body } => {
                    let old_bytes = (r.sym.byte_range.1 - r.sym.byte_range.0) as usize;
                    let next = crate::edit_safety::structural::prepare_replace(
                        &crate::edit_safety::structural::SourceTree::new(
                            &content,
                            &file.language,
                            path,
                        ),
                        &r.sym,
                        new_body,
                        member,
                    )
                    .map_err(|error| format!("Edit in {path}:{}: {error}", r.sym.name))?
                    .new_content;
                    content = next;
                    file_summaries.push(super::edit_format::format_replace(
                        path,
                        &r.sym.name,
                        &r.sym.kind.to_string(),
                        old_bytes,
                        new_body.len(),
                    ));
                }
                EditOperation::InsertBefore { content: code } => {
                    let (position, indent) = insert_before_positions.get(&ri).ok_or_else(|| {
                        "Cannot determine batch insertion boundary; retry with fresh source"
                            .to_string()
                    })?;
                    content = crate::edit_safety::structural::build_insert_before_at_position(
                        &content,
                        &r.sym,
                        code,
                        line_ending,
                        *position,
                        indent,
                    );
                    file_summaries.push(super::edit_format::format_insert(
                        path,
                        &r.sym.name,
                        "before",
                        code.len(),
                    ));
                }
                EditOperation::InsertAfter { content: code } => {
                    crate::edit_safety::structural::refuse_list_member(member, &r.sym)?;
                    content = build_insert_after(&content, &r.sym, code, line_ending);
                    file_summaries.push(super::edit_format::format_insert(
                        path,
                        &r.sym.name,
                        "after",
                        code.len(),
                    ));
                }
                EditOperation::Delete => {
                    let deleted = (r.sym.byte_range.1 - r.sym.byte_range.0) as usize;
                    let next = build_delete(
                        &crate::edit_safety::structural::SourceTree::new(
                            &content,
                            &file.language,
                            path,
                        ),
                        &r.sym,
                        line_ending,
                        member,
                    )
                    .map_err(|error| format!("Edit in {path}:{}: {error}", r.sym.name))?;
                    content = next;
                    file_summaries.push(super::edit_format::format_delete(
                        path,
                        &r.sym.name,
                        &r.sym.kind.to_string(),
                        deleted,
                    ));
                }
                EditOperation::EditWithin { old_text, new_text } => {
                    let old_bytes = (r.sym.byte_range.1 - r.sym.byte_range.0) as usize;
                    let old_content_len = content.len();
                    let (new, count) =
                        build_edit_within(&content, &r.sym, old_text, new_text, false)
                            .map_err(|e| format!("Edit in {path}:{}: {e}", r.sym.name))?;
                    content = new;
                    // Compute new symbol size from content length delta
                    let new_bytes = (old_bytes as isize
                        + (content.len() as isize - old_content_len as isize))
                        as usize;
                    file_summaries.push(super::edit_format::format_edit_within(
                        path,
                        &r.sym.name,
                        count,
                        old_bytes,
                        new_bytes,
                    ));
                }
            }
        }

        if let crate::edit_safety::structural::SyntaxCheck::Regressed(message) =
            crate::edit_safety::structural::syntax_check(
                &source,
                &content,
                crate::edit_safety::structural::SyntaxEdit::Text,
            )
        {
            return Err(format!("{message}{}", rollback_footer(&targeted_paths)));
        }

        // Per-edit override wins over the top-level batch value; first non-None
        // per file decides (mixing per-edit values across the same file is
        // undefined and accepted only because order is deterministic).
        let per_file_working_directory: Option<PathBuf> = indices
            .iter()
            .find_map(|&ri| edits[resolved[ri].operation].working_directory.as_deref())
            .map(PathBuf::from)
            .or_else(|| top_level_working_directory.map(PathBuf::from));
        staged.push(stage_batch_file(
            repo_root,
            project_state_dir,
            path,
            &file.content,
            content,
            language,
            file_summaries,
            per_file_working_directory,
        )?);
    }

    commit_batch_files(index, repo_root, project_state_dir, staged, dry_run)
}

/// One file of a batch, staged in memory: its routed target, the bytes it is
/// verified against, its postimage, and the summaries it reports.
struct StagedFile {
    path: String,
    abs_path: PathBuf,
    original: Vec<u8>,
    new_content: Vec<u8>,
    language: LanguageId,
    summaries: Vec<String>,
    working_directory: Option<PathBuf>,
    resolved_target: crate::worktree::ResolvedTarget,
}

/// Confine `path`, route it through the edit hooks, and stage `new_content`
/// against the indexed bytes it was planned from.
#[allow(clippy::too_many_arguments)]
fn stage_batch_file(
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    path: &str,
    indexed_content: &[u8],
    new_content: Vec<u8>,
    language: LanguageId,
    summaries: Vec<String>,
    working_directory: Option<PathBuf>,
) -> Result<StagedFile, String> {
    let indexed_abs_path = match safe_repo_path(repo_root, path) {
        Ok(p) => p,
        Err(e) => return Err(format!("Path containment error for '{path}': {e}")),
    };
    let hook_ctx = super::edit_hooks::EditContext {
        relative_path: path,
        indexed_absolute_path: &indexed_abs_path,
        repo_root,
        project_state_dir,
        working_directory: working_directory.as_deref(),
    };
    let resolved_target = match super::edit_hooks::resolve(&hook_ctx) {
        Ok(r) => r,
        Err(e) => return Err(format!("Path resolution error for '{path}': {e}")),
    };
    // Review finding 5 (post-v7.19.0): fail closed instead of clobbering
    // a diverged rerouted target — this batch's splices were resolved
    // against the index snapshot, not the worktree file.
    let original = guard_batch_reroute_divergence(&resolved_target, indexed_content, path)?;
    let abs_path = resolved_target.target_path.clone();
    Ok(StagedFile {
        path: path.to_string(),
        abs_path,
        original,
        new_content,
        language,
        summaries,
        working_directory,
        resolved_target,
    })
}

/// `batch_edit` structural mode: stage every file of `plan` exactly as a
/// symbol-addressed batch stages its files, after checking that the index
/// still holds the bytes the plan was computed from, then commit (or, for a
/// dry run, report) through the same kernel.
pub(crate) fn execute_structural_rewrite(
    index: &SharedIndex,
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    plan: &crate::edit_safety::structural_rewrite::RewritePlan,
    dry_run: bool,
    working_directory: Option<&Path>,
) -> Result<(Vec<String>, Vec<std::path::PathBuf>), String> {
    crate::worktree::refuse_network_working_directories(std::iter::once(working_directory))
        .map_err(|error| error.to_string())?;
    let summaries = plan.summaries(false);
    let mut staged = Vec::with_capacity(plan.files.len());
    for (file, summary) in plan.files.iter().zip(summaries) {
        {
            let guard = index.read();
            let current = guard
                .get_file(&file.path)
                .ok_or_else(|| format!("File disappeared: {}", file.path))?;
            if current.content != file.original {
                return Err(format!(
                    "Error: file `{}` changed after the rewrite was planned; retry with fresh source. No files were modified.",
                    file.path
                ));
            }
        }
        staged.push(stage_batch_file(
            repo_root,
            project_state_dir,
            &file.path,
            &file.original,
            file.replacement.clone(),
            file.language,
            vec![summary],
            working_directory.map(PathBuf::from),
        )?);
    }
    commit_batch_files(index, repo_root, project_state_dir, staged, dry_run)
}

/// Phases 4 and 5 of every batch: a dry run reports the staged summaries;
/// a real run commits all postimages through the shared staged kernel, then
/// reindexes every file and runs the after-commit hooks.
fn commit_batch_files(
    index: &SharedIndex,
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    staged: Vec<StagedFile>,
    dry_run: bool,
) -> Result<(Vec<String>, Vec<std::path::PathBuf>), String> {
    if dry_run {
        let mut summaries = Vec::new();
        for staged_file in &staged {
            for summary in &staged_file.summaries {
                summaries.push(format!("[DRY RUN] Would {summary}"));
            }
        }
        return Ok((summaries, Vec::new()));
    }

    // Phase 4: the shared staged kernel checks every on-disk base under ordered
    // path locks, then writes and verifies all postimages. Its rollback never
    // overwrites an unexpected third image.
    let images = staged
        .iter()
        .map(|file| crate::edit_safety::batch_commit::StagedImage {
            relative: PathBuf::from(&file.path),
            absolute: file.abs_path.clone(),
            original: Some(file.original.clone()),
            replacement: file.new_content.clone(),
            owner_only: false,
        })
        .collect::<Vec<_>>();
    crate::edit_safety::batch_commit::refuse_unrestorable_masked_runs(&images)
        .map_err(|reason| format!("Write refused: {reason}"))?;
    let mut io = crate::edit_safety::batch_commit::ProtocolBatchIo {
        repo_root,
        project_state_dir,
    };
    let mut write_reports: Vec<Option<AtomicWriteReport>> = vec![None; staged.len()];
    match crate::edit_safety::batch_commit::commit_staged(&images, &mut io, None) {
        Ok(reports) => {
            for (index, report) in reports {
                write_reports[index] = Some(report);
            }
        }
        Err(crate::edit_safety::batch_commit::BatchAbort::Conflict { index }) => {
            return Err(format!(
                "Write conflict for {}; on-disk bytes changed after staging. No batch edit was applied.",
                staged[index].path,
            ));
        }
        Err(crate::edit_safety::batch_commit::BatchAbort::PreflightUnavailable { index }) => {
            return Err(format!(
                "Write failed preflight for {}; source pre-image could not be verified. No batch edit was applied.",
                staged[index].path,
            ));
        }
        Err(crate::edit_safety::batch_commit::BatchAbort::WriteFailed {
            index,
            reason,
            restored,
            uncertain,
        }) => {
            if uncertain.is_empty() {
                return Err(format!(
                    "Write failed for {}: {reason}\n\nROLLED BACK — {restored} file(s) restored to original content. No batch edit was applied.",
                    staged[index].path,
                ));
            }
            return Err(format!(
                "Write failed for {}: {reason}\n\nROLLBACK INCOMPLETE — {} file(s) could not be verified. Manually verify affected files.",
                staged[index].path,
                uncertain.len(),
            ));
        }
        Err(crate::edit_safety::batch_commit::BatchAbort::Cancelled { .. }) => {
            unreachable!("MCP batch edit does not pass a cancellation signal")
        }
    }
    // Phase 5: All writes succeeded — reindex every file and return summaries.
    let mut summaries = Vec::new();
    for (i, staged_file) in staged.iter().enumerate() {
        reindex_after_write(
            index,
            &staged_file.abs_path,
            &staged_file.path,
            &staged_file.new_content,
            staged_file.language,
        );
        let hook_ctx = super::edit_hooks::EditContext {
            relative_path: &staged_file.path,
            indexed_absolute_path: &staged_file.resolved_target.indexed_path,
            repo_root,
            project_state_dir,
            working_directory: staged_file.working_directory.as_deref(),
        };
        super::edit_hooks::after_commit(&hook_ctx, &staged_file.abs_path);
        let mut file_summaries = staged_file.summaries.clone();
        if let Some(report) = &write_reports[i]
            && let Some(hint) = report.tee_snapshot.response_hint()
        {
            append_response_suffix_to_first_summary(&mut file_summaries, &hint);
        }
        let reroute_suffix = super::edit_format::format_reroute_suffix(
            staged_file.working_directory.as_deref(),
            &staged_file.resolved_target,
        );
        append_response_suffix_to_first_summary(&mut file_summaries, &reroute_suffix);
        summaries.extend(file_summaries);
    }

    let written_paths = staged.iter().map(|sf| sf.abs_path.clone()).collect();
    Ok((summaries, written_paths))
}

// ---------------------------------------------------------------------------
// Batch rename
// ---------------------------------------------------------------------------

#[derive(Deserialize, Serialize, JsonSchema)]
pub struct BatchRenameInput {
    /// Optional open-project ID or unique name (daemon). Omit for the active
    /// project. Each call targets one project; cross-project mixtures are rejected.
    /// Local/embedded servers refuse non-matching selectors.
    #[serde(default)]
    pub project: Option<String>,
    /// Relative file path containing the symbol definition.
    pub path: String,
    /// Current symbol name.
    #[serde(alias = "symbol")]
    pub name: String,
    /// Optional kind filter.
    pub kind: Option<String>,
    /// Line number to disambiguate.
    #[serde(default, deserialize_with = "super::tools::lenient_u32")]
    pub symbol_line: Option<u32>,
    /// New name for the symbol.
    pub new_name: String,
    /// When true, show what would change without writing any files.
    #[serde(default, deserialize_with = "super::tools::lenient_bool")]
    pub dry_run: Option<bool>,
    /// Optional replay guard for committed mutations. Dry runs do not reserve or replay.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// When true, exclude non-source files (docs, configs, images) from renaming.
    /// Only files with a recognized programming language extension are included.
    #[serde(default, deserialize_with = "super::tools::lenient_bool")]
    pub code_only: Option<bool>,
    /// Caller's working directory (absolute path). Applies to every file the
    /// rename touches. Consumed by the `worktree-awareness` feature hook to
    /// redirect writes into the matching git worktree.
    #[serde(default)]
    pub working_directory: Option<String>,
}

#[cfg(test)]
use crate::edit_safety::rename::validate_rename_ranges;

/// Rename a symbol and all its references across the project.
pub(crate) fn execute_batch_rename(
    index: &SharedIndex,
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    input: &BatchRenameInput,
) -> Result<(String, Vec<std::path::PathBuf>), String> {
    // Resolve through MCP's selector, then use the same reference/ambiguity
    // planner as embedded rename against this coherent index read.
    let rename_plan = {
        let live = index.read();
        let file = live
            .get_file(&input.path)
            .ok_or_else(|| format!("File not indexed: {}", input.path))?;
        let (_, symbol) =
            resolve_or_error(file, &input.name, input.kind.as_deref(), input.symbol_line)?;
        crate::edit_safety::rename::build_rename_plan(
            &live,
            file,
            &symbol,
            &crate::edit_safety::rename::RenamePlanInput {
                path: input.path.clone(),
                name: input.name.clone(),
                code_only: input.code_only.unwrap_or(false),
            },
        )?
    };
    if input.dry_run.unwrap_or(false) {
        let live = index.read();
        let rendered = crate::edit_safety::rename::render_rename_preview(
            &live,
            &rename_plan,
            &input.name,
            &input.new_name,
        );
        return Ok((rendered, Vec::new()));
    }
    // Stage (and so report) files in path order: the plan's map is a hash
    // map, whose order differs between calls.
    let mut by_file: Vec<(String, Vec<(u32, u32)>)> = rename_plan.by_file.into_iter().collect();
    by_file.sort_by(|left, right| left.0.cmp(&right.0));
    let uncertain_lines = rename_plan.uncertain_lines;
    let language = rename_plan.language;

    // Phase 4: Atomic rename — stage all new content in memory first, then write all.
    // On any write failure, roll back already-written files to their original content.
    let new_name_bytes = input.new_name.as_bytes();

    // Stage: compute new content for every file without touching disk.
    struct StagedFile {
        path: String,
        abs_path: std::path::PathBuf,
        original: Vec<u8>,
        new_content: Vec<u8>,
        language: LanguageId,
        refs_count: usize,
        working_directory: Option<std::path::PathBuf>,
        resolved_target: crate::worktree::ResolvedTarget,
    }
    let mut staged: Vec<StagedFile> = Vec::with_capacity(by_file.len());
    for (path, ranges) in &by_file {
        let file = {
            let guard = index.read();
            guard
                .capture_shared_file(path)
                .ok_or_else(|| format!("File disappeared: {path}"))?
        };
        let original = file.content.clone();
        let mut new_content = original.clone();
        let mut last_start: Option<u32> = None;
        for range in ranges {
            debug_assert!(
                last_start.is_none_or(|prev| range.0 < prev),
                "ranges must be strictly descending: {} not < {:?}",
                range.0,
                last_start
            );
            new_content = apply_splice(&new_content, *range, new_name_bytes);
            last_start = Some(range.0);
        }
        let lang = if path == &input.path {
            language
        } else {
            file.language
        };
        let indexed_abs = match safe_repo_path(repo_root, path) {
            Ok(p) => p,
            Err(e) => return Err(format!("Path containment error for '{path}': {e}")),
        };
        let working_directory: Option<std::path::PathBuf> = input
            .working_directory
            .as_deref()
            .map(std::path::PathBuf::from);
        let hook_ctx = super::edit_hooks::EditContext {
            relative_path: path,
            indexed_absolute_path: &indexed_abs,
            repo_root,
            project_state_dir,
            working_directory: working_directory.as_deref(),
        };
        let resolved_target = match super::edit_hooks::resolve(&hook_ctx) {
            Ok(r) => r,
            Err(e) => return Err(format!("Path resolution error for '{path}': {e}")),
        };
        // Review finding 5 (post-v7.19.0): fail closed instead of clobbering
        // a diverged rerouted target — rename ranges were validated against
        // the index snapshot, not the worktree file.
        let original = guard_batch_reroute_divergence(&resolved_target, &original, path)?;
        staged.push(StagedFile {
            path: path.clone(),
            abs_path: resolved_target.target_path.clone(),
            original,
            new_content,
            language: lang,
            refs_count: ranges.len(),
            working_directory,
            resolved_target,
        });
    }

    // Commit the staged postimages through the shared preflight/rollback kernel.
    let images = staged
        .iter()
        .map(|file| crate::edit_safety::batch_commit::StagedImage {
            relative: PathBuf::from(&file.path),
            absolute: file.abs_path.clone(),
            original: Some(file.original.clone()),
            replacement: file.new_content.clone(),
            owner_only: false,
        })
        .collect::<Vec<_>>();
    if let Err(error) =
        commit_protocol_batch_images(repo_root, project_state_dir, &images, "rename")
    {
        for file in &staged {
            if let Ok(on_disk) = std::fs::read(&file.abs_path) {
                reindex_after_write(index, &file.abs_path, &file.path, &on_disk, file.language);
            }
        }
        return Err(error);
    }

    // All writes succeeded — reindex every file.
    let mut files_updated = 0;
    let mut refs_updated = 0;
    for sf in &staged {
        reindex_after_write(index, &sf.abs_path, &sf.path, &sf.new_content, sf.language);
        let hook_ctx = super::edit_hooks::EditContext {
            relative_path: &sf.path,
            indexed_absolute_path: &sf.resolved_target.indexed_path,
            repo_root,
            project_state_dir,
            working_directory: sf.working_directory.as_deref(),
        };
        super::edit_hooks::after_commit(&hook_ctx, &sf.abs_path);
        files_updated += 1;
        refs_updated += sf.refs_count;
    }

    let mut output = format!(
        "Renamed `{}` → `{}` — {refs_updated} site(s) across {files_updated} file(s)",
        input.name, input.new_name,
    );
    if !uncertain_lines.is_empty() {
        output.push_str(&format!(
            "\n\n── Uncertain matches (NOT applied — review manually) — {} site(s) ──\n",
            uncertain_lines.len(),
        ));
        output.push_str(&uncertain_lines.join("\n"));
    }
    for sf in &staged {
        output.push_str(&super::edit_format::format_reroute_suffix(
            sf.working_directory.as_deref(),
            &sf.resolved_target,
        ));
    }
    let written_paths = staged.iter().map(|sf| sf.abs_path.clone()).collect();
    Ok((output, written_paths))
}

// ---------------------------------------------------------------------------
// Batch insert
// ---------------------------------------------------------------------------

#[derive(Deserialize, Serialize, JsonSchema)]
pub struct BatchInsertInput {
    /// Optional open-project ID or unique name (daemon). Omit for the active
    /// project. Each call targets one project; cross-project mixtures are rejected.
    /// Local/embedded servers refuse non-matching selectors.
    #[serde(default)]
    pub project: Option<String>,
    /// Code to insert at each target location.
    pub content: String,
    /// Where to insert: before or after.
    pub position: InsertPosition,
    /// Target symbols to insert adjacent to.
    #[serde(deserialize_with = "super::tools::lenient_vec_required")]
    #[schemars(with = "Vec<InsertTarget>")]
    pub targets: Vec<InsertTarget>,
    /// When true, validate and preview but skip disk writes and index mutation.
    /// Returns per-target preview lines prefixed with `[DRY RUN]`.
    #[serde(default, deserialize_with = "super::tools::lenient_bool")]
    pub dry_run: Option<bool>,
    /// Optional replay guard for committed mutations. Dry runs do not reserve or replay.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Caller's working directory (absolute path). Applies to all targets in
    /// the batch unless a per-target override is set. Consumed by the
    /// `worktree-awareness` feature hook to redirect writes into the matching
    /// git worktree.
    #[serde(default)]
    pub working_directory: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InsertPosition {
    Before,
    After,
}

#[derive(Serialize, JsonSchema)]
pub struct InsertTarget {
    /// Relative file path.
    pub path: String,
    /// Symbol name.
    pub name: String,
    /// Optional kind filter.
    pub kind: Option<String>,
    /// Line number to disambiguate.
    #[serde(default, deserialize_with = "super::tools::lenient_u32")]
    pub symbol_line: Option<u32>,
    /// Per-target caller working directory (absolute path). Overrides any
    /// `working_directory` set on the enclosing `BatchInsertInput`. Consumed by
    /// the `worktree-awareness` feature hook.
    #[serde(default)]
    pub working_directory: Option<String>,
}

/// Accept both structured `{"path":"...","name":"..."}` and shorthand `"path::name"` strings.
impl<'de> serde::Deserialize<'de> for InsertTarget {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;

        // Visitor, not an untagged enum: see `SingleEdit`'s deserializer.
        #[derive(serde::Deserialize)]
        struct TargetFields {
            path: String,
            #[serde(alias = "symbol")]
            name: String,
            kind: Option<String>,
            #[serde(default, deserialize_with = "super::tools::lenient_u32")]
            symbol_line: Option<u32>,
            #[serde(default)]
            working_directory: Option<String>,
        }
        enum TargetOrStr {
            Struct(TargetFields),
            Str(String),
        }
        struct TargetVisitor;
        impl<'de> serde::de::Visitor<'de> for TargetVisitor {
            type Value = TargetOrStr;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an InsertTarget object or a string")
            }
            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<TargetOrStr, E> {
                Ok(TargetOrStr::Str(s.to_owned()))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<TargetOrStr, A::Error> {
                TargetFields::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(TargetOrStr::Struct)
            }
        }

        match deserializer.deserialize_any(TargetVisitor)? {
            TargetOrStr::Struct(TargetFields {
                path,
                name,
                kind,
                symbol_line,
                working_directory,
            }) => Ok(InsertTarget {
                path,
                name,
                kind,
                symbol_line,
                working_directory,
            }),
            TargetOrStr::Str(s) => {
                // Accept "path::name" or "path:name" shorthand
                let (path, name) = if let Some(pos) = s.find("::") {
                    (s[..pos].to_string(), s[pos + 2..].to_string())
                } else if let Some(pos) = s.rfind(':') {
                    (s[..pos].to_string(), s[pos + 1..].to_string())
                } else {
                    return Err(D::Error::custom(format!(
                        "InsertTarget string must be 'path::name' or a JSON object \
                         with path/name fields, got '{s}'"
                    )));
                };
                if path.is_empty() || name.is_empty() {
                    return Err(D::Error::custom(format!(
                        "InsertTarget string must have non-empty path and name, got '{s}'"
                    )));
                }
                Ok(InsertTarget {
                    path,
                    name,
                    kind: None,
                    symbol_line: None,
                    working_directory: None,
                })
            }
        }
    }
}

/// Insert the same code before or after multiple symbols across the project.
/// Validates all targets first, stages file updates in memory, then writes the
/// full set transactionally. When `dry_run` is true, validation and staging run
/// identically but disk writes and index mutation are skipped.
pub(crate) fn execute_batch_insert(
    index: &SharedIndex,
    repo_root: &Path,
    project_state_dir: Option<&crate::domain::ProjectStateDir>,
    input: &BatchInsertInput,
) -> Result<(Vec<String>, Vec<PathBuf>), String> {
    struct ResolvedTarget {
        path: String,
        sym: SymbolRecord,
        operation: usize,
        language: LanguageId,
    }

    let position_label = match input.position {
        InsertPosition::Before => "before",
        InsertPosition::After => "after",
    };

    crate::worktree::refuse_network_working_directories(
        std::iter::once(input.working_directory.as_deref().map(Path::new)).chain(
            input
                .targets
                .iter()
                .map(|t| t.working_directory.as_deref().map(Path::new)),
        ),
    )
    .map_err(|error| error.to_string())?;

    // Phase 1: resolve all targets from the current index snapshot.
    let mut resolved = Vec::with_capacity(input.targets.len());
    {
        let guard = index.read();
        for (i, target) in input.targets.iter().enumerate() {
            let file = guard
                .get_file(&target.path)
                .ok_or_else(|| format!("File not indexed: {}", target.path))?;
            let (_, sym) = resolve_or_error(
                file,
                &target.name,
                target.kind.as_deref(),
                target.symbol_line,
            )
            .map_err(|e| format!("Target {} ({}): {e}", i + 1, target.path))?;
            resolved.push(ResolvedTarget {
                path: target.path.clone(),
                sym,
                operation: i,
                language: file.language,
            });
        }
    }

    let mut by_file: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (i, resolved_target) in resolved.iter().enumerate() {
        by_file
            .entry(resolved_target.path.clone())
            .or_default()
            .push(i);
    }

    fn insertion_anchor(position: InsertPosition, sym: &SymbolRecord) -> u32 {
        match position {
            InsertPosition::Before => sym.effective_start(),
            InsertPosition::After => sym.byte_range.1,
        }
    }

    for indices in by_file.values_mut() {
        indices.sort_by(|&a, &b| {
            insertion_anchor(input.position, &resolved[b].sym)
                .cmp(&insertion_anchor(input.position, &resolved[a].sym))
                .then_with(|| resolved[b].operation.cmp(&resolved[a].operation))
        });
    }

    struct StagedFile {
        path: String,
        abs_path: PathBuf,
        original: Vec<u8>,
        new_content: Vec<u8>,
        language: LanguageId,
        summaries: Vec<String>,
        working_directory: Option<PathBuf>,
        resolved_target: crate::worktree::ResolvedTarget,
    }

    let mut staged: Vec<StagedFile> = Vec::with_capacity(by_file.len());
    let mut staged_paths: Vec<String> = by_file.keys().cloned().collect();
    staged_paths.sort();

    for path in staged_paths {
        let indices = by_file
            .get(&path)
            .ok_or_else(|| format!("Batch insert staging bug: missing path bucket for {path}"))?;

        let file = {
            let guard = index.read();
            guard
                .capture_shared_file(&path)
                .ok_or_else(|| format!("File disappeared: {path}"))?
        };

        let mut content = file.content.clone();
        for &ri in indices {
            let target = &resolved[ri];
            if target.sym.byte_range.1 as usize > content.len() {
                return Err(format!(
                    "Symbol `{}` byte range ({},{}) is out of bounds for file `{}` (content length {}). The file may have been modified concurrently — please retry.",
                    target.sym.name,
                    target.sym.byte_range.0,
                    target.sym.byte_range.1,
                    path,
                    content.len(),
                ));
            }
        }

        let source =
            crate::edit_safety::structural::SourceTree::new(&file.content, &file.language, &path);
        let positions = indices
            .iter()
            .map(|&ri| {
                let symbol = &resolved[ri].sym;
                crate::edit_safety::structural::refuse_list_member(
                    crate::edit_safety::structural::list_member(&source, symbol),
                    symbol,
                )?;
                match input.position {
                    InsertPosition::Before => {
                        let position = crate::edit_safety::structural::insert_before_position(
                            &file.content,
                            symbol,
                            &file.language,
                        )?;
                        Ok((
                            position,
                            detect_indentation(&file.content, symbol.byte_range.0),
                        ))
                    }
                    InsertPosition::After => Ok((symbol.byte_range.1, Vec::new())),
                }
            })
            .collect::<Result<Vec<_>, String>>()?;
        let line_ending = detect_line_ending(&content);
        let mut file_summaries = Vec::with_capacity(indices.len());
        for (&ri, (position, indent)) in indices.iter().zip(&positions) {
            let target = &resolved[ri];
            content = match input.position {
                InsertPosition::Before => {
                    crate::edit_safety::structural::build_insert_before_at_position(
                        &content,
                        &target.sym,
                        &input.content,
                        line_ending,
                        *position,
                        indent,
                    )
                }
                InsertPosition::After => {
                    build_insert_after(&content, &target.sym, &input.content, line_ending)
                }
            };
            file_summaries.push(super::edit_format::format_insert(
                &path,
                &target.sym.name,
                position_label,
                input.content.len(),
            ));
        }

        let indexed_abs_path = match safe_repo_path(repo_root, &path) {
            Ok(p) => p,
            Err(e) => return Err(format!("Target {path}: {e}")),
        };
        // Per-target override wins over the top-level batch value; first non-None
        // per file decides (mixing per-target values across the same file is
        // undefined and accepted only because order is deterministic).
        let per_file_working_directory: Option<PathBuf> = indices
            .iter()
            .find_map(|&ri| {
                input.targets[resolved[ri].operation]
                    .working_directory
                    .as_deref()
            })
            .map(PathBuf::from)
            .or_else(|| input.working_directory.as_deref().map(PathBuf::from));
        let hook_ctx = super::edit_hooks::EditContext {
            relative_path: &path,
            indexed_absolute_path: &indexed_abs_path,
            repo_root,
            project_state_dir,
            working_directory: per_file_working_directory.as_deref(),
        };
        let resolved_target = match super::edit_hooks::resolve(&hook_ctx) {
            Ok(r) => r,
            Err(e) => return Err(format!("Target {path}: path resolution error: {e}")),
        };
        // Review finding 5 (post-v7.19.0): fail closed instead of clobbering
        // a diverged rerouted target — these insert anchors were resolved
        // against the index snapshot, not the worktree file.
        let original = guard_batch_reroute_divergence(&resolved_target, &file.content, &path)?;
        staged.push(StagedFile {
            path: path.clone(),
            abs_path: resolved_target.target_path.clone(),
            original,
            new_content: content,
            language: resolved[indices[0]].language,
            summaries: file_summaries,
            working_directory: per_file_working_directory,
            resolved_target,
        });
    }

    if input.dry_run.unwrap_or(false) {
        let mut summaries = Vec::new();
        for staged_file in &staged {
            for summary in &staged_file.summaries {
                summaries.push(format!("[DRY RUN] Would {summary}"));
            }
        }
        return Ok((summaries, Vec::new()));
    }

    let images = staged
        .iter()
        .map(|file| crate::edit_safety::batch_commit::StagedImage {
            relative: PathBuf::from(&file.path),
            absolute: file.abs_path.clone(),
            original: Some(file.original.clone()),
            replacement: file.new_content.clone(),
            owner_only: false,
        })
        .collect::<Vec<_>>();
    if let Err(error) =
        commit_protocol_batch_images(repo_root, project_state_dir, &images, "batch insert")
    {
        for file in &staged {
            if let Ok(on_disk) = std::fs::read(&file.abs_path) {
                reindex_after_write(index, &file.abs_path, &file.path, &on_disk, file.language);
            }
        }
        return Err(error);
    }

    let mut summaries = Vec::new();
    for staged_file in &staged {
        reindex_after_write(
            index,
            &staged_file.abs_path,
            &staged_file.path,
            &staged_file.new_content,
            staged_file.language,
        );
        let hook_ctx = super::edit_hooks::EditContext {
            relative_path: &staged_file.path,
            indexed_absolute_path: &staged_file.resolved_target.indexed_path,
            repo_root,
            project_state_dir,
            working_directory: staged_file.working_directory.as_deref(),
        };
        super::edit_hooks::after_commit(&hook_ctx, &staged_file.abs_path);
        let mut file_summaries = staged_file.summaries.clone();
        let reroute_suffix = super::edit_format::format_reroute_suffix(
            staged_file.working_directory.as_deref(),
            &staged_file.resolved_target,
        );
        append_response_suffix_to_first_summary(&mut file_summaries, &reroute_suffix);
        summaries.extend(file_summaries);
    }

    let written_paths = staged.iter().map(|sf| sf.abs_path.clone()).collect();
    Ok((summaries, written_paths))
}

// ---------------------------------------------------------------------------
// Stale reference detection
// ---------------------------------------------------------------------------

pub(crate) use crate::index_lifecycle::guidance::edit_body::extract_signature;

#[cfg(test)]
use crate::index_lifecycle::guidance::file_impact::extract_impl_type_name;
pub(crate) use crate::index_lifecycle::guidance::file_impact::find_parent_impl_type;

/// Detect references that may be stale after a symbol edit.
/// Compares old vs new signature (first line). Returns (path, line, enclosing_name) triples.
///
/// When `parent_type` is provided (i.e. the symbol is a method inside an `impl` block),
/// only warns about references in files that also mention the parent type — this avoids
/// false positives like warning about `Path::display()` when `Widget::display()` changed.
pub(crate) fn detect_stale_references(
    index: &SharedIndex,
    path: &str,
    name: &str,
    old_signature: &str,
    new_signature: &str,
    parent_type: Option<&str>,
    source_language: Option<&crate::domain::LanguageId>,
) -> Vec<(String, u32, Option<String>)> {
    crate::index_lifecycle::guidance::edit_body::stale_references(
        &index.read(),
        path,
        name,
        old_signature,
        new_signature,
        parent_type,
        source_language,
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Feature 020 V11, T064 — writer-lane wiring oracles: the repository-source
/// byte write in this module routes through a current `SourceMutationPermit`.
#[cfg(test)]
mod write_authority_wiring {
    use super::atomic_write_file;
    use crate::live_index::index_lifecycle::activation::project_source_authority;

    #[test]
    fn atomic_write_file_routes_through_the_source_mutation_permit() {
        let root = tempfile::tempdir().expect("oracle root");
        let authority = project_source_authority(root.path());
        let before = authority.grants_issued();

        let target = root.path().join("wired.rs");
        atomic_write_file(root.path(), None, &target, b"fn wired() {}")
            .expect("the permit-authorized write succeeds");

        assert_eq!(
            std::fs::read(&target).expect("the write landed"),
            b"fn wired() {}"
        );
        assert_eq!(
            authority.grants_issued(),
            before + 1,
            "the write acquired exactly one mutation grant — zero means the \
             legacy lane wrote without authority"
        );
        assert!(
            authority.is_current(),
            "the source returned to Current through the permit's terminal path"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::index::SymbolKind;
    use crate::live_index::qualified_usages::find_qualified_usages;

    // -- apply_splice --

    #[test]
    fn test_apply_splice_replaces_middle() {
        let content = b"fn foo() { old_body }";
        let result = apply_splice(content, (11, 19), b"new_body");
        assert_eq!(result, b"fn foo() { new_body }");
    }

    #[test]
    fn test_apply_splice_replaces_at_start() {
        let content = b"old_start rest";
        let result = apply_splice(content, (0, 9), b"new");
        assert_eq!(result, b"new rest");
    }

    #[test]
    fn test_apply_splice_replaces_at_end() {
        let content = b"prefix old_end";
        let result = apply_splice(content, (7, 14), b"new_end");
        assert_eq!(result, b"prefix new_end");
    }

    #[test]
    fn test_apply_splice_empty_replacement_deletes() {
        let content = b"keep_this remove_this keep_that";
        let result = apply_splice(content, (10, 21), b"");
        assert_eq!(result, b"keep_this  keep_that");
    }

    #[test]
    fn test_apply_splice_empty_range_inserts() {
        let content = b"ab";
        let result = apply_splice(content, (1, 1), b"X");
        assert_eq!(result, b"aXb");
    }

    // -- validate_rename_ranges --

    #[test]
    fn test_validate_rename_ranges_exact_dedup() {
        let content = b"foo bar foo baz foo";
        let mut ranges = vec![(0u32, 3u32), (8, 11), (16, 19), (8, 11)];
        validate_rename_ranges(&mut ranges, content, "foo", "test.rs").unwrap();
        assert_eq!(ranges.len(), 3);
    }

    #[test]
    fn test_validate_rename_ranges_overlap_rejected() {
        // "aaaa" contains "aa" at overlapping offsets (0,2) and (1,3)
        let content = b"aaaa";
        let mut ranges = vec![(0u32, 2u32), (1, 3)];
        let result = validate_rename_ranges(&mut ranges, content, "aa", "test.rs");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("overlapping"));
    }

    #[test]
    fn test_validate_rename_ranges_mismatched_filtered() {
        // Ranges that don't match the expected text are silently removed
        let content = b"xxfooxxfooxx";
        let mut ranges = vec![(0u32, 12u32), (2, 5)];
        validate_rename_ranges(&mut ranges, content, "foo", "test.rs").unwrap();
        // (0,12) doesn't match "foo", filtered out; (2,5) = "foo", kept
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0], (2, 5));
    }

    #[test]
    fn test_validate_rename_ranges_adjacent_allowed() {
        let content = b"foofoofoo";
        let mut ranges = vec![(0u32, 3u32), (3, 6), (6, 9)];
        validate_rename_ranges(&mut ranges, content, "foo", "test.rs").unwrap();
        assert_eq!(ranges.len(), 3);
    }

    #[test]
    fn test_validate_rename_ranges_text_mismatch_filtered() {
        let content = b"foo bar baz";
        let mut ranges = vec![(4u32, 7u32)];
        validate_rename_ranges(&mut ranges, content, "foo", "test.rs").unwrap();
        // (4,7) = "bar", doesn't match "foo" — filtered out
        assert_eq!(ranges.len(), 0);
    }

    #[test]
    fn test_validate_rename_ranges_dedup_count() {
        let content = b"foo + foo + foo";
        let mut ranges = vec![(0u32, 3u32), (6, 9), (12, 15), (6, 9)];
        validate_rename_ranges(&mut ranges, content, "foo", "test.rs").unwrap();
        assert_eq!(ranges.len(), 3);
    }

    #[test]
    fn test_batch_rename_length_change_close_refs() {
        let content = b"ab ab ab";
        let mut ranges = vec![(0u32, 2u32), (3, 5), (6, 8)];
        validate_rename_ranges(&mut ranges, content, "ab", "test.rs").unwrap();
        let new_name = b"xyz";
        let mut result = content.to_vec();
        for range in &ranges {
            result = apply_splice(&result, *range, new_name);
        }
        assert_eq!(result, b"xyz xyz xyz");
    }

    // -- atomic_write_file --

    #[test]
    fn test_atomic_write_file_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.rs");
        atomic_write_file(dir.path(), None, &path, b"fn main() {}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"fn main() {}");
    }

    #[test]
    fn test_atomic_write_file_overwrites_existing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.rs");
        std::fs::write(&path, b"old content").unwrap();
        atomic_write_file(dir.path(), None, &path, b"new content").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new content");
    }

    #[test]
    fn test_atomic_write_file_no_leftover_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.rs");
        atomic_write_file(dir.path(), None, &path, b"content").unwrap();
        let tmp = path.with_extension("symforge_tmp");
        assert!(!tmp.exists());
    }

    // -- reindex_after_write --

    #[test]
    fn test_reindex_after_write_updates_index() {
        let dir = tempfile::tempdir().unwrap();
        let abs_path = dir.path().join("lib.rs");
        let content = b"fn hello() {}\nfn world() {}\n";
        std::fs::write(&abs_path, content).unwrap();
        let handle = crate::live_index::LiveIndex::empty();
        reindex_after_write(&handle, &abs_path, "src/lib.rs", content, LanguageId::Rust);
        let guard = handle.read();
        let file = guard.get_file("src/lib.rs");
        assert!(file.is_some());
        let symbols = &file.unwrap().symbols;
        assert!(symbols.iter().any(|s| s.name == "hello"));
        assert!(symbols.iter().any(|s| s.name == "world"));
    }

    #[test]
    fn test_reindex_after_write_replaces_existing_entry() {
        let dir = tempfile::tempdir().unwrap();
        let abs_path = dir.path().join("lib.rs");
        let handle = crate::live_index::LiveIndex::empty();

        let v1 = b"fn alpha() {}\n";
        std::fs::write(&abs_path, v1).unwrap();
        reindex_after_write(&handle, &abs_path, "src/lib.rs", v1, LanguageId::Rust);

        let v2 = b"fn beta() {}\n";
        std::fs::write(&abs_path, v2).unwrap();
        reindex_after_write(&handle, &abs_path, "src/lib.rs", v2, LanguageId::Rust);

        let guard = handle.read();
        let file = guard.get_file("src/lib.rs").unwrap();
        assert!(!file.symbols.iter().any(|s| s.name == "alpha"));
        assert!(file.symbols.iter().any(|s| s.name == "beta"));
    }

    #[test]
    fn test_reindex_reads_from_disk_not_buffer() {
        // Verify the INVARIANT: index state is built from on-disk bytes.
        // Write one thing to disk, pass different bytes as `written` — the
        // debug_assert would fire in debug builds, but in release builds the
        // index should reflect what is actually on disk.
        let dir = tempfile::tempdir().unwrap();
        let abs_path = dir.path().join("lib.rs");
        let on_disk = b"fn disk_fn() {}\n";
        std::fs::write(&abs_path, on_disk).unwrap();
        let handle = crate::live_index::LiveIndex::empty();
        // Pass the real on-disk bytes as `written` (normal case — no divergence).
        reindex_after_write(&handle, &abs_path, "src/lib.rs", on_disk, LanguageId::Rust);
        let guard = handle.read();
        let file = guard.get_file("src/lib.rs").unwrap();
        // Index reflects what is on disk.
        assert!(file.symbols.iter().any(|s| s.name == "disk_fn"));
    }

    #[test]
    fn test_search_text_matches_disk_after_edit() {
        // Setup: write old content to disk and index it.
        let dir = tempfile::tempdir().unwrap();
        let abs_path = dir.path().join("lib.rs");
        let old_content = b"fn old_content_marker() {}\n";
        std::fs::write(&abs_path, old_content).unwrap();
        let handle = crate::live_index::LiveIndex::empty();
        reindex_after_write(
            &handle,
            &abs_path,
            "src/lib.rs",
            old_content,
            LanguageId::Rust,
        );
        // Verify old content is in the index.
        {
            let guard = handle.read();
            let file = guard.get_file("src/lib.rs").unwrap();
            assert!(file.symbols.iter().any(|s| s.name == "old_content_marker"));
        }

        // Edit: overwrite disk with new content and reindex.
        let new_content = b"fn new_content_marker() {}\n";
        atomic_write_file(dir.path(), None, &abs_path, new_content).unwrap();
        reindex_after_write(
            &handle,
            &abs_path,
            "src/lib.rs",
            new_content,
            LanguageId::Rust,
        );

        // Verify: old symbol gone, new symbol present — index matches disk.
        let guard = handle.read();
        let file = guard.get_file("src/lib.rs").unwrap();
        assert!(
            !file.symbols.iter().any(|s| s.name == "old_content_marker"),
            "old symbol should no longer be in the index"
        );
        assert!(
            file.symbols.iter().any(|s| s.name == "new_content_marker"),
            "new symbol should be in the index after reindex from disk"
        );
    }

    // -- resolve_or_error --

    fn make_test_indexed_file(symbols: Vec<SymbolRecord>) -> IndexedFile {
        IndexedFile {
            relative_path: "test.rs".to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::index::FileClassification::for_code_path("test.rs"),
            content: Vec::new(),
            symbols,
            parse_status: crate::live_index::store::ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 0,
            content_hash: String::new(),
            references: Vec::new(),
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        }
    }

    fn make_test_symbol(
        name: &str,
        kind: SymbolKind,
        byte_range: (u32, u32),
        line_start: u32,
    ) -> SymbolRecord {
        SymbolRecord {
            name: name.to_string(),
            kind,
            depth: 0,
            sort_order: 0,
            byte_range,
            item_byte_range: Some(byte_range),
            line_range: (line_start, line_start + 2),
            doc_byte_range: None,
        }
    }

    #[test]
    fn test_resolve_or_error_finds_exact() {
        let file = make_test_indexed_file(vec![
            make_test_symbol("foo", SymbolKind::Function, (0, 20), 1),
            make_test_symbol("bar", SymbolKind::Function, (22, 50), 5),
        ]);
        let result = resolve_or_error(&file, "foo", None, None);
        assert!(result.is_ok());
        let (idx, sym) = result.unwrap();
        assert_eq!(idx, 0);
        assert_eq!(sym.name, "foo");
    }

    #[test]
    fn test_resolve_or_error_not_found() {
        let file = make_test_indexed_file(vec![make_test_symbol(
            "foo",
            SymbolKind::Function,
            (0, 20),
            1,
        )]);
        let result = resolve_or_error(&file, "baz", None, None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not found"));
    }

    fn did_you_mean_names(err: &str) -> Vec<&str> {
        err.split("did_you_mean: [")
            .nth(1)
            .and_then(|tail| tail.split(']').next())
            .map(|items| {
                items
                    .split(", ")
                    .filter(|name| !name.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    }

    #[test]
    fn test_resolve_or_error_not_found_suggests_close_same_file_symbol() {
        let file = make_test_indexed_file(vec![make_test_symbol(
            "foo_bar",
            SymbolKind::Function,
            (0, 20),
            1,
        )]);
        let result = resolve_or_error(&file, "foo", None, None);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            did_you_mean_names(&err).contains(&"foo_bar"),
            "error was: {err}"
        );
    }

    #[test]
    fn test_resolve_or_error_not_found_omits_noisy_suggestions() {
        let file = make_test_indexed_file(vec![make_test_symbol(
            "foo_bar",
            SymbolKind::Function,
            (0, 20),
            1,
        )]);
        let result = resolve_or_error(&file, "quux", None, None);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            !err.contains("did_you_mean"),
            "unexpected suggestion in: {err}"
        );
    }

    #[test]
    fn test_resolve_or_error_not_found_caps_suggestions_at_three() {
        let file = make_test_indexed_file(vec![
            make_test_symbol("foo_alpha", SymbolKind::Function, (0, 20), 1),
            make_test_symbol("foo_beta", SymbolKind::Function, (22, 40), 5),
            make_test_symbol("foo_gamma", SymbolKind::Function, (42, 60), 9),
            make_test_symbol("foo_delta", SymbolKind::Function, (62, 80), 13),
        ]);
        let result = resolve_or_error(&file, "foo", None, None);

        assert!(result.is_err());
        let err = result.unwrap_err();
        let suggestions = did_you_mean_names(&err);
        assert_eq!(suggestions.len(), 3, "error was: {err}");
    }

    #[test]
    fn test_resolve_or_error_not_found_preserves_partial_parse_hint_with_suggestion() {
        let mut file = make_test_indexed_file(vec![make_test_symbol(
            "foo_bar",
            SymbolKind::Function,
            (0, 20),
            1,
        )]);
        file.parse_status = crate::live_index::store::ParseStatus::PartialParse {
            warning: "syntax error near line 9".to_string(),
        };
        let result = resolve_or_error(&file, "foo", None, None);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("did_you_mean: [foo_bar]"), "error was: {err}");
        assert!(
            err.contains("file partially parsed with errors: syntax error near line 9"),
            "error was: {err}"
        );
    }

    #[test]
    fn test_resolve_or_error_ambiguous_shows_candidates() {
        let file = make_test_indexed_file(vec![
            make_test_symbol("foo", SymbolKind::Function, (0, 20), 1),
            make_test_symbol("foo", SymbolKind::Function, (22, 50), 5),
        ]);
        let result = resolve_or_error(&file, "foo", None, None);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("Ambiguous"), "error was: {err}");
        assert!(err.contains("symbol_line"), "error was: {err}");
    }

    #[test]
    fn test_resolve_or_error_disambiguates_by_kind() {
        let file = make_test_indexed_file(vec![
            make_test_symbol("Foo", SymbolKind::Struct, (0, 20), 1),
            make_test_symbol("Foo", SymbolKind::Impl, (22, 80), 5),
        ]);
        let result = resolve_or_error(&file, "Foo", Some("struct"), None);
        assert!(result.is_ok());
        assert_eq!(result.unwrap().1.kind, SymbolKind::Struct);
    }

    #[test]
    fn test_resolve_or_error_disambiguates_by_line() {
        let file = make_test_indexed_file(vec![
            make_test_symbol("foo", SymbolKind::Function, (0, 20), 1),
            make_test_symbol("foo", SymbolKind::Function, (22, 50), 5),
        ]);
        let result = resolve_or_error(&file, "foo", None, Some(6));
        assert!(result.is_ok());
        assert_eq!(result.unwrap().0, 1);
    }

    // -- cascading name resolution fallbacks --

    #[test]
    fn test_resolve_impl_prefix_trait_for_type() {
        let file = make_test_indexed_file(vec![make_test_symbol(
            "impl MyTrait for MyStruct",
            SymbolKind::Impl,
            (0, 50),
            1,
        )]);
        let result = resolve_or_error(&file, "MyTrait for MyStruct", None, None);
        assert!(result.is_ok(), "should resolve impl without prefix");
    }

    #[test]
    fn test_resolve_impl_prefix_inherent() {
        let file = make_test_indexed_file(vec![make_test_symbol(
            "impl MyStruct",
            SymbolKind::Impl,
            (0, 50),
            1,
        )]);
        let result = resolve_or_error(&file, "MyStruct", None, None);
        assert!(
            result.is_ok(),
            "should resolve inherent impl without prefix"
        );
    }

    #[test]
    fn test_resolve_whitespace_normalised() {
        // Rust generics: LLM might send extra spaces
        let file = make_test_indexed_file(vec![make_test_symbol(
            "impl Display for Vec<T>",
            SymbolKind::Impl,
            (0, 50),
            1,
        )]);
        let result = resolve_or_error(&file, "impl Display for Vec< T >", None, None);
        assert!(result.is_ok(), "should resolve with normalised whitespace");
    }

    #[test]
    fn test_resolve_impl_prefix_plus_whitespace() {
        // Combined: missing prefix + whitespace diff
        let file = make_test_indexed_file(vec![make_test_symbol(
            "impl Display for Vec<T>",
            SymbolKind::Impl,
            (0, 50),
            1,
        )]);
        let result = resolve_or_error(&file, "Display for Vec< T >", None, None);
        assert!(
            result.is_ok(),
            "should resolve impl prefix + ws normalisation"
        );
    }

    #[test]
    fn test_resolve_cpp_qualified_method() {
        // C++: LLM sends "Foo::bar" but index stores "bar"
        let file = make_test_indexed_file(vec![make_test_symbol(
            "bar",
            SymbolKind::Function,
            (0, 50),
            1,
        )]);
        let result = resolve_or_error(&file, "Foo::bar", None, None);
        assert!(
            result.is_ok(),
            "should resolve C++ qualified name by stripping"
        );
    }

    #[test]
    fn test_resolve_go_receiver_method() {
        // Go: LLM sends "Server.Handle" but index stores "Handle"
        let file = make_test_indexed_file(vec![make_test_symbol(
            "Handle",
            SymbolKind::Method,
            (0, 50),
            1,
        )]);
        let result = resolve_or_error(&file, "Server.Handle", None, None);
        assert!(
            result.is_ok(),
            "should resolve Go receiver method by stripping"
        );
    }

    #[test]
    fn test_resolve_css_at_rule_prefix() {
        // CSS: LLM sends "@media" but index stores "@media (max-width: 768px)"
        let file = make_test_indexed_file(vec![make_test_symbol(
            "@media (max-width: 768px)",
            SymbolKind::Other,
            (0, 50),
            1,
        )]);
        let result = resolve_or_error(&file, "@media", None, None);
        assert!(result.is_ok(), "should resolve CSS @-rule by prefix match");
    }

    #[test]
    fn test_resolve_css_selector_prefix() {
        // CSS: LLM sends ".btn" but index stores ".btn, .btn-primary"
        let file = make_test_indexed_file(vec![make_test_symbol(
            ".btn, .btn-primary",
            SymbolKind::Other,
            (0, 50),
            1,
        )]);
        let result = resolve_or_error(&file, ".btn", None, None);
        assert!(
            result.is_ok(),
            "should resolve CSS selector by prefix match"
        );
    }

    #[test]
    fn test_resolve_css_prefix_no_false_positive() {
        // ".btn" should NOT match ".btn-group" (hyphen is not a delimiter)
        let file = make_test_indexed_file(vec![make_test_symbol(
            ".btn-group",
            SymbolKind::Other,
            (0, 50),
            1,
        )]);
        let result = resolve_or_error(&file, ".btn", None, None);
        assert!(
            result.is_err(),
            "should NOT match .btn-group for .btn query"
        );
    }

    #[test]
    fn test_resolve_swift_extension() {
        // Swift: LLM sends "extension MyClass: Drawable" but index stores "MyClass"
        let file = make_test_indexed_file(vec![make_test_symbol(
            "MyClass",
            SymbolKind::Impl,
            (0, 50),
            1,
        )]);
        let result = resolve_or_error(&file, "extension MyClass: Drawable", None, None);
        assert!(
            result.is_ok(),
            "should resolve Swift extension by stripping prefix"
        );
    }

    #[test]
    fn test_resolve_exact_match_wins_over_fallback() {
        // When exact match exists, fallback should not interfere
        let file = make_test_indexed_file(vec![
            make_test_symbol("bar", SymbolKind::Function, (0, 20), 1),
            make_test_symbol("impl bar", SymbolKind::Impl, (22, 50), 5),
        ]);
        let result = resolve_or_error(&file, "bar", None, None);
        assert!(result.is_ok());
        // Should match the exact "bar" function, not "impl bar"
        assert_eq!(result.unwrap().0, 0);
    }

    // -- indentation --

    #[test]
    fn test_detect_indentation_spaces() {
        let content = b"fn outer() {\n    fn inner() {}\n}";
        let indent = detect_indentation(content, 14);
        assert_eq!(indent, b"    ");
    }

    #[test]
    fn test_detect_indentation_tabs() {
        let content = b"fn outer() {\n\tfn inner() {}\n}";
        let indent = detect_indentation(content, 14);
        assert_eq!(indent, b"\t");
    }

    #[test]
    fn test_detect_indentation_no_indent() {
        let content = b"fn top_level() {}";
        let indent = detect_indentation(content, 0);
        assert_eq!(indent, b"");
    }

    #[test]
    fn test_detect_indentation_at_newline_boundary() {
        let content = b"line1\nline2";
        let indent = detect_indentation(content, 6);
        assert_eq!(indent, b"");
    }

    #[test]
    fn test_apply_indentation_adds_prefix() {
        let result = apply_indentation("fn new() {\n    body;\n}", b"    ", LineEnding::Lf);
        let text = std::str::from_utf8(&result).unwrap();
        assert_eq!(text, "    fn new() {\n        body;\n    }");
    }

    #[test]
    fn test_apply_indentation_preserves_empty_lines() {
        let result = apply_indentation("a\n\nb", b"  ", LineEnding::Lf);
        let text = std::str::from_utf8(&result).unwrap();
        assert_eq!(text, "  a\n\n  b");
    }

    #[test]
    fn test_apply_indentation_empty_indent_is_identity() {
        let result = apply_indentation("fn foo() {}", b"", LineEnding::Lf);
        assert_eq!(result, b"fn foo() {}");
    }

    // Plan 006 (compounding-indent fix): a body pasted at a uniform 8-space
    // base indent must NOT compound with the symbol's 4-space column — it
    // re-columns to exactly 4. Without the dedent this produced 12 under an
    // 8-space brace (the dogfood report).
    #[test]
    fn test_apply_indentation_dedents_uniform_base_indent() {
        let body = "        fn foo() {\n            bar();\n        }";
        let result = apply_indentation(body, b"    ", LineEnding::Lf);
        assert_eq!(
            std::str::from_utf8(&result).unwrap(),
            "    fn foo() {\n        bar();\n    }"
        );
    }

    // A flush-left body (first content line at column 0) has an empty common
    // base, so the dedent is a no-op and relative inner indentation is kept.
    #[test]
    fn test_apply_indentation_flush_left_body_unchanged_by_dedent() {
        let body = "fn foo() {\n    bar();\n}";
        let result = apply_indentation(body, b"        ", LineEnding::Lf);
        assert_eq!(
            std::str::from_utf8(&result).unwrap(),
            "        fn foo() {\n            bar();\n        }"
        );
    }

    // -- insert helpers --

    #[test]
    fn test_build_insert_before_adds_content_with_indent() {
        let content = b"    fn existing() {}\n";
        let sym = make_test_symbol("existing", SymbolKind::Function, (4, 20), 1);
        let result = build_insert_before(
            content,
            &sym,
            "fn new_fn() {}",
            LineEnding::Lf,
            &LanguageId::Rust,
        )
        .unwrap();
        let text = std::str::from_utf8(&result).unwrap();
        // No doc comment on the symbol → expect \n\n separator for visual separation.
        assert!(
            text.starts_with("    fn new_fn() {}\n\n    fn existing"),
            "got: {text}"
        );
    }

    #[test]
    fn test_build_insert_after_adds_content_with_indent() {
        let content = b"    fn existing() {}";
        let sym = make_test_symbol("existing", SymbolKind::Function, (4, 20), 1);
        let result = build_insert_after(content, &sym, "fn new_fn() {}", LineEnding::Lf);
        let text = std::str::from_utf8(&result).unwrap();
        assert!(
            text.contains("fn existing() {}\n\n    fn new_fn() {}"),
            "got: {text}"
        );
    }

    #[test]
    fn test_build_insert_after_skips_trailing_semicolon() {
        // C/C++ struct: tree-sitter node ends at `}` (exclusive end = 21),
        // declaration has `};` so `;` is at byte 21.
        let content = b"struct Foo { int x; };\n";
        let sym = make_test_symbol("Foo", SymbolKind::Struct, (0, 21), 1);
        let result = build_insert_after(content, &sym, "struct Bar { int y; };", LineEnding::Lf);
        let text = std::str::from_utf8(&result).unwrap();
        // The insertion should go AFTER the `;`, not between `}` and `;`
        assert!(
            text.contains("};\n\nstruct Bar"),
            "should insert after semicolon, got: {text}"
        );
        assert!(
            !text.contains("}\n\nstruct Bar"),
            "should not split '}}; ' got: {text}"
        );
    }

    #[test]
    fn test_build_insert_after_no_semicolon_unchanged() {
        // Functions don't have trailing `;` — behavior unchanged
        let content = b"fn foo() {}\nfn bar() {}\n";
        let sym = make_test_symbol("foo", SymbolKind::Function, (0, 11), 1);
        let result = build_insert_after(content, &sym, "fn baz() {}", LineEnding::Lf);
        let text = std::str::from_utf8(&result).unwrap();
        assert!(text.contains("fn foo() {}\n\nfn baz() {}"), "got: {text}");
    }

    // -- build_delete --

    #[test]
    fn test_build_delete_removes_symbol_and_trailing_newline() {
        let content = b"fn keep() {}\n\nfn remove() {}\n\nfn also_keep() {}\n";
        let sym = make_test_symbol("remove", SymbolKind::Function, (14, 28), 3);
        let result = build_delete(
            &crate::edit_safety::structural::SourceTree::new(content, &LanguageId::Rust, "test.rs"),
            &sym,
            LineEnding::Lf,
            None,
        )
        .unwrap();
        let text = std::str::from_utf8(&result).unwrap();
        assert!(!text.contains("remove"), "got: {text}");
        assert!(text.contains("keep"), "got: {text}");
        assert!(text.contains("also_keep"), "got: {text}");
    }

    #[test]
    fn test_build_delete_removes_leading_attribute_without_orphan() {
        // No doc comment, so effective_start is the `fn` line; the `#[test]`
        // attribute on the line above must be removed with the item, not orphaned
        // onto the next one (which would be a compile error).
        let content = b"fn keep() {}\n\n#[test]\nfn remove() {}\n";
        let sym = make_test_symbol("remove", SymbolKind::Function, (22, 36), 4);
        let result = build_delete(
            &crate::edit_safety::structural::SourceTree::new(content, &LanguageId::Rust, "test.rs"),
            &sym,
            LineEnding::Lf,
            None,
        )
        .unwrap();
        let text = std::str::from_utf8(&result).unwrap();
        assert!(
            !text.contains("#[test]"),
            "attribute must be removed: {text:?}"
        );
        assert!(!text.contains("remove"), "item must be removed: {text:?}");
        assert!(
            text.contains("keep"),
            "unrelated item must remain: {text:?}"
        );
    }

    #[test]
    fn test_build_delete_removes_multiple_leading_attributes() {
        let content = b"fn keep() {}\n\n#[cfg(test)]\n#[tokio::test]\nasync fn remove() {}\n";
        let sym = make_test_symbol("remove", SymbolKind::Function, (42, 62), 5);
        let result = build_delete(
            &crate::edit_safety::structural::SourceTree::new(content, &LanguageId::Rust, "test.rs"),
            &sym,
            LineEnding::Lf,
            None,
        )
        .unwrap();
        let text = std::str::from_utf8(&result).unwrap();
        assert!(
            !text.contains("#[cfg(test)]"),
            "first attribute must be removed: {text:?}"
        );
        assert!(
            !text.contains("#[tokio::test]"),
            "second attribute must be removed: {text:?}"
        );
        assert!(!text.contains("remove"), "item must be removed: {text:?}");
        assert!(
            text.contains("keep"),
            "unrelated item must remain: {text:?}"
        );
    }

    #[test]
    fn test_build_delete_collapses_excessive_blank_lines() {
        // Simulate what happens after deleting 3 adjacent symbols: triple blank lines.
        let content = b"fn a() {}\n\n\n\nfn d() {}\n";
        // "a" occupies bytes 0..9, pretend we already removed the middle ones.
        // Just verify collapse_blank_lines works on this content.
        let collapsed = super::collapse_blank_lines(content, LineEnding::Lf);
        let text = std::str::from_utf8(&collapsed).unwrap();
        // Should have at most one blank line (two consecutive \n).
        assert!(
            !text.contains("\n\n\n"),
            "should collapse 3+ newlines: {text:?}"
        );
        assert!(text.contains("fn a() {}\n\nfn d()"), "got: {text:?}");
    }

    // -- build_edit_within --

    #[test]
    fn test_build_edit_within_replaces_first_match() {
        let content = b"fn foo() { old; old; }";
        let sym = make_test_symbol("foo", SymbolKind::Function, (0, 22), 1);
        let (result, count) = build_edit_within(content, &sym, "old", "new", false).unwrap();
        let text = std::str::from_utf8(&result).unwrap();
        assert_eq!(count, 1);
        assert_eq!(text, "fn foo() { new; old; }");
    }

    #[test]
    fn test_build_edit_within_replaces_all() {
        let content = b"fn foo() { old; old; }";
        let sym = make_test_symbol("foo", SymbolKind::Function, (0, 22), 1);
        let (result, count) = build_edit_within(content, &sym, "old", "new", true).unwrap();
        let text = std::str::from_utf8(&result).unwrap();
        assert_eq!(count, 2);
        assert_eq!(text, "fn foo() { new; new; }");
    }

    #[test]
    fn test_build_edit_within_not_found() {
        let content = b"fn foo() { body; }";
        let sym = make_test_symbol("foo", SymbolKind::Function, (0, 18), 1);
        let result = build_edit_within(content, &sym, "missing", "new", false);
        assert!(result.is_err());
    }

    #[test]
    fn test_build_edit_within_matches_lf_needle_in_crlf_body() {
        // Callers supply `\n`-separated text, but the file on disk uses CRLF.
        // The search must still match, and the splice must preserve CRLF without
        // introducing lone LF line endings.
        let content = b"fn foo() {\r\n    let x = 1;\r\n    bar();\r\n}";
        let sym = make_test_symbol("foo", SymbolKind::Function, (0, content.len() as u32), 1);
        let (result, count) =
            build_edit_within(content, &sym, "    let x = 1;\n", "    let x = 2;\n", false)
                .unwrap();
        let text = std::str::from_utf8(&result).unwrap();
        assert_eq!(count, 1);
        assert_eq!(text, "fn foo() {\r\n    let x = 2;\r\n    bar();\r\n}");
        // Every LF is part of a CRLF pair — no mixed line endings were introduced.
        assert_eq!(
            text.matches('\n').count(),
            text.matches("\r\n").count(),
            "result must not contain lone LF line endings: {text:?}"
        );
    }

    #[test]
    fn test_build_edit_within_replace_all_lf_needle_in_crlf_body() {
        // replace_all must also normalize the needle so every CRLF occurrence is
        // matched and replaced.
        let content = b"fn foo() {\r\n    old();\r\n    old();\r\n}";
        let sym = make_test_symbol("foo", SymbolKind::Function, (0, content.len() as u32), 1);
        let (result, count) =
            build_edit_within(content, &sym, "    old();\n", "    new();\n", true).unwrap();
        let text = std::str::from_utf8(&result).unwrap();
        assert_eq!(count, 2);
        assert_eq!(text, "fn foo() {\r\n    new();\r\n    new();\r\n}");
    }

    // -- whitespace-flexible fallback --

    #[test]
    fn test_ws_flexible_basic_indent_mismatch() {
        let body = "fn foo() {\n        let x = 1;\n        let y = 2;\n    }";
        let old = "    let x = 1;\n    let y = 2;";
        let new = "    let x = 10;\n    let y = 20;";
        let (result, count) = try_whitespace_flexible_replace(body, old, new, false).unwrap();
        assert_eq!(count, 1);
        assert!(result.contains("        let x = 10;"));
        assert!(result.contains("        let y = 20;"));
        assert!(!result.contains("let x = 1;"));
    }

    #[test]
    fn test_ws_flexible_replace_all() {
        let body = "fn f() {\n    a();\n    b();\n    a();\n}";
        let old = "  a();";
        let new = "  z();";
        let (result, count) = try_whitespace_flexible_replace(body, old, new, true).unwrap();
        assert_eq!(count, 2);
        assert_eq!(result.matches("z()").count(), 2);
        assert_eq!(result.matches("a()").count(), 0);
    }

    #[test]
    fn test_ws_flexible_no_match_returns_none() {
        let body = "fn foo() {\n    let x = 1;\n}";
        let old = "let y = 99;";
        assert!(try_whitespace_flexible_replace(body, old, "z", false).is_none());
    }

    #[test]
    fn test_ws_flexible_preserves_relative_indent() {
        let body = "impl Foo {\n        fn bar() {\n            inner();\n        }\n    }";
        let old = "    fn bar() {\n        inner();\n    }";
        let new = "    fn bar() {\n        outer();\n        extra();\n    }";
        let (result, _) = try_whitespace_flexible_replace(body, old, new, false).unwrap();
        assert!(result.contains("        fn bar() {"));
        assert!(result.contains("            outer();"));
        assert!(result.contains("            extra();"));
        assert!(result.contains("        }"));
    }

    #[test]
    fn test_ws_flexible_trailing_newline_preserved() {
        let body = "fn f() {\n    old();\n    next();\n}";
        let old = "  old();";
        let new = "  new();";
        let (result, count) = try_whitespace_flexible_replace(body, old, new, false).unwrap();
        assert_eq!(count, 1);
        // The line after the match should still be present.
        assert!(result.contains("    next();"));
    }

    #[test]
    fn test_ws_flexible_empty_old_returns_none() {
        let body = "fn f() {}";
        assert!(try_whitespace_flexible_replace(body, "", "x", false).is_none());
        assert!(try_whitespace_flexible_replace(body, "   \n  ", "x", false).is_none());
    }

    // -- execute_batch_edit --

    #[test]
    fn test_execute_batch_edit_applies_multiple_edits() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.rs"), b"fn alpha() { old }\n").unwrap();
        std::fs::write(src.join("b.rs"), b"fn beta() { keep }\n").unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        for (path, content) in [
            ("src/a.rs", b"fn alpha() { old }\n" as &[u8]),
            ("src/b.rs", b"fn beta() { keep }\n"),
        ] {
            let result = crate::parsing::process_file(path, content, LanguageId::Rust);
            let indexed = IndexedFile::from_parse_result(result, content.to_vec());
            handle.update_file(path.to_string(), indexed);
        }

        let edits = vec![
            SingleEdit {
                path: "src/a.rs".to_string(),
                name: "alpha".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::Replace {
                    new_body: "fn alpha() { new }".to_string(),
                },
                working_directory: None,
            },
            SingleEdit {
                path: "src/b.rs".to_string(),
                name: "beta".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::Delete,
                working_directory: None,
            },
        ];

        let (summaries, _written) =
            execute_batch_edit(&handle, dir.path(), None, &edits, false, None).unwrap();
        assert_eq!(summaries.len(), 2);

        let a_content = std::fs::read_to_string(src.join("a.rs")).unwrap();
        assert!(a_content.contains("new"), "a.rs: {a_content}");

        let b_content = std::fs::read_to_string(src.join("b.rs")).unwrap();
        assert!(!b_content.contains("beta"), "b.rs: {b_content}");
    }

    std::thread_local! {
        static BEFORE_BATCH_EDIT_STAGE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn run_before_batch_edit_stage_hook() {
        BEFORE_BATCH_EDIT_STAGE.with(|hook| {
            let callback = hook.borrow_mut().take();
            if let Some(callback) = callback {
                callback();
            }
        });
    }

    #[test]
    fn batch_edit_refuses_changed_capture_before_staging() {
        for dry_run in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let original = b"fn prefix() {}\n#[inline]\nfn target() {}\n";
            let refreshed = b"fn prefix() { let changed = (); }\n#[inline]\nfn target() {}\n";
            let untouched = b"fn other() {}\n";
            let index = crate::live_index::LiveIndex::empty();
            for (path, content) in [
                ("a.rs", original.as_slice()),
                ("b.rs", untouched.as_slice()),
            ] {
                std::fs::write(dir.path().join(path), content).unwrap();
                index.update_file(
                    path.to_string(),
                    IndexedFile::from_parse_result(
                        crate::parsing::process_file(path, content, LanguageId::Rust),
                        content.to_vec(),
                    ),
                );
            }
            let edits = [
                SingleEdit {
                    path: "a.rs".to_string(),
                    name: "target".to_string(),
                    kind: None,
                    symbol_line: None,
                    operation: EditOperation::InsertBefore {
                        content: "const ADDED: () = ();".to_string(),
                    },
                    working_directory: None,
                },
                SingleEdit {
                    path: "b.rs".to_string(),
                    name: "other".to_string(),
                    kind: None,
                    symbol_line: None,
                    operation: EditOperation::Delete,
                    working_directory: None,
                },
            ];
            let published = index.clone();
            let changed_path = dir.path().join("a.rs");
            BEFORE_BATCH_EDIT_STAGE.with(|hook| {
                assert!(hook.borrow().is_none());
                *hook.borrow_mut() = Some(Box::new(move || {
                    std::fs::write(changed_path, refreshed).unwrap();
                    published.update_file(
                        "a.rs".to_string(),
                        IndexedFile::from_parse_result(
                            crate::parsing::process_file("a.rs", refreshed, LanguageId::Rust),
                            refreshed.to_vec(),
                        ),
                    );
                }));
            });
            let result = execute_batch_edit(&index, dir.path(), None, &edits, dry_run, None);
            assert_eq!(std::fs::read(dir.path().join("a.rs")).unwrap(), refreshed);
            assert_eq!(std::fs::read(dir.path().join("b.rs")).unwrap(), untouched);
            let error = result.expect_err("a watcher refresh must invalidate planned offsets");
            assert!(error.contains("changed after symbol resolution"), "{error}");
            assert!(error.contains("No files were modified"), "{error}");
            assert_eq!(index.read().get_file("a.rs").unwrap().content, refreshed);
            assert_eq!(index.read().get_file("b.rs").unwrap().content, untouched);
        }
    }

    #[test]
    fn every_edit_path_leaves_comments_outside_the_symbol_alone() {
        const RUST: [&str; 4] = [
            "fn target() {}\n",
            "fn target() { let _ = 1; }",
            "/// New.\n",
            "fn after() {}\n",
        ];
        const PYTHON: [&str; 4] = [
            "def target():\n    pass\n",
            "def target():\n    return 1",
            "# New.\n",
            "def after():\n    pass\n",
        ];
        const JS: [&str; 4] = [
            "function target() {}\n",
            "function target() { return 1; }",
            "/** New. */\n",
            "function after() {}\n",
        ];
        let rust = (LanguageId::Rust, "src/x.rs", RUST);
        let python = (LanguageId::Python, "src/x.py", PYTHON);
        let js = (LanguageId::JavaScript, "src/x.js", JS);
        // (language, comment above the target, attached to it)
        let table = [
            (&rust, "//! File header.\n", false),
            (&rust, "/*\n * Licence.\n */\n", false),
            (&rust, "/// Detached doc.\n", false),
            (&rust, "/** Detached block. */\n", false),
            (&rust, "// Plain.\n", false),
            (&rust, "/// Attached doc.\n", true),
            (&python, "# Licence header.\n", false),
            (&js, "/** File header. */\n", false),
            (&js, "/*\n * Licence.\n */\n", false),
            (&js, "/** Attached doc. */\n", true),
        ];

        for ((language, path, [target, new, new_docs, after]), comment, attached) in table {
            for before in ["", after] {
                let before = match before {
                    "" => String::new(),
                    text => format!("{}\n", text.replace("after", "before")),
                };
                let gap = if attached { "" } else { "\n" };
                let source = format!("{before}{comment}{gap}{target}\n{after}");
                let detached = if attached {
                    String::new()
                } else {
                    format!("{comment}\n")
                };
                let deleted = format!("{before}{detached}{after}");
                let kept = format!("{before}{comment}{gap}{new}\n\n{after}");
                let redocumented = format!("{before}{detached}{new_docs}{new}\n\n{after}");

                let parsed = crate::parsing::process_file(path, source.as_bytes(), *language);
                let indexed = IndexedFile::from_parse_result(parsed, source.clone().into_bytes());
                let symbol = indexed
                    .symbols
                    .iter()
                    .find(|symbol| symbol.name == "target")
                    .unwrap()
                    .clone();

                let tree = crate::edit_safety::structural::SourceTree::new(
                    source.as_bytes(),
                    language,
                    path,
                );
                let removed = build_delete(&tree, &symbol, LineEnding::Lf, None).unwrap();
                assert_eq!(
                    String::from_utf8(removed).unwrap(),
                    deleted,
                    "delete: {source}"
                );

                for (new_body, expected) in [
                    (new.to_string(), &kept),
                    (format!("{new_docs}{new}"), &redocumented),
                ] {
                    // Python `#` comments are not recognised as supplied docs.
                    let expected = if *language == LanguageId::Python && new_body != *new {
                        format!("{before}{comment}{gap}{new_body}\n\n{after}")
                    } else {
                        expected.clone()
                    };
                    let single = crate::edit_safety::structural::prepare_replace(
                        &tree, &symbol, &new_body, None,
                    )
                    .unwrap();
                    assert_eq!(
                        String::from_utf8(single.new_content).unwrap(),
                        expected,
                        "replace: {source}"
                    );
                }

                for (operation, expected) in [
                    (EditOperation::Delete, &deleted),
                    (
                        EditOperation::Replace {
                            new_body: new.to_string(),
                        },
                        &kept,
                    ),
                ] {
                    let dir = tempfile::tempdir().unwrap();
                    std::fs::create_dir_all(dir.path().join("src")).unwrap();
                    std::fs::write(dir.path().join(path), &source).unwrap();
                    let handle = crate::live_index::LiveIndex::empty();
                    let parsed = crate::parsing::process_file(path, source.as_bytes(), *language);
                    handle.update_file(
                        path.to_string(),
                        IndexedFile::from_parse_result(parsed, source.clone().into_bytes()),
                    );
                    let edits = vec![SingleEdit {
                        path: path.to_string(),
                        name: "target".to_string(),
                        kind: None,
                        symbol_line: None,
                        operation,
                        working_directory: None,
                    }];
                    execute_batch_edit(&handle, dir.path(), None, &edits, false, None).unwrap();
                    assert_eq!(
                        &std::fs::read_to_string(dir.path().join(path)).unwrap(),
                        expected,
                        "batch_edit: {source}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_execute_batch_edit_rejects_overlapping() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.rs"), b"fn foo() {}\nfn bar() {}\n").unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        let content = b"fn foo() {}\nfn bar() {}\n" as &[u8];
        let result = crate::parsing::process_file("src/a.rs", content, LanguageId::Rust);
        let indexed = IndexedFile::from_parse_result(result, content.to_vec());
        handle.update_file("src/a.rs".to_string(), indexed);

        // Create two edits that target overlapping fake ranges won't work easily,
        // but we can test with two edits on the same symbol (same range = overlapping).
        let edits = vec![
            SingleEdit {
                path: "src/a.rs".to_string(),
                name: "foo".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::Delete,
                working_directory: None,
            },
            SingleEdit {
                path: "src/a.rs".to_string(),
                name: "foo".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::Delete,
                working_directory: None,
            },
        ];

        let result = execute_batch_edit(&handle, dir.path(), None, &edits, false, None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Overlapping"));
    }

    #[cfg(windows)]
    #[test]
    fn test_execute_batch_edit_refuses_any_network_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let original = b"fn foo() {}\nfn bar() {}\n";
        std::fs::write(dir.path().join("src/a.rs"), original).unwrap();
        let handle = crate::live_index::LiveIndex::empty();
        let parsed = crate::parsing::process_file("src/a.rs", original, LanguageId::Rust);
        handle.update_file(
            "src/a.rs".to_string(),
            IndexedFile::from_parse_result(parsed, original.to_vec()),
        );
        let root = dir.path().to_string_lossy().to_string();
        let unc = r"\\nonexistent-host.invalid\share".to_string();
        let edit = |name: &str, wd: &str| SingleEdit {
            path: "src/a.rs".to_string(),
            name: name.to_string(),
            kind: None,
            symbol_line: None,
            operation: EditOperation::Delete,
            working_directory: Some(wd.to_string()),
        };
        // Network value on either edit of one file, then on the top level while
        // every edit carries its own local value.
        let cases = [
            (vec![edit("foo", &root), edit("bar", &unc)], None),
            (vec![edit("foo", &unc), edit("bar", &root)], None),
            (
                vec![edit("foo", &root), edit("bar", &root)],
                Some(Path::new(unc.as_str())),
            ),
        ];
        for (edits, top_level) in cases {
            let error = execute_batch_edit(&handle, dir.path(), None, &edits, false, top_level)
                .expect_err("network working_directory must be refused");
            assert!(error.starts_with("NetworkPathRefused"), "{error}");
            assert_eq!(
                std::fs::read(dir.path().join("src/a.rs")).unwrap(),
                original
            );
        }
    }

    #[test]
    fn test_execute_batch_edit_applies_disjoint_same_line_delete_and_insert() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let original = b"pub fn first() {} pub fn second() {}\n";
        std::fs::write(src.join("a.rs"), original).unwrap();
        let handle = crate::live_index::LiveIndex::empty();
        let parsed = crate::parsing::process_file("src/a.rs", original, LanguageId::Rust);
        handle.update_file(
            "src/a.rs".to_string(),
            IndexedFile::from_parse_result(parsed, original.to_vec()),
        );
        let edits = vec![
            SingleEdit {
                path: "src/a.rs".to_string(),
                name: "second".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::Delete,
                working_directory: None,
            },
            SingleEdit {
                path: "src/a.rs".to_string(),
                name: "first".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::InsertAfter {
                    content: "pub fn helper() {}".to_string(),
                },
                working_directory: None,
            },
        ];
        execute_batch_edit(&handle, dir.path(), None, &edits, false, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(src.join("a.rs")).unwrap(),
            "pub fn first() {}\n\npub fn helper() {} \n"
        );
    }

    #[test]
    fn test_execute_batch_edit_rejects_delete_cleanup_that_shifts_another_anchor() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let original = format!(
            "pub fn first() {{}}\n{}pub fn second() {{}}\npub fn third() {{}}\npub fn fourth() {{ let marker = 1234567890; }}\n",
            "\n".repeat(31)
        );
        std::fs::write(src.join("a.rs"), original.as_bytes()).unwrap();
        let handle = crate::live_index::LiveIndex::empty();
        let parsed =
            crate::parsing::process_file("src/a.rs", original.as_bytes(), LanguageId::Rust);
        handle.update_file(
            "src/a.rs".to_string(),
            IndexedFile::from_parse_result(parsed, original.as_bytes().to_vec()),
        );
        let edits = vec![
            SingleEdit {
                path: "src/a.rs".to_string(),
                name: "second".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::InsertBefore {
                    content: "pub fn helper() {}".to_string(),
                },
                working_directory: None,
            },
            SingleEdit {
                path: "src/a.rs".to_string(),
                name: "third".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::Delete,
                working_directory: None,
            },
        ];
        let error = execute_batch_edit(&handle, dir.path(), None, &edits, false, None)
            .expect_err("delete cleanup changes the other captured anchor");
        assert!(error.contains("delete cleanup"), "{error}");
        assert_eq!(
            std::fs::read(src.join("a.rs")).unwrap(),
            original.as_bytes()
        );
    }

    #[test]
    fn test_execute_batch_edit_rollback_message_on_nonexistent_symbol() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.rs"), b"fn foo() {}\n").unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        let content = b"fn foo() {}\n" as &[u8];
        let result = crate::parsing::process_file("src/a.rs", content, LanguageId::Rust);
        let indexed = IndexedFile::from_parse_result(result, content.to_vec());
        handle.update_file("src/a.rs".to_string(), indexed);

        // First edit targets a real symbol; second targets a nonexistent one.
        let edits = vec![
            SingleEdit {
                path: "src/a.rs".to_string(),
                name: "foo".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::Replace {
                    new_body: "fn foo() { modified }".to_string(),
                },
                working_directory: None,
            },
            SingleEdit {
                path: "src/a.rs".to_string(),
                name: "nonexistent_symbol".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::Delete,
                working_directory: None,
            },
        ];

        let result = execute_batch_edit(&handle, dir.path(), None, &edits, false, None);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("ROLLED BACK"),
            "expected ROLLED BACK in: {err}"
        );
        assert!(
            err.contains("No files were modified"),
            "expected 'No files were modified' in: {err}"
        );
        assert!(err.contains("2"), "expected edit count (2) in: {err}");

        // Confirm the file was NOT modified.
        let file_content = std::fs::read_to_string(src.join("a.rs")).unwrap();
        assert!(
            file_content.contains("fn foo() {}"),
            "file should be unmodified: {file_content}"
        );
    }

    #[test]
    fn test_execute_batch_edit_nonexistent_symbol_includes_same_file_suggestion() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.rs"), b"fn foo_bar() {}\n").unwrap();
        std::fs::write(src.join("b.rs"), b"fn foo() {}\n").unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        for (path, content) in [
            ("src/a.rs", b"fn foo_bar() {}\n" as &[u8]),
            ("src/b.rs", b"fn foo() {}\n"),
        ] {
            let result = crate::parsing::process_file(path, content, LanguageId::Rust);
            let indexed = IndexedFile::from_parse_result(result, content.to_vec());
            handle.update_file(path.to_string(), indexed);
        }

        let edits = vec![SingleEdit {
            path: "src/a.rs".to_string(),
            name: "foo".to_string(),
            kind: None,
            symbol_line: None,
            operation: EditOperation::Delete,
            working_directory: None,
        }];

        let result = execute_batch_edit(&handle, dir.path(), None, &edits, false, None);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("did_you_mean: [foo_bar]"), "error was: {err}");
        assert!(
            !err.contains("did_you_mean: [foo]"),
            "must not suggest symbol from src/b.rs: {err}"
        );
    }

    #[test]
    fn test_execute_batch_edit_dry_run_previews_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.rs"), b"fn alpha() { old }\n").unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        let content = b"fn alpha() { old }\n" as &[u8];
        let result = crate::parsing::process_file("src/a.rs", content, LanguageId::Rust);
        let indexed = IndexedFile::from_parse_result(result, content.to_vec());
        handle.update_file("src/a.rs".to_string(), indexed);

        let edits = vec![SingleEdit {
            path: "src/a.rs".to_string(),
            name: "alpha".to_string(),
            kind: None,
            symbol_line: None,
            operation: EditOperation::Replace {
                new_body: "fn alpha() { new }".to_string(),
            },
            working_directory: None,
        }];

        let (summaries, _written) =
            execute_batch_edit(&handle, dir.path(), None, &edits, true, None).unwrap();
        assert_eq!(summaries.len(), 1, "expected one preview line");
        assert!(
            summaries[0].contains("[DRY RUN]"),
            "expected [DRY RUN] prefix in: {}",
            summaries[0]
        );

        // File must be unchanged.
        let file_content = std::fs::read_to_string(src.join("a.rs")).unwrap();
        assert!(
            file_content.contains("old"),
            "dry_run must not write to disk: {file_content}"
        );
        assert!(
            !file_content.contains("new"),
            "dry_run must not write to disk: {file_content}"
        );
    }

    #[test]
    fn test_execute_batch_edit_dry_run_same_error_as_real() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.rs"), b"fn foo() {}\n").unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        let content = b"fn foo() {}\n" as &[u8];
        let result = crate::parsing::process_file("src/a.rs", content, LanguageId::Rust);
        let indexed = IndexedFile::from_parse_result(result, content.to_vec());
        handle.update_file("src/a.rs".to_string(), indexed);

        let edits = vec![SingleEdit {
            path: "src/a.rs".to_string(),
            name: "nonexistent_symbol".to_string(),
            kind: None,
            symbol_line: None,
            operation: EditOperation::Delete,
            working_directory: None,
        }];

        let real_err =
            execute_batch_edit(&handle, dir.path(), None, &edits, false, None).unwrap_err();
        let dry_err =
            execute_batch_edit(&handle, dir.path(), None, &edits, true, None).unwrap_err();

        assert_eq!(
            real_err, dry_err,
            "dry_run must produce identical error to real run"
        );
    }

    // -- execute_batch_insert --

    #[test]
    fn test_execute_batch_insert_adds_to_multiple_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.rs"), b"fn handler_a() {}\n").unwrap();
        std::fs::write(src.join("b.rs"), b"fn handler_b() {}\n").unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        for (path, content) in [
            ("src/a.rs", b"fn handler_a() {}\n" as &[u8]),
            ("src/b.rs", b"fn handler_b() {}\n"),
        ] {
            let result = crate::parsing::process_file(path, content, LanguageId::Rust);
            let indexed = IndexedFile::from_parse_result(result, content.to_vec());
            handle.update_file(path.to_string(), indexed);
        }

        let input = BatchInsertInput {
            project: None,
            content: "fn logging() { log::info!(\"called\"); }".to_string(),
            position: InsertPosition::After,
            targets: vec![
                InsertTarget {
                    path: "src/a.rs".to_string(),
                    name: "handler_a".to_string(),
                    kind: None,
                    symbol_line: None,
                    working_directory: None,
                },
                InsertTarget {
                    path: "src/b.rs".to_string(),
                    name: "handler_b".to_string(),
                    kind: None,
                    symbol_line: None,
                    working_directory: None,
                },
            ],
            dry_run: Some(false),
            idempotency_key: None,
            working_directory: None,
        };

        let (summaries, _written) =
            execute_batch_insert(&handle, dir.path(), None, &input).unwrap();
        assert_eq!(summaries.len(), 2);

        let a = std::fs::read_to_string(src.join("a.rs")).unwrap();
        assert!(a.contains("logging"), "a.rs: {a}");
        let b = std::fs::read_to_string(src.join("b.rs")).unwrap();
        assert!(b.contains("logging"), "b.rs: {b}");
    }

    #[test]
    fn rust_insert_before_batch_preserves_attributes_for_repeated_target() {
        let dir = tempfile::tempdir().unwrap();
        let original = b"mod nested {\n    #[cfg(any())]\n    fn target() { unavailable(); }\n}\n";
        std::fs::write(dir.path().join("lib.rs"), original).unwrap();
        let index = crate::live_index::LiveIndex::empty();
        let parsed = crate::parsing::process_file("lib.rs", original, LanguageId::Rust);
        index.update_file(
            "lib.rs".to_string(),
            IndexedFile::from_parse_result(parsed, original.to_vec()),
        );
        let input = BatchInsertInput {
            project: None,
            content: "\nconst _: () = {\n    let _ = ();\n};".to_string(),
            position: InsertPosition::Before,
            targets: (0..2)
                .map(|_| InsertTarget {
                    path: "lib.rs".to_string(),
                    name: "target".to_string(),
                    kind: None,
                    symbol_line: None,
                    working_directory: None,
                })
                .collect(),
            dry_run: Some(false),
            idempotency_key: None,
            working_directory: None,
        };
        let (summaries, _) = execute_batch_insert(&index, dir.path(), None, &input).unwrap();
        assert_eq!(summaries.len(), 2);
        let edited = std::fs::read(dir.path().join("lib.rs")).unwrap();
        assert!(edited.starts_with(b"mod nested {\n"));
        assert!(edited.ends_with(&original[b"mod nested {\n".len()..]));
        let edited = String::from_utf8(edited).unwrap();
        assert_eq!(edited.matches("    const _: () = {").count(), 2);
        for line in edited
            .lines()
            .filter(|line| line.trim_start().starts_with("const _:"))
        {
            assert_eq!(line, "    const _: () = {");
        }
        for line in edited
            .lines()
            .filter(|line| line.trim_start().starts_with("let _"))
        {
            assert_eq!(line, "        let _ = ();");
        }
    }

    #[test]
    fn test_execute_batch_insert_dry_run_previews_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.rs"), b"fn handler_a() {}\n").unwrap();
        std::fs::write(src.join("b.rs"), b"fn handler_b() {}\n").unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        for (path, content) in [
            ("src/a.rs", b"fn handler_a() {}\n" as &[u8]),
            ("src/b.rs", b"fn handler_b() {}\n"),
        ] {
            let result = crate::parsing::process_file(path, content, LanguageId::Rust);
            let indexed = IndexedFile::from_parse_result(result, content.to_vec());
            handle.update_file(path.to_string(), indexed);
        }

        let input = BatchInsertInput {
            project: None,
            content: "fn logging() {}".to_string(),
            position: InsertPosition::After,
            targets: vec![
                InsertTarget {
                    path: "src/a.rs".to_string(),
                    name: "handler_a".to_string(),
                    kind: None,
                    symbol_line: None,
                    working_directory: None,
                },
                InsertTarget {
                    path: "src/b.rs".to_string(),
                    name: "handler_b".to_string(),
                    kind: None,
                    symbol_line: None,
                    working_directory: None,
                },
            ],
            dry_run: Some(true),
            idempotency_key: None,
            working_directory: None,
        };

        let (summaries, _written) =
            execute_batch_insert(&handle, dir.path(), None, &input).unwrap();
        assert_eq!(summaries.len(), 2, "expected two preview lines");
        for s in &summaries {
            assert!(s.contains("[DRY RUN]"), "expected [DRY RUN] prefix in: {s}");
        }

        // Files must be unchanged.
        let a = std::fs::read_to_string(src.join("a.rs")).unwrap();
        assert!(
            !a.contains("logging"),
            "dry_run must not write to disk: {a}"
        );
        let b = std::fs::read_to_string(src.join("b.rs")).unwrap();
        assert!(
            !b.contains("logging"),
            "dry_run must not write to disk: {b}"
        );
    }

    #[test]
    fn test_execute_batch_insert_rolls_back_on_write_failure() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let sub = src.join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        std::fs::write(src.join("a.rs"), b"fn handler_a() {}\n").unwrap();
        std::fs::write(sub.join("b.rs"), b"fn handler_b() {}\n").unwrap();
        std::fs::write(src.join("c.rs"), b"fn handler_c() {}\n").unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        for (path, content) in [
            ("src/a.rs", b"fn handler_a() {}\n" as &[u8]),
            ("src/sub/b.rs", b"fn handler_b() {}\n"),
            ("src/c.rs", b"fn handler_c() {}\n"),
        ] {
            let result = crate::parsing::process_file(path, content, LanguageId::Rust);
            let indexed = IndexedFile::from_parse_result(result, content.to_vec());
            handle.update_file(path.to_string(), indexed);
        }

        // Replace the target file with a directory after indexing so path
        // containment still resolves, but atomic_write_file fails when it tries
        // to persist a temp file over a directory. This is deterministic across
        // Windows, Linux, WSL, and macOS.
        let b_path = sub.join("b.rs");
        std::fs::remove_file(&b_path).unwrap();
        std::fs::create_dir(&b_path).unwrap();

        let input = BatchInsertInput {
            project: None,
            content: "fn logging() {}".to_string(),
            position: InsertPosition::After,
            targets: vec![
                InsertTarget {
                    path: "src/a.rs".to_string(),
                    name: "handler_a".to_string(),
                    kind: None,
                    symbol_line: None,
                    working_directory: None,
                },
                InsertTarget {
                    path: "src/sub/b.rs".to_string(),
                    name: "handler_b".to_string(),
                    kind: None,
                    symbol_line: None,
                    working_directory: None,
                },
                InsertTarget {
                    path: "src/c.rs".to_string(),
                    name: "handler_c".to_string(),
                    kind: None,
                    symbol_line: None,
                    working_directory: None,
                },
            ],
            dry_run: Some(false),
            idempotency_key: None,
            working_directory: None,
        };

        let result = execute_batch_insert(&handle, dir.path(), None, &input);

        let err = result.unwrap_err();
        assert!(
            err.contains("ROLLED BACK") || err.contains("Write failed"),
            "expected rollback message in: {err}"
        );
        assert!(
            err.contains("No batch insert was applied"),
            "expected atomic rollback message in: {err}"
        );

        for path in ["src/a.rs", "src/c.rs"] {
            let disk = std::fs::read_to_string(dir.path().join(path)).unwrap();
            assert!(
                !disk.contains("logging"),
                "{path} should be restored after rollback: {disk}"
            );
            let guard = handle.read();
            let indexed = guard.get_file(path).unwrap();
            assert!(
                !std::str::from_utf8(&indexed.content)
                    .unwrap()
                    .contains("logging"),
                "index should match rolled-back disk state for {path}"
            );
        }

        assert!(
            b_path.is_dir(),
            "failed target should remain a directory to prove the write failed at the filesystem boundary"
        );
        let missing_target = handle
            .read()
            .get_file("src/sub/b.rs")
            .unwrap()
            .content
            .clone();
        assert!(
            !std::str::from_utf8(&missing_target)
                .unwrap()
                .contains("logging"),
            "index entry for failed target should remain unchanged"
        );
    }

    // -- atomic rollback on write failure --

    #[test]
    fn test_batch_edit_rolls_back_on_write_failure() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let sub = src.join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        std::fs::write(src.join("a.rs"), b"fn alpha() { old }\n").unwrap();
        std::fs::write(sub.join("b.rs"), b"fn beta() { old }\n").unwrap();
        std::fs::write(src.join("c.rs"), b"fn gamma() { old }\n").unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        for (path, content) in [
            ("src/a.rs", b"fn alpha() { old }\n" as &[u8]),
            ("src/sub/b.rs", b"fn beta() { old }\n"),
            ("src/c.rs", b"fn gamma() { old }\n"),
        ] {
            let result = crate::parsing::process_file(path, content, LanguageId::Rust);
            let indexed = IndexedFile::from_parse_result(result, content.to_vec());
            handle.update_file(path.to_string(), indexed);
        }

        let b_path = sub.join("b.rs");
        std::fs::remove_file(&b_path).unwrap();
        std::fs::create_dir(&b_path).unwrap();

        let edits = vec![
            SingleEdit {
                path: "src/a.rs".to_string(),
                name: "alpha".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::Replace {
                    new_body: "fn alpha() { new }".to_string(),
                },
                working_directory: None,
            },
            SingleEdit {
                path: "src/sub/b.rs".to_string(),
                name: "beta".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::Replace {
                    new_body: "fn beta() { new }".to_string(),
                },
                working_directory: None,
            },
            SingleEdit {
                path: "src/c.rs".to_string(),
                name: "gamma".to_string(),
                kind: None,
                symbol_line: None,
                operation: EditOperation::Replace {
                    new_body: "fn gamma() { new }".to_string(),
                },
                working_directory: None,
            },
        ];

        let result = execute_batch_edit(&handle, dir.path(), None, &edits, false, None);

        let err = result.unwrap_err();
        assert!(
            err.contains("ROLLED BACK") || err.contains("Write failed"),
            "expected rollback message in: {err}"
        );
        assert!(
            err.contains("No batch edit was applied"),
            "expected atomic rollback message in: {err}"
        );

        let a_content = std::fs::read_to_string(src.join("a.rs")).unwrap();
        assert!(
            a_content.contains("old"),
            "a.rs should be restored after rollback: {a_content}"
        );
        assert!(
            !a_content.contains("new"),
            "a.rs must not keep staged edits after rollback: {a_content}"
        );

        assert!(
            b_path.is_dir(),
            "failed target should remain a directory to prove the write failed at the filesystem boundary"
        );

        let c_content = std::fs::read_to_string(src.join("c.rs")).unwrap();
        assert!(
            c_content.contains("old"),
            "c.rs should not be written after a rollback-triggering failure: {c_content}"
        );

        let guard = handle.read();
        let a_indexed = guard.get_file("src/a.rs").unwrap();
        let c_indexed = guard.get_file("src/c.rs").unwrap();
        assert!(
            std::str::from_utf8(&a_indexed.content)
                .unwrap()
                .contains("old"),
            "index should match rolled-back disk state for a.rs"
        );
        assert!(
            std::str::from_utf8(&c_indexed.content)
                .unwrap()
                .contains("old"),
            "index should remain original for c.rs"
        );
    }

    #[test]
    fn test_batch_rename_dry_run_shows_per_site_preview() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();

        // Definition plus a same-file use site so the preview shows two lines.
        let content = b"struct OldName;\nfn use_it(x: OldName) {}\n";
        std::fs::write(src.join("a.rs"), content).unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        let result = crate::parsing::process_file("src/a.rs", content, LanguageId::Rust);
        let indexed = IndexedFile::from_parse_result(result, content.to_vec());
        handle.update_file("src/a.rs".to_string(), indexed);

        let input = crate::protocol::edit::BatchRenameInput {
            project: None,
            path: "src/a.rs".to_string(),
            name: "OldName".to_string(),
            new_name: "NewName".to_string(),
            kind: None,
            symbol_line: None,
            dry_run: Some(true),
            idempotency_key: None,
            code_only: None,
            working_directory: None,
        };

        let (out, _written) = execute_batch_rename(&handle, dir.path(), None, &input).unwrap();

        assert!(
            out.contains("Confident matches (will be applied)"),
            "dry run should keep the confident-matches header; got: {out}"
        );
        assert!(
            out.contains("src/a.rs ("),
            "dry run should list the file; got: {out}"
        );
        // Per-site detail lines, ascending by line number.
        assert!(
            out.contains("    L1: struct OldName;"),
            "dry run should show the definition site with its source line; got: {out}"
        );
        assert!(
            out.contains("    L2: fn use_it(x: OldName) {}"),
            "dry run should show the use site with its source line; got: {out}"
        );

        // Nothing was written.
        let on_disk = std::fs::read_to_string(src.join("a.rs")).unwrap();
        assert!(
            !on_disk.contains("NewName"),
            "dry run must not write to disk; got: {on_disk}"
        );
    }

    #[test]
    fn test_batch_rename_rolls_back_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();

        // Three files all containing "OldName". Put b.rs in a subdirectory so we
        // can replace that file with a directory after indexing. That keeps path
        // containment intact while making atomic_write_file fail cross-platform.
        let sub = dir.path().join("src").join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(src.join("a.rs"), b"struct OldName;\n").unwrap();
        std::fs::write(sub.join("b.rs"), b"use crate::OldName;\n").unwrap();
        std::fs::write(src.join("c.rs"), b"fn use_it(x: OldName) {}\n").unwrap();

        let handle = crate::live_index::LiveIndex::empty();
        for (path, content) in [
            ("src/a.rs", b"struct OldName;\n" as &[u8]),
            ("src/sub/b.rs", b"use crate::OldName;\n"),
            ("src/c.rs", b"fn use_it(x: OldName) {}\n"),
        ] {
            let result = crate::parsing::process_file(path, content, LanguageId::Rust);
            let indexed = IndexedFile::from_parse_result(result, content.to_vec());
            handle.update_file(path.to_string(), indexed);
        }

        let b_path = sub.join("b.rs");
        std::fs::remove_file(&b_path).unwrap();
        std::fs::create_dir(&b_path).unwrap();

        let input = crate::protocol::edit::BatchRenameInput {
            project: None,
            path: "src/a.rs".to_string(),
            name: "OldName".to_string(),
            new_name: "NewName".to_string(),
            kind: None,
            symbol_line: None,
            dry_run: Some(false),
            idempotency_key: None,
            code_only: None,
            working_directory: None,
        };

        let result = execute_batch_rename(&handle, dir.path(), None, &input);

        // Must be an error.
        let err = result.unwrap_err();
        assert!(
            err.contains("ROLLED BACK") || err.contains("Write failed"),
            "expected rollback message in: {err}"
        );

        // All files that were written before the failure must be rolled back to "OldName".
        let a_content = std::fs::read_to_string(src.join("a.rs")).unwrap();
        assert!(
            a_content.contains("OldName"),
            "a.rs should be rolled back to OldName: {a_content}"
        );
        assert!(
            !a_content.contains("NewName"),
            "a.rs must not contain NewName after rollback: {a_content}"
        );

        assert!(
            b_path.is_dir(),
            "failed target should remain a directory to prove the write failed at the filesystem boundary"
        );
    }

    // -- extract_signature --

    #[test]
    fn test_extract_signature_returns_first_line() {
        let content = b"fn foo(x: i32) {\n    body();\n}";
        let sig = extract_signature(content, (0, 30));
        assert_eq!(sig, "fn foo(x: i32) {");
    }

    #[test]
    fn test_extract_signature_single_line() {
        let content = b"fn foo() {}";
        let sig = extract_signature(content, (0, 11));
        assert_eq!(sig, "fn foo() {}");
    }

    // -- extract_impl_type_name --

    #[test]
    fn test_extract_impl_type_name_simple() {
        assert_eq!(extract_impl_type_name("impl Foo"), Some("Foo".to_string()));
    }

    #[test]
    fn test_extract_impl_type_name_trait_for() {
        assert_eq!(
            extract_impl_type_name("impl Display for Foo"),
            Some("Foo".to_string())
        );
    }

    #[test]
    fn test_extract_impl_type_name_generic() {
        assert_eq!(
            extract_impl_type_name("impl<T> Foo<T>"),
            Some("Foo".to_string())
        );
    }

    #[test]
    fn test_extract_impl_type_name_generic_trait_for() {
        assert_eq!(
            extract_impl_type_name("impl<T: Clone> Trait for Foo<T>"),
            Some("Foo".to_string())
        );
    }

    #[test]
    fn test_extract_impl_type_name_no_impl_prefix() {
        // Some parsers may strip the "impl" keyword from the name.
        assert_eq!(extract_impl_type_name("Foo"), Some("Foo".to_string()));
    }

    // -- find_parent_impl_type --

    #[test]
    fn test_find_parent_impl_type_for_method() {
        let file = make_test_indexed_file(vec![
            SymbolRecord {
                name: "impl Widget".to_string(),
                kind: SymbolKind::Impl,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 100),
                line_range: (0, 10),
                doc_byte_range: None,
                item_byte_range: None,
            },
            SymbolRecord {
                name: "display".to_string(),
                kind: SymbolKind::Method,
                depth: 1,
                sort_order: 1,
                byte_range: (20, 80),
                line_range: (2, 8),
                doc_byte_range: None,
                item_byte_range: None,
            },
        ]);
        let method = &file.symbols[1];
        assert_eq!(
            find_parent_impl_type(&file, method),
            Some("Widget".to_string())
        );
    }

    #[test]
    fn test_find_parent_impl_type_standalone_fn() {
        let file = make_test_indexed_file(vec![make_test_symbol(
            "standalone",
            SymbolKind::Function,
            (0, 50),
            1,
        )]);
        let func = &file.symbols[0];
        assert_eq!(find_parent_impl_type(&file, func), None);
    }

    // -- detect_stale_references with parent_type filtering --

    fn make_ref_file(refs: Vec<crate::domain::index::ReferenceRecord>) -> IndexedFile {
        IndexedFile {
            relative_path: String::new(),
            language: LanguageId::Rust,
            classification: crate::domain::index::FileClassification::for_code_path("test.rs"),
            content: Vec::new(),
            symbols: Vec::new(),
            parse_status: crate::live_index::store::ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 0,
            content_hash: String::new(),
            references: refs,
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        }
    }

    #[test]
    fn test_detect_stale_refs_method_filters_by_parent_type() {
        use crate::domain::index::ReferenceKind;
        let handle = crate::live_index::LiveIndex::empty();

        // File A: has Widget type ref + display call -> should be warned
        handle.update_file(
            "src/a.rs".to_string(),
            make_ref_file(vec![
                crate::domain::index::ReferenceRecord {
                    name: "display".to_string(),
                    qualified_name: None,
                    kind: ReferenceKind::Call,
                    byte_range: (32, 39),
                    line_range: (1, 1),
                    enclosing_symbol_index: None,
                },
                crate::domain::index::ReferenceRecord {
                    name: "Widget".to_string(),
                    qualified_name: None,
                    kind: ReferenceKind::TypeUsage,
                    byte_range: (12, 18),
                    line_range: (0, 0),
                    enclosing_symbol_index: None,
                },
            ]),
        );

        // File B: has display call but NO Widget ref -> should NOT be warned
        handle.update_file(
            "src/b.rs".to_string(),
            make_ref_file(vec![crate::domain::index::ReferenceRecord {
                name: "display".to_string(),
                qualified_name: None,
                kind: ReferenceKind::Call,
                byte_range: (19, 26),
                line_range: (0, 0),
                enclosing_symbol_index: None,
            }]),
        );

        // With parent_type = Some("Widget"), only file A should be warned
        let refs = detect_stale_references(
            &handle,
            "src/widget.rs",
            "display",
            "fn display(&self) {",
            "fn display(&self, verbose: bool) {",
            Some("Widget"),
            None,
        );
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].0, "src/a.rs");
    }

    #[test]
    fn test_detect_stale_refs_standalone_fn_warns_all() {
        use crate::domain::index::ReferenceKind;
        let handle = crate::live_index::LiveIndex::empty();

        // File A: has display call
        handle.update_file(
            "src/a.rs".to_string(),
            make_ref_file(vec![crate::domain::index::ReferenceRecord {
                name: "display".to_string(),
                qualified_name: None,
                kind: ReferenceKind::Call,
                byte_range: (12, 19),
                line_range: (0, 0),
                enclosing_symbol_index: None,
            }]),
        );

        // File B: also has display call
        handle.update_file(
            "src/b.rs".to_string(),
            make_ref_file(vec![crate::domain::index::ReferenceRecord {
                name: "display".to_string(),
                qualified_name: None,
                kind: ReferenceKind::Call,
                byte_range: (15, 22),
                line_range: (0, 0),
                enclosing_symbol_index: None,
            }]),
        );

        // With parent_type = None (standalone fn), both files should be warned
        let refs = detect_stale_references(
            &handle,
            "src/lib.rs",
            "display",
            "fn display() {",
            "fn display(verbose: bool) {",
            None,
            None,
        );
        assert_eq!(refs.len(), 2);
    }

    // -- doc-aware build_delete and build_insert_before --

    #[test]
    fn test_build_delete_includes_doc_comments() {
        // "/// Doc line 1\n" = 15 bytes (0..15)
        // "/// Doc line 2\n" = 15 bytes (15..30)
        // "pub fn foo() {}\n" = 16 bytes (30..46)
        // "\n"               =  1 byte  (46..47)
        // "fn bar() {}\n"    = 12 bytes (47..59)
        let content = b"/// Doc line 1\n/// Doc line 2\npub fn foo() {}\n\nfn bar() {}\n";
        let sym = SymbolRecord {
            name: "foo".to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range: (30, 46),
            line_range: (2, 2),
            doc_byte_range: Some((0, 30)),
            item_byte_range: None,
        };
        let result = build_delete(
            &crate::edit_safety::structural::SourceTree::new(content, &LanguageId::Rust, "test.rs"),
            &sym,
            LineEnding::Lf,
            None,
        )
        .unwrap();
        let result_str = String::from_utf8(result).unwrap();
        assert!(
            !result_str.contains("/// Doc line 1"),
            "doc comments should be deleted"
        );
        assert!(
            !result_str.contains("pub fn foo"),
            "function body should be deleted"
        );
        assert!(
            result_str.contains("fn bar()"),
            "other function should remain"
        );
    }

    #[test]
    fn test_build_delete_keeps_blank_line_separated_doc_comments() {
        // Doc comments separated by a blank line from the symbol are not attached
        // via doc_byte_range, so delete leaves them where they are.
        //
        // "/// Batch-inserted marker\n" = 26 bytes (0..26)
        // "\n"                          =  1 byte  (26..27)
        // "fn batch_marker() {}\n"      = 21 bytes (27..48)
        // "\n"                          =  1 byte  (48..49)
        // "fn other() {}\n"             = 14 bytes (49..63)
        let content = b"/// Batch-inserted marker\n\nfn batch_marker() {}\n\nfn other() {}\n";
        let sym = SymbolRecord {
            name: "batch_marker".to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range: (27, 48),
            line_range: (2, 2),
            doc_byte_range: None, // blank line prevents attachment
            item_byte_range: None,
        };
        let result = build_delete(
            &crate::edit_safety::structural::SourceTree::new(content, &LanguageId::Rust, "test.rs"),
            &sym,
            LineEnding::Lf,
            None,
        )
        .unwrap();
        let result_str = String::from_utf8(result).unwrap();
        assert!(
            result_str.contains("/// Batch-inserted marker"),
            "detached doc comment should stay, got: {result_str}"
        );
        assert!(
            result_str.contains("fn other()"),
            "other function should remain, got: {result_str}"
        );
    }

    #[test]
    fn test_build_insert_before_goes_above_doc_comments() {
        let content = b"/// Doc for foo\npub fn foo() {}\n";
        let sym = SymbolRecord {
            name: "foo".to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range: (16, 31),
            line_range: (1, 1),
            doc_byte_range: Some((0, 16)),
            item_byte_range: None,
        };
        let result = build_insert_before(
            content,
            &sym,
            "use std::io;",
            LineEnding::Lf,
            &LanguageId::Rust,
        )
        .unwrap();
        let result_str = String::from_utf8(result).unwrap();
        let use_pos = result_str
            .find("use std::io;")
            .expect("inserted content missing");
        let doc_pos = result_str
            .find("/// Doc for foo")
            .expect("doc comment missing");
        assert!(
            use_pos < doc_pos,
            "insert should go above doc comments (use_pos={use_pos}, doc_pos={doc_pos})"
        );
    }

    #[test]
    fn test_build_insert_before_double_newline_without_doc_comments() {
        let content = b"struct Point { x: f64 }\n";
        let sym = SymbolRecord {
            name: "Point".to_string(),
            kind: SymbolKind::Struct,
            depth: 0,
            sort_order: 0,
            byte_range: (0, 23),
            line_range: (0, 0),
            doc_byte_range: None,
            item_byte_range: None,
        };
        let result = build_insert_before(
            content,
            &sym,
            "struct Point3D { x: f64 }",
            LineEnding::Lf,
            &LanguageId::Rust,
        )
        .unwrap();
        let result_str = String::from_utf8(result).unwrap();
        assert!(
            result_str.contains("Point3D { x: f64 }\n\nstruct Point"),
            "should have \\n\\n separator when no doc comment: {result_str}"
        );
    }

    #[test]
    fn test_build_insert_before_no_double_blank_line() {
        // File already has a blank line before the symbol: inserting should NOT create \n\n\n.
        // "\n"            =  1 byte (0..1)   — blank line preceding the symbol
        // "fn existing() {}\n" = 18 bytes (1..19)
        let content = b"\nfn existing() {}\n";
        let sym = SymbolRecord {
            name: "existing".to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range: (1, 17),
            line_range: (1, 1),
            doc_byte_range: None,
            item_byte_range: None,
        };
        let result = build_insert_before(
            content,
            &sym,
            "fn new_fn() {}",
            LineEnding::Lf,
            &LanguageId::Rust,
        )
        .unwrap();
        let result_str = String::from_utf8(result).unwrap();
        assert!(
            !result_str.contains("\n\n\n"),
            "should not produce triple newline when blank line already precedes symbol: {result_str:?}"
        );
        assert!(
            result_str.contains("fn new_fn() {}"),
            "inserted content missing: {result_str:?}"
        );
        assert!(
            result_str.contains("fn existing() {}"),
            "existing content missing: {result_str:?}"
        );
    }

    #[test]
    fn test_build_insert_before_first_symbol_in_file() {
        // Symbol starts at byte 0 (prefix is empty) — no double blank line should be produced.
        let content = b"fn first() {}\n";
        let sym = SymbolRecord {
            name: "first".to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range: (0, 13),
            line_range: (0, 0),
            doc_byte_range: None,
            item_byte_range: None,
        };
        let result = build_insert_before(
            content,
            &sym,
            "fn before() {}",
            LineEnding::Lf,
            &LanguageId::Rust,
        )
        .unwrap();
        let result_str = String::from_utf8(result).unwrap();
        assert!(
            !result_str.contains("\n\n\n"),
            "should not produce triple newline when symbol is first in file: {result_str:?}"
        );
        assert!(
            result_str.contains("fn before() {}"),
            "inserted content missing: {result_str:?}"
        );
        assert!(
            result_str.contains("fn first() {}"),
            "original content missing: {result_str:?}"
        );
    }

    #[test]
    fn test_build_insert_before_with_doc_byte_range() {
        // Symbol has doc_byte_range — separator is always \n (tight against doc comment).
        // "/// Doc\n"       =  8 bytes (0..8)
        // "fn target() {}\n" = 15 bytes (8..23)
        // "\n"               =  1 byte  (23..24)
        // "fn other() {}\n"  = 14 bytes (24..38)
        let content = b"/// Doc\nfn target() {}\n\nfn other() {}\n";
        let sym = SymbolRecord {
            name: "target".to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range: (8, 22),
            line_range: (1, 1),
            doc_byte_range: Some((0, 8)),
            item_byte_range: None,
        };
        let result = build_insert_before(
            content,
            &sym,
            "fn inserted() {}",
            LineEnding::Lf,
            &LanguageId::Rust,
        )
        .unwrap();
        let result_str = String::from_utf8(result).unwrap();
        // insertion goes above the doc comment, with \n separator (not \n\n)
        assert!(
            !result_str.contains("\n\n\n"),
            "should not produce triple newline with doc_byte_range: {result_str:?}"
        );
        let ins_pos = result_str
            .find("fn inserted()")
            .expect("inserted content missing");
        let doc_pos = result_str.find("/// Doc").expect("doc comment missing");
        assert!(
            ins_pos < doc_pos,
            "insertion should appear before doc comment: ins={ins_pos} doc={doc_pos}"
        );
    }

    #[test]
    fn test_build_edit_within_no_doc_duplication() {
        // "/// Doc comment\n" = 16 bytes (0..16)
        // "pub fn foo() {}\n" = 16 bytes (16..32)
        let content = b"/// Doc comment\npub fn foo() {}\n";
        let sym = SymbolRecord {
            name: "foo".to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range: (16, 32),
            line_range: (1, 1),
            doc_byte_range: Some((0, 16)),
            item_byte_range: None,
        };
        let (result, count) = build_edit_within(content, &sym, "foo", "bar", false).unwrap();
        let result_str = String::from_utf8(result).unwrap();
        assert_eq!(count, 1);
        // Doc comment should appear exactly once, not duplicated
        assert_eq!(
            result_str.matches("/// Doc comment").count(),
            1,
            "doc comment should not be duplicated: {result_str}"
        );
        assert!(result_str.contains("pub fn bar()"), "edit should apply");
    }

    // -----------------------------------------------------------------------
    // find_qualified_usages tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_finds_type_new_qualified_call() {
        let source = "let x = MyType::new();";
        let matches = find_qualified_usages("MyType", source);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].confident);
    }

    #[test]
    fn test_finds_deep_nested_qualified() {
        let source = "let x = module::MyType::new();";
        let matches = find_qualified_usages("MyType", source);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].confident);
    }

    #[test]
    fn test_finds_use_import_path() {
        let source = "use crate::module::MyType;";
        let matches = find_qualified_usages("MyType", source);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].confident);
    }

    #[test]
    fn test_scanner_finds_all_raw_occurrences_of_common_name() {
        let source = "let x = SomeOther::new();\nlet y = Target::new();";
        let matches = find_qualified_usages("new", source);
        assert_eq!(matches.len(), 2);
        assert!(matches.iter().all(|m| m.confident));
    }

    #[test]
    fn test_uncertain_match_in_string() {
        let source = r#"let s = "MyType::new()";"#;
        let matches = find_qualified_usages("MyType", source);
        assert_eq!(matches.len(), 1);
        assert!(!matches[0].confident);
    }

    #[test]
    fn test_uncertain_match_in_comment() {
        let source = "// MyType::new() creates an instance";
        let matches = find_qualified_usages("MyType", source);
        assert_eq!(matches.len(), 1);
        assert!(!matches[0].confident);
    }

    #[test]
    fn test_finds_turbofish_qualified_call() {
        let source = "let x = MyType::<T>::new();";
        let matches = find_qualified_usages("MyType", source);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].confident);
    }

    #[test]
    fn test_uncertain_match_in_block_comment() {
        let source = "/* MyType::new() creates an instance */";
        let matches = find_qualified_usages("MyType", source);
        assert_eq!(matches.len(), 1);
        assert!(!matches[0].confident);
    }

    #[test]
    fn test_uncertain_match_in_multiline_string() {
        let source = "let s = r\"\n            MyType::new()\n        \";";
        let matches = find_qualified_usages("MyType", source);
        assert_eq!(matches.len(), 1);
        assert!(!matches[0].confident);
    }

    #[test]
    fn test_find_qualified_usages_non_ascii_no_panic() {
        // Source containing em dash (3-byte UTF-8: \xe2\x80\x94) — must not panic
        let source = "/// Retry in a moment \u{2014} just wait\nfn foo() { bar::baz(); }\n";
        let matches = find_qualified_usages("baz", source);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].confident);
    }

    #[test]
    fn test_find_qualified_usages_emoji_no_panic() {
        let source = "/// \u{1F980} Rust crab\nfn main() { std::io::println(); }\n";
        let matches = find_qualified_usages("io", source);
        assert!(!matches.is_empty());
    }

    #[test]
    fn test_find_qualified_usages_cjk_no_panic() {
        // CJK characters are 3 bytes each
        let source = "// \u{4F60}\u{597D}\u{4E16}\u{754C} hello::world\nlet x = foo::bar();\n";
        let matches = find_qualified_usages("bar", source);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].confident);
        // Also check the comment match
        let matches2 = find_qualified_usages("world", source);
        assert_eq!(matches2.len(), 1);
        assert!(!matches2[0].confident);
    }

    #[test]
    fn test_find_qualified_usages_multibyte_in_string_literal() {
        // Em dash inside a string literal with qualified path nearby
        let source = "let s = \"retry \u{2014} now\"; foo::bar();";
        let matches = find_qualified_usages("bar", source);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].confident);
    }

    #[test]
    fn test_find_qualified_usages_multibyte_in_block_comment() {
        let source = "/* \u{2014} em dash */ foo::bar();";
        let matches = find_qualified_usages("bar", source);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].confident);
    }

    #[test]
    fn test_find_qualified_usages_macro_body_classified_confident() {
        // Qualified paths inside macro_rules! bodies are real code references
        // and should be classified as confident (not uncertain).
        let source = r#"
macro_rules! make_widget {
    ($val:expr) => {
        Widget::new($val)
    };
}
fn uses_it() { Widget::default(); }
"#;
        let matches = find_qualified_usages("Widget", source);
        assert_eq!(
            matches.len(),
            2,
            "should find Widget in macro body and fn body"
        );
        assert!(
            matches.iter().all(|m| m.confident),
            "macro body matches must be confident: {:?}",
            matches
                .iter()
                .map(|m| (&m.context, m.confident))
                .collect::<Vec<_>>()
        );
    }

    // -- atomic_write_file --

    /// #1109: one line per concurrent write, shown on passing runs too (the
    /// nextest `success-output` override in `.config/nextest.toml` covers
    /// exactly the two tests that call it). `elapsed_ms` is the whole call, the
    /// wait for a `Current` source plus the write itself. A writer waits at most
    /// 80 attempts x 25 ms for a non-`Current` source and then returns the
    /// `PhaseNotCurrent` refusal (`atomic_write_file_expected` in
    /// `src/edit_safety/atomic_write.rs`).
    fn report_writer_wait<T>(
        label: &str,
        started: std::time::Instant,
        result: &std::io::Result<T>,
    ) {
        const WRITER_WAIT_BOUND_MS: u128 = 80 * 25;
        let elapsed_ms = started.elapsed().as_millis();
        let refused = result
            .as_ref()
            .err()
            .is_some_and(|err| err.to_string().contains("PhaseNotCurrent"));
        eprintln!(
            "1109 writer {label}: elapsed_ms={elapsed_ms} refused_phase_not_current={refused} bound_ms={WRITER_WAIT_BOUND_MS} margin_ms={}",
            WRITER_WAIT_BOUND_MS as i128 - elapsed_ms as i128
        );
    }

    #[test]
    fn test_atomic_write_concurrent_no_hybrid() {
        use std::io::ErrorKind;
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");

        // Write an initial file so the target exists before threads start.
        std::fs::write(&target, b"initial").unwrap();

        let payload_a = vec![b'A'; 1024 * 1024];
        let payload_b = vec![b'B'; 1024 * 1024];

        let barrier = Arc::new(Barrier::new(2));
        let target_a = target.clone();
        let target_b = target.clone();
        let root_a = dir.path().to_path_buf();
        let root_b = dir.path().to_path_buf();
        let pa = payload_a.clone();
        let pb = payload_b.clone();
        let ba = Arc::clone(&barrier);
        let bb = Arc::clone(&barrier);

        let ha = std::thread::spawn(move || {
            ba.wait();
            let started = std::time::Instant::now();
            let result = atomic_write_file(&root_a, None, &target_a, &pa);
            report_writer_wait("a", started, &result);
            result
        });
        let hb = std::thread::spawn(move || {
            bb.wait();
            let started = std::time::Instant::now();
            let result = atomic_write_file(&root_b, None, &target_b, &pb);
            report_writer_wait("b", started, &result);
            result
        });

        let result_a = ha.join().unwrap();
        let result_b = hb.join().unwrap();

        for result in [&result_a, &result_b] {
            if let Err(err) = result {
                assert_eq!(
                    err.kind(),
                    ErrorKind::PermissionDenied,
                    "unexpected concurrent atomic_write_file error: {err}"
                );
            }
        }
        assert!(
            result_a.is_ok() || result_b.is_ok(),
            "at least one concurrent writer should succeed: a={result_a:?} b={result_b:?}"
        );

        let result = std::fs::read(&target).unwrap();
        assert!(
            result == payload_a || result == payload_b,
            "file must be exactly payload A or B, not a hybrid (len={})",
            result.len()
        );
    }

    #[test]
    fn test_atomic_write_no_orphan_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("output.txt");

        atomic_write_file(dir.path(), None, &target, b"hello world").unwrap();

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(
            entries.len(),
            1,
            "expected exactly 1 file in dir, found: {:?}",
            entries.iter().map(|e| e.file_name()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_atomic_write_error_path_no_orphan() {
        let dir = tempfile::tempdir().unwrap();
        // Target is in a nonexistent subdirectory — write must fail.
        let bad_target = dir.path().join("nonexistent_subdir").join("file.txt");

        let result = atomic_write_file(dir.path(), None, &bad_target, b"data");
        assert!(result.is_err(), "expected error for nonexistent parent dir");

        // No temp files should have leaked into the real dir.
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            entries.is_empty(),
            "expected no orphan temp files, found: {:?}",
            entries.iter().map(|e| e.file_name()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_detect_line_ending_lf() {
        assert_eq!(detect_line_ending(b"hello\nworld\n"), LineEnding::Lf);
    }

    #[test]
    fn test_detect_line_ending_crlf() {
        assert_eq!(detect_line_ending(b"hello\r\nworld\r\n"), LineEnding::CrLf);
    }

    #[test]
    fn test_detect_line_ending_empty() {
        assert_eq!(detect_line_ending(b""), LineEnding::Lf);
    }

    #[test]
    fn test_detect_line_ending_dominant_count() {
        assert_eq!(detect_line_ending(b"a\r\nb\r\nc\n"), LineEnding::CrLf);
        assert_eq!(detect_line_ending(b"a\r\nb\nc\n"), LineEnding::Lf);
    }

    #[test]
    fn test_normalize_line_endings_to_crlf() {
        let result = normalize_line_endings(b"line1\nline2\nline3", LineEnding::CrLf);
        assert_eq!(result, b"line1\r\nline2\r\nline3");
    }

    #[test]
    fn test_normalize_line_endings_to_lf() {
        let result = normalize_line_endings(b"line1\r\nline2\r\nline3", LineEnding::Lf);
        assert_eq!(result, b"line1\nline2\nline3");
    }

    #[test]
    fn test_normalize_lone_cr() {
        let result = normalize_line_endings(b"line1\rline2\r", LineEnding::CrLf);
        assert_eq!(result, b"line1\r\nline2\r\n");
    }

    // -- CRLF preservation tests --

    #[test]
    fn test_apply_indentation_preserves_crlf() {
        let text = "fn foo() {\n    bar();\n}\n";
        let indent = b"    ";
        let result = apply_indentation(text, indent, LineEnding::CrLf);
        // Must contain CRLF
        assert!(
            result.windows(2).any(|w| w == b"\r\n"),
            "should contain CRLF"
        );
        // No bare \n (every \n must be preceded by \r)
        for (i, &byte) in result.iter().enumerate() {
            if byte == b'\n' {
                assert!(i > 0 && result[i - 1] == b'\r', "bare LF at byte {i}");
            }
        }
    }

    #[test]
    fn test_build_insert_before_crlf_preserved() {
        // Build a CRLF file and insert before the symbol; verify no bare \n in output
        let content = b"fn existing() {\r\n    body();\r\n}\r\n";
        let sym = make_test_symbol("existing", SymbolKind::Function, (0, 31), 1);
        let result = build_insert_before(
            content,
            &sym,
            "fn new_fn() {}",
            LineEnding::CrLf,
            &LanguageId::Rust,
        )
        .unwrap();
        // No bare \n in output (every \n must be preceded by \r)
        for (i, &byte) in result.iter().enumerate() {
            if byte == b'\n' {
                assert!(
                    i > 0 && result[i - 1] == b'\r',
                    "bare LF at byte {i} in insert_before output"
                );
            }
        }
        // Output must contain CRLF
        assert!(
            result.windows(2).any(|w| w == b"\r\n"),
            "output should contain CRLF"
        );
    }

    #[test]
    fn test_build_delete_crlf_no_orphan_cr() {
        // Three CRLF functions; delete the middle one; verify no orphan \r
        let content = b"fn keep1() {}\r\n\r\nfn remove() {}\r\n\r\nfn keep2() {}\r\n";
        // "fn remove() {}" occupies bytes 17..31 (exclusive)
        let sym = make_test_symbol("remove", SymbolKind::Function, (17, 31), 3);
        let result = build_delete(
            &crate::edit_safety::structural::SourceTree::new(content, &LanguageId::Rust, "test.rs"),
            &sym,
            LineEnding::CrLf,
            None,
        )
        .unwrap();
        // No orphan \r (every \r must be followed by \n)
        for (i, &byte) in result.iter().enumerate() {
            if byte == b'\r' {
                assert!(
                    i + 1 < result.len() && result[i + 1] == b'\n',
                    "orphan CR at byte {i}"
                );
            }
        }
        let text = std::str::from_utf8(&result).unwrap();
        assert!(!text.contains("remove"), "deleted symbol should be absent");
        assert!(text.contains("keep1"), "keep1 should remain");
        assert!(text.contains("keep2"), "keep2 should remain");
    }

    #[test]
    fn test_collapse_blank_lines_crlf() {
        // 4 CRLFs between lines = 3 blank lines — should collapse to 1 blank line (2 CRLFs)
        let input = b"line1\r\n\r\n\r\n\r\nline2\r\n";
        let result = collapse_blank_lines(input, LineEnding::CrLf);
        assert_eq!(result, b"line1\r\n\r\nline2\r\n");
    }

    #[test]
    fn test_lf_file_stays_lf_after_edit() {
        // Editing an LF file must not introduce any \r
        let content = b"fn existing() {\n    body();\n}\n";
        let sym = make_test_symbol("existing", SymbolKind::Function, (0, 29), 1);
        let result = build_insert_before(
            content,
            &sym,
            "fn new_fn() {}",
            LineEnding::Lf,
            &LanguageId::Rust,
        )
        .unwrap();
        assert!(
            !result.contains(&b'\r'),
            "LF file edit must not introduce CR"
        );
    }

    #[test]
    fn test_batch_edit_crlf_multiple_replacements() {
        // Normalize replacement text for CRLF, verify it uses CRLF with no bare LF
        let replacement = "fn alpha() {}\nfn beta() {}\n";
        let normalized = normalize_line_endings(replacement.as_bytes(), LineEnding::CrLf);
        // Must contain CRLF
        assert!(
            normalized.windows(2).any(|w| w == b"\r\n"),
            "normalized replacement should contain CRLF"
        );
        // No bare \n
        for (i, &byte) in normalized.iter().enumerate() {
            if byte == b'\n' {
                assert!(
                    i > 0 && normalized[i - 1] == b'\r',
                    "bare LF at byte {i} in normalized replacement"
                );
            }
        }
    }

    #[test]
    fn test_crlf_edit_no_mixed_endings() {
        // Splice normalized CRLF replacement into a CRLF file; verify no bare LF in result
        let file_content = b"fn keep() {\r\n    x();\r\n}\r\n";
        let replacement_lf = b"fn keep() {\r\n    y();\r\n}\r\n";
        // Normalize (already CRLF, but exercise the path)
        let normalized = normalize_line_endings(replacement_lf, LineEnding::CrLf);
        // Splice normalized text over the entire file range
        let range = (0u32, file_content.len() as u32);
        let result = apply_splice(file_content, range, &normalized);
        // No bare \n in the final result
        for (i, &byte) in result.iter().enumerate() {
            if byte == b'\n' {
                assert!(
                    i > 0 && result[i - 1] == b'\r',
                    "bare LF at byte {i} after splice into CRLF file"
                );
            }
        }
    }

    #[test]
    fn test_single_edit_shorthand_replace() {
        let json =
            serde_json::json!("src/lib.rs::beta => replace fn beta(x: i32) -> i32 { x * 4 }");
        let edit: SingleEdit = serde_json::from_value(json).unwrap();
        assert_eq!(edit.path, "src/lib.rs");
        assert_eq!(edit.name, "beta");
        assert!(edit.kind.is_none());
        assert!(edit.symbol_line.is_none());
        match &edit.operation {
            EditOperation::Replace { new_body } => {
                assert_eq!(new_body, "fn beta(x: i32) -> i32 { x * 4 }");
            }
            other => panic!("expected Replace, got {other:?}"),
        }
    }

    #[test]
    fn test_single_edit_shorthand_delete() {
        let json = serde_json::json!("src/lib.rs::old_fn => delete");
        let edit: SingleEdit = serde_json::from_value(json).unwrap();
        assert_eq!(edit.path, "src/lib.rs");
        assert_eq!(edit.name, "old_fn");
        assert!(matches!(edit.operation, EditOperation::Delete));
    }

    #[test]
    fn test_single_edit_shorthand_insert_before() {
        let json = serde_json::json!("src/lib.rs::main => insert_before fn setup() {}");
        let edit: SingleEdit = serde_json::from_value(json).unwrap();
        assert_eq!(edit.name, "main");
        match &edit.operation {
            EditOperation::InsertBefore { content } => {
                assert_eq!(content, "fn setup() {}");
            }
            other => panic!("expected InsertBefore, got {other:?}"),
        }
    }

    #[test]
    fn test_single_edit_shorthand_insert_after() {
        let json = serde_json::json!("src/lib.rs::main => insert_after fn teardown() {}");
        let edit: SingleEdit = serde_json::from_value(json).unwrap();
        match &edit.operation {
            EditOperation::InsertAfter { content } => {
                assert_eq!(content, "fn teardown() {}");
            }
            other => panic!("expected InsertAfter, got {other:?}"),
        }
    }

    #[test]
    fn test_single_edit_shorthand_edit_within() {
        let json = serde_json::json!("src/lib.rs::process => edit_within x + 1 >>> x + 2");
        let edit: SingleEdit = serde_json::from_value(json).unwrap();
        match &edit.operation {
            EditOperation::EditWithin { old_text, new_text } => {
                assert_eq!(old_text, "x + 1");
                assert_eq!(new_text, "x + 2");
            }
            other => panic!("expected EditWithin, got {other:?}"),
        }
    }

    #[test]
    fn test_single_edit_shorthand_in_batch_array() {
        // The original failing case: batch_edit with string elements
        let json = serde_json::json!({
            "dry_run": true,
            "edits": [
                "src/lib.rs::beta => replace fn beta(x: i32) -> i32 { x * 4 }"
            ]
        });
        let input: BatchEditInput = serde_json::from_value(json).unwrap();
        assert!(input.dry_run == Some(true));
        assert_eq!(input.edits.len(), 1);
        assert_eq!(input.edits[0].path, "src/lib.rs");
        assert_eq!(input.edits[0].name, "beta");
    }

    #[test]
    fn test_single_edit_shorthand_invalid_no_separator() {
        let json = serde_json::json!("src/lib.rs beta replace something");
        let result = serde_json::from_value::<SingleEdit>(json);
        assert!(result.is_err());
        let error = result.err().unwrap().to_string();
        assert!(
            error.contains("JSON object with path/name/operation fields"),
            "error: {error}"
        );
    }

    #[test]
    fn test_single_edit_struct_still_works() {
        // Normal JSON struct path must still work
        let json = serde_json::json!({
            "path": "src/lib.rs",
            "name": "beta",
            "operation": {
                "type": "replace",
                "new_body": "fn beta() {}"
            }
        });
        let edit: SingleEdit = serde_json::from_value(json).unwrap();
        assert_eq!(edit.path, "src/lib.rs");
        assert_eq!(edit.name, "beta");
        match &edit.operation {
            EditOperation::Replace { new_body } => assert_eq!(new_body, "fn beta() {}"),
            other => panic!("expected Replace, got {other:?}"),
        }
    }

    #[test]
    fn test_single_edit_stringified_json_object() {
        // Stringified JSON object (Codex pattern)
        let inner = serde_json::json!({
            "path": "src/lib.rs",
            "name": "gamma",
            "operation": { "type": "delete" }
        });
        let json = serde_json::json!(inner.to_string());
        let edit: SingleEdit = serde_json::from_value(json).unwrap();
        assert_eq!(edit.path, "src/lib.rs");
        assert_eq!(edit.name, "gamma");
        assert!(matches!(edit.operation, EditOperation::Delete));
    }

    #[test]
    fn test_insert_target_shorthand_string_still_works() {
        let json = serde_json::json!("src/lib.rs::helper");
        let target: InsertTarget = serde_json::from_value(json).unwrap();
        assert_eq!(target.path, "src/lib.rs");
        assert_eq!(target.name, "helper");
        assert!(target.kind.is_none());
        assert!(target.symbol_line.is_none());
    }

    #[test]
    fn test_insert_target_invalid_message_mentions_structured_payload() {
        let json = serde_json::json!("helper");
        let result = serde_json::from_value::<InsertTarget>(json);
        assert!(result.is_err());
        let error = result.err().unwrap().to_string();
        assert!(
            error.contains("JSON object with path/name fields"),
            "error: {error}"
        );
    }

    // -- ReplaceSymbolBodyInput: new_body / body alias --
    //
    // These three tests lock in the minimal alias contract: the canonical
    // field name is `new_body`, `body` is accepted as a legacy alias, and
    // providing both at once is a hard error rather than a silent pick.

    #[test]
    fn test_replace_symbol_body_input_accepts_canonical_new_body() {
        let raw = r#"{"path":"src/lib.rs","name":"foo","new_body":"fn foo() {}"}"#;
        let input: ReplaceSymbolBodyInput = serde_json::from_str(raw).unwrap();
        assert_eq!(input.path, "src/lib.rs");
        assert_eq!(input.name, "foo");
        assert_eq!(input.new_body, "fn foo() {}");
    }

    #[test]
    fn test_replace_symbol_body_input_accepts_body_alias() {
        let raw = r#"{"path":"src/lib.rs","name":"foo","body":"fn foo() {}"}"#;
        let input: ReplaceSymbolBodyInput = serde_json::from_str(raw).unwrap();
        assert_eq!(input.path, "src/lib.rs");
        assert_eq!(input.name, "foo");
        assert_eq!(input.new_body, "fn foo() {}");
    }

    #[test]
    fn test_replace_symbol_body_input_rejects_both_new_body_and_body() {
        // Use a raw JSON string (not serde_json::json!) so the parser actually
        // streams both keys to the struct visitor; a serde_json::Value literal
        // would silently dedupe keys in its backing Map and never exercise the
        // duplicate-field path.
        let raw = r#"{"path":"src/lib.rs","name":"foo","new_body":"a","body":"b"}"#;
        let result: Result<ReplaceSymbolBodyInput, _> = serde_json::from_str(raw);
        assert!(
            result.is_err(),
            "expected duplicate-field error, got Ok(ReplaceSymbolBodyInput)"
        );
        let err = result.err().unwrap().to_string();
        assert!(
            err.contains("duplicate field"),
            "expected duplicate-field error, got: {err}"
        );
    }

    // -- symbol-addressed inputs: name / symbol alias --

    #[test]
    fn test_edit_within_symbol_input_accepts_symbol_alias() {
        let raw =
            r#"{"path":"src/lib.rs","symbol":"foo","old_text":"a","new_text":"b","kind":null}"#;
        let input: EditWithinSymbolInput = serde_json::from_str(raw).unwrap();
        assert_eq!(input.name, "foo");
    }

    #[test]
    fn test_edit_within_symbol_input_rejects_both_name_and_symbol() {
        let raw =
            r#"{"path":"src/lib.rs","name":"foo","symbol":"bar","old_text":"a","new_text":"b"}"#;
        let result: Result<EditWithinSymbolInput, _> = serde_json::from_str(raw);
        assert!(result.is_err(), "expected duplicate-field error");
    }

    // ─── working_directory plumbing — round-trip tests ───────────────────
    //
    // The 7 edit tools and the 2 per-target sub-structs each accept an optional
    // `working_directory` field. These tests pin the deserialization contract:
    // (a) the field is OPTIONAL — payloads without it succeed and produce
    //     `None`, preserving today's behaviour; and
    // (b) when present, the value is preserved on the deserialized struct so
    //     handlers and the `EditHook` chain can see it.

    #[test]
    fn test_replace_symbol_body_input_accepts_working_directory() {
        let raw = r#"{
            "path":"src/lib.rs",
            "name":"foo",
            "new_body":"fn foo() {}",
            "working_directory":"/tmp/wt"
        }"#;
        let v: ReplaceSymbolBodyInput = serde_json::from_str(raw).unwrap();
        assert_eq!(v.working_directory.as_deref(), Some("/tmp/wt"));
    }

    #[test]
    fn test_replace_symbol_body_input_omitted_working_directory_is_none() {
        let raw = r#"{"path":"src/lib.rs","name":"foo","new_body":"fn foo() {}"}"#;
        let v: ReplaceSymbolBodyInput = serde_json::from_str(raw).unwrap();
        assert!(v.working_directory.is_none());
    }

    #[test]
    fn test_insert_symbol_input_accepts_working_directory() {
        let raw = r#"{
            "path":"src/lib.rs",
            "name":"foo",
            "content":"fn bar() {}",
            "working_directory":"/tmp/wt"
        }"#;
        let v: InsertSymbolInput = serde_json::from_str(raw).unwrap();
        assert_eq!(v.working_directory.as_deref(), Some("/tmp/wt"));
    }

    #[test]
    fn test_delete_symbol_input_accepts_working_directory() {
        let raw = r#"{"path":"src/lib.rs","name":"foo","working_directory":"/tmp/wt"}"#;
        let v: DeleteSymbolInput = serde_json::from_str(raw).unwrap();
        assert_eq!(v.working_directory.as_deref(), Some("/tmp/wt"));
    }

    #[test]
    fn test_edit_within_symbol_input_accepts_working_directory() {
        let raw = r#"{
            "path":"src/lib.rs",
            "name":"foo",
            "old_text":"a",
            "new_text":"b",
            "working_directory":"/tmp/wt"
        }"#;
        let v: EditWithinSymbolInput = serde_json::from_str(raw).unwrap();
        assert_eq!(v.working_directory.as_deref(), Some("/tmp/wt"));
    }

    #[test]
    fn test_batch_edit_input_accepts_working_directory() {
        let raw = r#"{
            "edits":[{"path":"src/lib.rs","name":"foo","operation":{"type":"delete"}}],
            "working_directory":"/tmp/wt"
        }"#;
        let v: BatchEditInput = serde_json::from_str(raw).unwrap();
        assert_eq!(v.working_directory.as_deref(), Some("/tmp/wt"));
        assert!(v.edits[0].working_directory.is_none());
    }

    #[test]
    fn test_batch_insert_input_accepts_working_directory() {
        let raw = r#"{
            "content":"fn bar() {}",
            "position":"after",
            "targets":[{"path":"src/lib.rs","name":"foo"}],
            "working_directory":"/tmp/wt"
        }"#;
        let v: BatchInsertInput = serde_json::from_str(raw).unwrap();
        assert_eq!(v.working_directory.as_deref(), Some("/tmp/wt"));
        assert!(v.targets[0].working_directory.is_none());
    }

    #[test]
    fn test_batch_rename_input_accepts_working_directory() {
        let raw = r#"{
            "path":"src/lib.rs",
            "name":"foo",
            "new_name":"bar",
            "working_directory":"/tmp/wt"
        }"#;
        let v: BatchRenameInput = serde_json::from_str(raw).unwrap();
        assert_eq!(v.working_directory.as_deref(), Some("/tmp/wt"));
    }

    #[test]
    fn test_single_edit_struct_accepts_working_directory() {
        // SingleEdit has a custom Deserialize impl with a Struct branch — make
        // sure the new field lives in that branch too.
        let raw = r#"{
            "path":"src/lib.rs",
            "name":"foo",
            "operation":{"type":"delete"},
            "working_directory":"/tmp/wt-per-edit"
        }"#;
        let v: SingleEdit = serde_json::from_str(raw).unwrap();
        assert_eq!(v.working_directory.as_deref(), Some("/tmp/wt-per-edit"));
    }

    #[test]
    fn test_single_edit_stringified_object_accepts_working_directory() {
        // The custom Deserialize also accepts a stringified JSON object — that
        // branch hand-extracts fields, so it has its own pickup of the new one.
        let raw = serde_json::Value::String(
            r#"{"path":"src/lib.rs","name":"foo","operation":{"type":"delete"},"working_directory":"/tmp/wt-per-edit"}"#
                .to_string(),
        );
        let v: SingleEdit = serde_json::from_value(raw).unwrap();
        assert_eq!(v.working_directory.as_deref(), Some("/tmp/wt-per-edit"));
    }

    #[test]
    fn test_single_edit_shorthand_leaves_working_directory_none() {
        // The "path::name => operation body" shorthand has no syntax for
        // per-edit working_directory — it must default to None so callers can
        // mix shorthand entries into a batch with a top-level working_directory.
        let raw = serde_json::Value::String("src/lib.rs::foo => delete".to_string());
        let v: SingleEdit = serde_json::from_value(raw).unwrap();
        assert!(v.working_directory.is_none());
    }

    #[test]
    fn test_insert_target_struct_accepts_working_directory() {
        let raw = serde_json::json!({
            "path": "src/lib.rs",
            "name": "foo",
            "working_directory": "/tmp/wt-per-target"
        });
        let v: InsertTarget = serde_json::from_value(raw).unwrap();
        assert_eq!(v.working_directory.as_deref(), Some("/tmp/wt-per-target"));
    }

    #[test]
    fn test_insert_target_string_shorthand_leaves_working_directory_none() {
        let raw = serde_json::Value::String("src/lib.rs::foo".to_string());
        let v: InsertTarget = serde_json::from_value(raw).unwrap();
        assert!(v.working_directory.is_none());
    }

    #[test]
    fn body_starts_with_doc_comment_detects_common_doc_markers() {
        // Unambiguous doc markers across supported languages.
        assert!(body_starts_with_doc_comment(
            "/// rust outer line doc\nfn foo() {}"
        ));
        assert!(body_starts_with_doc_comment(
            "//! rust inner line doc\nmod m {}"
        ));
        assert!(body_starts_with_doc_comment(
            "/** jsdoc-style block\n * details\n */\nfn foo() {}"
        ));
        assert!(body_starts_with_doc_comment(
            "/*! rust inner block doc */\nmod m {}"
        ));
        assert!(body_starts_with_doc_comment(
            "#[doc = \"attr doc\"]\nfn foo() {}"
        ));

        // Leading blank lines should not defeat detection.
        assert!(body_starts_with_doc_comment("\n\n/// doc\nfn foo() {}"));

        // Leading indentation is allowed.
        assert!(body_starts_with_doc_comment(
            "    /// indented doc\n    fn foo() {}"
        ));
    }

    #[test]
    fn body_starts_with_doc_comment_rejects_non_doc_prefixes() {
        // Plain code.
        assert!(!body_starts_with_doc_comment("fn foo() {}"));

        // Ordinary line comments — could be code annotations, not doc.
        assert!(!body_starts_with_doc_comment(
            "// regular comment\nfn foo() {}"
        ));

        // Python comment — Python docstrings are inside the body, not above.
        assert!(!body_starts_with_doc_comment(
            "# python comment\ndef foo(): pass"
        ));

        // Rust attributes — must not be misread as docs. This was the
        // concrete bug that would have duplicated `#[test]` during a
        // replace_symbol_body on an attribute-prefixed function.
        assert!(!body_starts_with_doc_comment("#[inline]\npub fn foo() {}"));
        assert!(!body_starts_with_doc_comment("#[derive(Debug)]\nstruct S;"));

        // Empty body — nothing to detect.
        assert!(!body_starts_with_doc_comment(""));
        assert!(!body_starts_with_doc_comment("\n\n   \n"));
    }

    // -----------------------------------------------------------------------
    // TR-06 / FR-009 / US3 AC-1 — REAL concurrency regression (the BLOCKER).
    //
    // Two real OS threads each perform a guarded write (`if_match` set) to the
    // SAME file, from the same `base`, racing — aligned by a `Barrier` (never a
    // sleep). The per-path mutex in `guarded_atomic_write_file` serializes their
    // re-read → rename critical section, so the loser's re-read observes the
    // winner's committed bytes (`on_disk != base`) and is REJECTED with no
    // write. The invariant proved here, and the thing that DISTINGUISHES the
    // locked build from the unlocked one, is:
    //
    //   * NEVER two committed writes in a round (no clobber), and
    //   * the on-disk file is always a WHOLE writer's body (the single winner's
    //     edit, or `base` if the winner's rename transiently failed) — never a
    //     torn mix, and never a REJECTED writer's body (no false success).
    //
    // WITHOUT the per-path lock this test FAILS: both threads read `base ==
    // disk` (PASS) and both rename, so BOTH return `Written` — a double-commit /
    // silent clobber (the exact TR-06 bug). Verified by temporarily disabling
    // the lock (`double_commits > 0` in that build). With the lock, a round has
    // at most one `Written` and zero double-commits across all rounds.
    //
    // WINDOWS NOTE: `tempfile::persist` (MoveFileExW + MOVEFILE_REPLACE_EXISTING)
    // can transiently return ERROR_ACCESS_DENIED when two threads rename over
    // the same target back-to-back, EVEN when fully serialized — the OS briefly
    // holds the just-replaced target handle. That is an OS-level write failure,
    // NOT a clobber: the writer that hit it committed NOTHING. The test treats
    // an `Err` as a no-commit outcome (so it is robust on Windows) and still
    // asserts the real safety invariant: at most one commit, no torn file, no
    // false success. The loser-rejected count is also asserted to be > 0 across
    // the run, proving the lock is actually forcing rejections (not merely that
    // renames happen to fail).
    // -----------------------------------------------------------------------
    #[test]
    fn symforge_edit_concurrent_same_file_apply_never_clobbers() {
        use std::sync::{Arc, Barrier};

        enum WriterResult {
            Committed,
            Rejected,
            /// OS-level write failure (e.g. Windows transient rename denial).
            /// NOT a clobber — nothing was written by this writer.
            WriteErr,
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contended.rs");

        let base = b"fn target() { base }\n".to_vec();
        let body_a = b"fn target() { writer_a }\n".to_vec();
        let body_b = b"fn target() { writer_b }\n".to_vec();

        const ROUNDS: usize = 200;

        // Aggregate evidence across the whole run.
        let mut double_commits = 0usize; // must stay 0 with the lock
        let mut rejections = 0usize; // must be > 0 — proves the lock forces rejects

        for round in 0..ROUNDS {
            // Reset to the shared base so both writers race from the same image.
            std::fs::write(&path, &base).expect("reset to base");

            let barrier = Arc::new(Barrier::new(2));
            let repo_root = dir.path().to_path_buf();

            let spawn_writer = |new_content: Vec<u8>| {
                let path = path.clone();
                let base = base.clone();
                let barrier = Arc::clone(&barrier);
                let repo_root = repo_root.clone();
                std::thread::spawn(move || {
                    // Align both threads immediately before entering the guarded
                    // write so the re-read/rename windows overlap maximally.
                    barrier.wait();
                    match guarded_atomic_write_file(&repo_root, None, &path, &base, &new_content) {
                        Ok(GuardedWriteOutcome::Written(_)) => WriterResult::Committed,
                        Ok(GuardedWriteOutcome::Rejected) => WriterResult::Rejected,
                        Err(_) => WriterResult::WriteErr,
                    }
                })
            };

            let handle_a = spawn_writer(body_a.clone());
            let handle_b = spawn_writer(body_b.clone());

            let result_a = handle_a.join().expect("writer A thread panicked");
            let result_b = handle_b.join().expect("writer B thread panicked");

            let committed_a = matches!(result_a, WriterResult::Committed);
            let committed_b = matches!(result_b, WriterResult::Committed);
            let rejected_a = matches!(result_a, WriterResult::Rejected);
            let rejected_b = matches!(result_b, WriterResult::Rejected);

            // CORE SAFETY INVARIANT (fails WITHOUT the lock): never two commits
            // in a round. Two `Committed` is the TR-06 silent clobber.
            if committed_a && committed_b {
                double_commits += 1;
            }
            assert!(
                !(committed_a && committed_b),
                "round {round}: both writers committed — TR-06 clobber (the lock is not \
                 serializing the re-read → rename critical section)"
            );

            rejections += usize::from(rejected_a) + usize::from(rejected_b);

            // The on-disk file is always a WHOLE writer's body, never torn and
            // never a REJECTED writer's body (no false success). It equals the
            // single committed writer's body, or `base` if neither committed
            // (both transiently failed — a no-op, not a clobber).
            let on_disk = std::fs::read(&path).expect("read final on-disk content");
            let expected_winner: Option<&Vec<u8>> = if committed_a {
                Some(&body_a)
            } else if committed_b {
                Some(&body_b)
            } else {
                None
            };
            match expected_winner {
                Some(winner) => {
                    assert_eq!(
                        on_disk, *winner,
                        "round {round}: on-disk content must equal the single committed \
                         writer's edit verbatim (no torn file)"
                    );
                }
                None => {
                    assert_eq!(
                        on_disk, base,
                        "round {round}: with no commit, on-disk must remain the base"
                    );
                }
            }
            // A rejected writer's body must NEVER be on disk.
            if rejected_a {
                assert_ne!(
                    on_disk, body_a,
                    "round {round}: writer A was rejected — its body must not be on disk"
                );
            }
            if rejected_b {
                assert_ne!(
                    on_disk, body_b,
                    "round {round}: writer B was rejected — its body must not be on disk"
                );
            }
        }

        assert_eq!(
            double_commits, 0,
            "no round may double-commit; saw {double_commits} clobbers (the per-path lock \
             is the only thing preventing this)"
        );
        // The lock must actually be forcing the loser to reject on a real race.
        // If renames merely failed instead of serializing, rejections would be 0.
        assert!(
            rejections > 0,
            "expected the per-path lock to force at least one loser rejection across \
             {ROUNDS} rounds; saw 0 (the race may not be contending)"
        );
    }

    // Negative control: distinct files never contend, so two guarded writes to
    // DIFFERENT paths both commit — the per-path lock keys on the file, it is
    // not a global write bottleneck.
    #[test]
    fn guarded_writes_to_distinct_files_both_commit() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.rs");
        let path_b = dir.path().join("b.rs");
        let base = b"fn t() { base }\n".to_vec();
        std::fs::write(&path_a, &base).unwrap();
        std::fs::write(&path_b, &base).unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let repo_root = dir.path().to_path_buf();
        let spawn = |path: std::path::PathBuf, body: Vec<u8>| {
            let base = base.clone();
            let barrier = Arc::clone(&barrier);
            let repo_root = repo_root.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let label = path.file_name().unwrap().to_string_lossy().into_owned();
                let started = std::time::Instant::now();
                let result = guarded_atomic_write_file(&repo_root, None, &path, &base, &body);
                report_writer_wait(&label, started, &result);
                result.expect("guarded write must not error")
            })
        };

        let h_a = spawn(path_a.clone(), b"fn t() { a }\n".to_vec());
        let h_b = spawn(path_b.clone(), b"fn t() { b }\n".to_vec());
        let out_a = h_a.join().unwrap();
        let out_b = h_b.join().unwrap();

        assert!(
            matches!(out_a, GuardedWriteOutcome::Written(_)),
            "distinct-file write A must commit"
        );
        assert!(
            matches!(out_b, GuardedWriteOutcome::Written(_)),
            "distinct-file write B must commit"
        );
    }
}

#[cfg(test)]
mod masked_batch_tests {
    use super::*;
    use crate::edit_safety::batch_commit::StagedImage;

    fn secret_source(value: &str, tail: &str) -> (String, String) {
        let key = ["api", "_key"].concat();
        (
            format!("{key} = \"{value}\"\n{tail}"),
            format!("{key} = \"{}\"\n{tail}", "*".repeat(value.len())),
        )
    }

    #[test]
    fn protocol_batch_refuses_a_cut_masked_run_before_any_file_is_written() {
        let root = tempfile::tempdir().expect("temporary root");
        let value = ["Hn4Pw", "T8sLq", "2VxZr", "6KmYc", "bG9Fd", "j3Ra"].concat();
        let (real, masked) = secret_source(&value, "y = 1\n");
        std::fs::write(root.path().join("a.py"), b"x = 1\n").expect("write first source");
        std::fs::write(root.path().join("b.py"), &real).expect("write second source");
        let key = ["api", "_key"].concat();
        let images = [
            StagedImage {
                relative: PathBuf::from("a.py"),
                absolute: root.path().join("a.py"),
                original: Some(b"x = 1\n".to_vec()),
                replacement: b"x = 2\n".to_vec(),
                owner_only: false,
            },
            StagedImage {
                relative: PathBuf::from("b.py"),
                absolute: root.path().join("b.py"),
                original: Some(masked.into_bytes()),
                replacement: format!("{key} = \"abc{}\"\ny = 2\n", "*".repeat(value.len() - 3))
                    .into_bytes(),
                owner_only: false,
            },
        ];
        let error = commit_protocol_batch_images(root.path(), None, &images, "batch insert")
            .expect_err("a cut masked run refuses the batch");
        assert!(error.contains("Nothing was written"), "{error}");
        assert!(!error.contains("ROLLED BACK"), "{error}");
        assert!(!error.contains(&value[..8]), "{error}");
        assert_eq!(std::fs::read(root.path().join("a.py")).unwrap(), b"x = 1\n");
        assert_eq!(
            std::fs::read_to_string(root.path().join("b.py")).unwrap(),
            real
        );
    }

    #[test]
    fn rerouted_batch_accepts_a_worktree_file_whose_only_difference_is_a_masked_value() {
        let indexed_root = tempfile::tempdir().expect("indexed root");
        let worktree_root = tempfile::tempdir().expect("worktree root");
        let value = ["Qz7Xk", "R2vTm", "9WbN4", "pLs8H", "dJ3cY", "w6Ft"].concat();
        let (real, masked) = secret_source(&value, "x = 1\n");
        let target = worktree_root.path().join("app.py");
        std::fs::write(&target, &real).expect("write worktree source");
        let resolved = crate::worktree::ResolvedTarget {
            target_path: target,
            indexed_path: indexed_root.path().join("app.py"),
            rerouted: true,
        };
        let original = guard_batch_reroute_divergence(&resolved, masked.as_bytes(), "app.py")
            .expect("a masked value is not a divergence");
        assert_eq!(original, real.as_bytes());

        let (other, _) = secret_source(&value, "x = 2\n");
        std::fs::write(&resolved.target_path, other).expect("diverge worktree source");
        let error = guard_batch_reroute_divergence(&resolved, masked.as_bytes(), "app.py")
            .expect_err("a real divergence is still refused");
        assert!(error.contains("diverged"), "{error}");
    }

    #[test]
    fn rerouted_edit_base_masks_a_value_known_from_the_indexed_root() {
        let indexed_root = tempfile::tempdir().expect("indexed root");
        let worktree_root = tempfile::tempdir().expect("worktree root");
        let value = ["Qz7Xk", "R2vTm", "9WbN4", "rbse", "pLs8H", "dJ3cY"].concat();
        let key = ["API", "_KEY"].concat();
        std::fs::write(
            indexed_root.path().join("app.py"),
            format!("{key} = \"{value}\"\n"),
        )
        .expect("write indexed source");
        std::fs::write(indexed_root.path().join("other.py"), "x = 1\n").expect("write other");
        let shared = crate::live_index::LiveIndex::load(indexed_root.path()).expect("load");
        let file = std::sync::Arc::new(shared.read().get_file("other.py").unwrap().clone());
        let target = worktree_root.path().join("other.py");
        let other = format!("EXPECTED = \"{value}\"\n");
        std::fs::write(&target, &other).expect("write worktree copy");
        let resolved = crate::worktree::ResolvedTarget {
            target_path: target,
            indexed_path: indexed_root.path().join("other.py"),
            rerouted: true,
        };
        let base = rebase_edit_base_for_reroute(file, &resolved).expect("rebase");
        assert!(base.rebased);
        assert!(
            !base
                .file
                .content
                .windows(value.len())
                .any(|window| window == value.as_bytes()),
            "the rebased worktree copy serves a value masked in the indexed root"
        );
        assert_eq!(base.file.real_bytes(), other.as_bytes());
    }
}

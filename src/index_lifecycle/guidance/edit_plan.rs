//! Edit planning: analyzes a target symbol/file and suggests the right
//! sequence of SymForge edit tools to accomplish a change. Shared by the MCP
//! `edit_plan` handler and the embedded `QueryRequest::EditPlan`.

use super::outcome::OutcomeClass;
use crate::domain::{SymbolKind, SymbolRecord};
use crate::live_index::query::{
    SymbolSelectorMatch, resolve_symbol_selector, symbol_belongs_to_type,
};
use crate::live_index::store::{IndexedFile, LiveIndex};

fn split_path_qualified_target(target: &str) -> Option<(&str, &str)> {
    if let Some((path, name)) = target.split_once("::") {
        let path = path.trim();
        let name = name.trim();
        if !path.is_empty() && !name.is_empty() {
            return Some((path, name));
        }
    }

    None
}

/// Plan an edit operation: analyze impact and suggest tool sequence.
///
/// Rendered symbol line ranges are one-based public selector lines. Internally
/// `SymbolRecord::line_range` remains zero-based.
///
/// `temporal` is the lock-free git temporal snapshot taken from the shared
/// index handle (it does not live on the `LiveIndex` read snapshot). When it is
/// `Ready` and the primary target file has strong co-change partners, the
/// symbol branch emits a single terse `Co-change partners: a, b, c` line;
/// otherwise nothing is emitted (clean silent omission, no placeholder).
pub fn plan_edit(
    index: &LiveIndex,
    temporal: &crate::live_index::git_temporal::GitTemporalIndex,
    target: &str,
) -> String {
    render_edit_plan(index, temporal, target, false).0
}

pub(crate) fn render_edit_plan(
    index: &LiveIndex,
    temporal: &crate::live_index::git_temporal::GitTemporalIndex,
    target: &str,
    code_mode: bool,
) -> (String, OutcomeClass) {
    let target = target.trim();
    let qualified_target = split_path_qualified_target(target);

    // Try to find the target as a symbol first
    let mut symbol_hits = Vec::new();
    let mut file_hit = None;
    // AAP-001: populated when a path-shaped bare target matches several files
    // by trailing path segment; drives the deterministic pick + ambiguity note.
    let mut ambiguous_file_matches: Vec<String> = Vec::new();
    // Files whose path ends with the target, collected over a hash-map walk; sorted
    // below so the pick, and its ambiguity note, never depend on map order.
    let mut ending_matches: Vec<String> = Vec::new();

    if let Some((target_path, target_name)) = qualified_target {
        let mut path_matched = false;
        for (path, file) in index.all_files() {
            if path == target_path || path.ends_with(target_path) {
                path_matched = true;
                collect_selector_hits(&mut symbol_hits, path, file, target_name);
            }
            if names_file(path, target) {
                ending_matches.push(path.clone());
            }
        }
        // Type-name fallback: the left segment matched no indexed file path, so
        // interpret it as a TYPE name `X` and resolve `Y` as a method whose
        // enclosing impl/type in the same file is `X` (FR-001/FR-002). Every
        // other selector form (file-path::symbol, bare name, plain file path)
        // is byte-identical because it either matched a path here or takes the
        // `else` branch below.
        if !path_matched {
            collect_type_scoped_hits(&mut symbol_hits, index, target_path, target_name);
        }
    } else {
        // SF-AAP-001: an existing repo-relative path (exact match, or a full
        // trailing path-segment suffix like `notes.md` → `docs/notes.md`) is a
        // LITERAL path and must beat symbol/generated-path heuristics. Without
        // this short-circuit, `find_candidates_cascade` strips `config.json` →
        // `json` (qualification stripping) and matches an unrelated symbol, so
        // the plan recommended a DIFFERENT path. A literal path routes straight
        // to the file plan and never the symbol branch.
        // AAP-001: exact `path == target` is a deterministic file hit. A
        // PATH-SHAPED target (contains `/` or a dotted extension) resolves
        // against a full trailing path segment, collecting ALL matches so a
        // duplicate basename picks deterministically (sorted-first) and reports
        // the ambiguity instead of a HashMap-order coin flip. A BARE identifier
        // (no `.`, no `/`) must NOT short-circuit on a mere suffix match against
        // an extensionless file — it falls through to the symbol cascade so
        // e.g. `Handler` still resolves `fn Handler` even when `tools/Handler`
        // exists.
        let exact = index
            .all_files()
            .find_map(|(path, _)| (path == target).then(|| path.clone()));
        if let Some(path) = exact {
            file_hit = Some(path);
        } else {
            let path_shaped = target.contains('/') || target.contains('.');
            let mut suffix_matches: Vec<String> = if path_shaped {
                let needle = format!("/{target}");
                let mut matches: Vec<String> = index
                    .all_files()
                    .filter(|(path, _)| path.ends_with(needle.as_str()))
                    .map(|(path, _)| path.clone())
                    .collect();
                matches.sort();
                matches
            } else {
                Vec::new()
            };
            match suffix_matches.len() {
                // Bare identifier, or a path-shaped target with no literal file:
                // run the normal symbol cascade so a symbol is never lost to a
                // mere extensionless-file suffix match.
                0 => {
                    for (path, file) in index.all_files() {
                        collect_selector_hits(&mut symbol_hits, path, file, target);
                        if names_file(path, target) {
                            ending_matches.push(path.clone());
                        }
                    }
                }
                1 => file_hit = Some(suffix_matches.remove(0)),
                _ => {
                    file_hit = Some(suffix_matches[0].clone());
                    ambiguous_file_matches = suffix_matches;
                }
            }
        }
    }

    ending_matches.sort();
    if let Some(first) = ending_matches.first() {
        file_hit = Some(first.clone());
        if ending_matches.len() > 1 {
            ambiguous_file_matches = ending_matches;
        }
    }
    // `all_files` iterates a hash map: without an order the candidates, and the primary
    // one, differ from process to process and between the two lanes.
    symbol_hits.sort_by(|a, b| (&a.0, a.3).cmp(&(&b.0, b.3)));
    let symbol_target_name = symbol_hits
        .first()
        .map(|(_, name, _, _)| name.as_str())
        .or_else(|| qualified_target.map(|(_, name)| name))
        .unwrap_or(target);

    let mut lines = vec!["── Edit Plan ──".to_string()];

    if symbol_hits.is_empty() && file_hit.is_none() {
        lines.push(format!("Target '{}' not found.", target));
        lines.push("Try: search_symbols(query=\"...\") to find the correct name.".to_string());
        return (lines.join("\n"), OutcomeClass::NotFound);
    }

    if !symbol_hits.is_empty() {
        lines.push(format!(
            "Found {} symbol(s) matching '{}':",
            symbol_hits.len(),
            target
        ));
        for (path, name, kind, (start, end)) in &symbol_hits {
            let public_start = start.saturating_add(1);
            let public_end = end.saturating_add(1);
            lines.push(format!(
                "  {:?} {} in {} (lines {}-{})",
                kind, name, path, public_start, public_end
            ));
        }

        // Count references
        let ref_count = index
            .find_references_for_name(symbol_target_name, None, false)
            .len();
        lines.push(format!(
            "\nReferences: {} call sites across the project",
            ref_count
        ));

        if ref_count > 10 {
            lines.push(if code_mode {
                "⚠ HIGH IMPACT: >10 callers. Preview the rename with batch_rename and dry_run=True."
                    .to_string()
            } else {
                "⚠ HIGH IMPACT: >10 callers. Use batch_rename(dry_run=true) to preview.".to_string()
            });
        }

        // Terse co-change line for the primary target file. Reuses
        // `format::edit_impact_summary` (Ready-gated, forward-slash normalized,
        // strong co_changes only, top-K). When temporal is not Ready or the file
        // has no strong co-change partners the partner list is empty and we push
        // NOTHING — clean silent omission, no placeholder line (unlike
        // `analyze_file_impact`, `plan_edit` stays terse).
        if let Some((primary_path, _, _, _)) = symbol_hits.first() {
            let (_, partners) = edit_impact_summary(index, temporal, primary_path);
            if !partners.is_empty() {
                lines.push(format!("Co-change partners: {}", partners.join(", ")));
            }
        }

        lines.push("\nSuggested tool sequence:".to_string());
        if symbol_hits.len() == 1 {
            let (path, name, _, _) = &symbol_hits[0];
            if code_mode {
                let path = serde_json::json!(path);
                let name = serde_json::json!(name);
                lines.push(format!(
                    "  1. symbol_context(name={name}, path={path}, bundle=True) — understand full context"
                ));
                lines.push("  2. Use batch_edit with dry_run=True to preview a small change, replacement or deletion. Use batch_rename with dry_run=True to preview a rename.".to_string());
                lines.push(format!(
                    "  3. analyze_file_impact(path={path}) — verify changes"
                ));
                return (lines.join("\n"), OutcomeClass::Found);
            }
            lines.push(format!("  1. get_symbol_context(name=\"{name}\", path=\"{path}\", bundle=true) — understand full context"));
            lines.push("  2. Choose edit approach:".to_string());
            lines.push(format!("     - Small change: edit_within_symbol(path=\"{path}\", name=\"{name}\", old_text=..., new_text=...)"));
            lines.push(format!("     - Full rewrite: replace_symbol_body(path=\"{path}\", name=\"{name}\", new_body=...)"));
            lines.push(format!("     - Rename: batch_rename(path=\"{path}\", name=\"{name}\", new_name=..., dry_run=true)"));
            lines.push(format!(
                "     - Delete: delete_symbol(path=\"{path}\", name=\"{name}\", dry_run=true)"
            ));
            lines.push(format!(
                "  3. analyze_file_impact(path=\"{path}\") — verify changes"
            ));
        } else if code_mode {
            lines.push(
                "  1. Choose the file and one-based symbol_line from the matches above."
                    .to_string(),
            );
            lines.push("  2. Use symbol_context with name, path, symbol_line and bundle=True on the chosen symbol.".to_string());
            lines.push(
                "  3. Use batch_edit with dry_run=True for multi-symbol changes.".to_string(),
            );
        } else {
            lines.push("  1. Use symbol_line to disambiguate the target".to_string());
            lines.push("  2. get_symbol_context(bundle=true) on the chosen symbol".to_string());
            lines.push("  3. batch_edit(dry_run=true) for multi-symbol changes".to_string());
        }
    }

    if let Some(path) = file_hit
        && symbol_hits.is_empty()
    {
        lines.push(format!("Found file: {}", path));
        if ambiguous_file_matches.len() > 1 {
            lines.push(format!(
                "⚠ Ambiguous file target '{}' matched {} paths ({}); selected '{}' (first sorted). Pass a fuller path to disambiguate.",
                target,
                ambiguous_file_matches.len(),
                listed_paths(&ambiguous_file_matches),
                path
            ));
        }
        lines.push("\nSuggested approach:".to_string());
        if code_mode {
            let path = serde_json::json!(path);
            lines.push(format!(
                "  1. file_context(path={path}, sections=[\"outline\"]) — understand structure"
            ));
            lines.push(format!(
                "  2. get_symbol(path={path}, name=\"<target>\") — read specific symbols"
            ));
            lines.push("  3. Use batch_edit with dry_run=True to preview changes.".to_string());
            lines.push(format!("  4. analyze_file_impact(path={path}) — verify"));
            return (lines.join("\n"), OutcomeClass::Found);
        }
        lines.push(format!(
            "  1. get_file_context(path=\"{path}\", sections=[\"outline\"]) — understand structure"
        ));
        lines.push(format!(
            "  2. get_symbol(path=\"{path}\", name=\"<target>\") — read specific symbols"
        ));
        lines.push("  3. Use edit_within_symbol or replace_symbol_body for changes".to_string());
        lines.push(format!(
            "  4. analyze_file_impact(path=\"{path}\") — verify"
        ));
    }

    (lines.join("\n"), OutcomeClass::Found)
}

/// `target` names `path`: the whole path, or its trailing segments at a separator, so
/// `x.rs` is not `fox.rs`.
fn names_file(path: &str, target: &str) -> bool {
    path == target
        || path
            .strip_suffix(target)
            .is_some_and(|head| head.ends_with('/'))
}

/// At most five paths, then how many more matched.
fn listed_paths(paths: &[String]) -> String {
    const LISTED: usize = 5;
    let shown = paths[..paths.len().min(LISTED)].join(", ");
    match paths.len().saturating_sub(LISTED) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

fn collect_selector_hits(
    symbol_hits: &mut Vec<(String, String, crate::domain::SymbolKind, (u32, u32))>,
    path: &str,
    file: &IndexedFile,
    selector: &str,
) {
    match resolve_symbol_selector(file, selector, None, None) {
        SymbolSelectorMatch::Selected(_, sym) => {
            push_symbol_hit(symbol_hits, path, sym);
        }
        SymbolSelectorMatch::Ambiguous(lines) => {
            for line in lines {
                let symbol_line = line + 1;
                if let SymbolSelectorMatch::Selected(_, sym) =
                    resolve_symbol_selector(file, selector, None, Some(symbol_line))
                {
                    push_symbol_hit(symbol_hits, path, sym);
                }
            }
        }
        SymbolSelectorMatch::NotFound => {}
    }
}

/// Type-name fallback for a `Type::method` selector whose left segment matched
/// no indexed file path. Collects every method/function named `method_name`
/// whose enclosing `impl`/type in the same file resolves to `type_name`
/// (range-containment via `symbol_belongs_to_type`). Deterministic: candidates
/// are ordered by `(path, line)` so multiple matches render in a stable order.
fn collect_type_scoped_hits(
    symbol_hits: &mut Vec<(String, String, SymbolKind, (u32, u32))>,
    index: &LiveIndex,
    type_name: &str,
    method_name: &str,
) {
    let mut hits: Vec<(&String, &SymbolRecord)> = Vec::new();
    for (path, file) in index.all_files() {
        for sym in &file.symbols {
            if sym.name == method_name
                && matches!(sym.kind, SymbolKind::Method | SymbolKind::Function)
                && symbol_belongs_to_type(file, sym, type_name)
            {
                hits.push((path, sym));
            }
        }
    }
    hits.sort_by(|a, b| a.0.cmp(b.0).then(a.1.line_range.0.cmp(&b.1.line_range.0)));
    for (path, sym) in hits {
        push_symbol_hit(symbol_hits, path, sym);
    }
}

fn push_symbol_hit(
    symbol_hits: &mut Vec<(String, String, crate::domain::SymbolKind, (u32, u32))>,
    path: &str,
    sym: &SymbolRecord,
) {
    symbol_hits.push((path.to_string(), sym.name.clone(), sym.kind, sym.line_range));
}

/// Compute the impact summary for a just-edited path: the distinct dependent
/// **file** count and the top-K co-change partner paths.
///
/// - Dependents use `capture_find_dependents_view(path).files.len()` — the count
///   of distinct importing/referencing files (matching the `find_dependents`
///   tool), NOT the raw per-reference count which double-counts a file that holds
///   multiple references.
/// - Co-changes are present only when `temporal.state` is `Ready` and the edited
///   path has a non-empty strong `co_changes` list; otherwise the returned vector
///   is empty (degrading the footer to `[impact: N dependents]`). The path is
///   forward-slash normalized before the temporal lookup to match the temporal
///   index key space.
///
/// `temporal` is passed in (rather than read off `index`) because the git
/// temporal snapshot lives on the shared index handle, not the `LiveIndex` read
/// snapshot. The caller (`append_impact_footer`) holds the handle and supplies
/// both sources.
pub fn edit_impact_summary(
    index: &LiveIndex,
    temporal: &crate::live_index::git_temporal::GitTemporalIndex,
    path: &str,
) -> (usize, Vec<String>) {
    const COCHANGE_LIMIT: usize = 3;

    let deps = index.capture_find_dependents_view(path).files.len();

    let normalized = path.replace('\\', "/");
    let cochanges = if temporal.state == crate::live_index::git_temporal::GitTemporalState::Ready {
        temporal
            .files
            .get(&normalized)
            .filter(|history| !history.co_changes.is_empty())
            .map(|history| {
                history
                    .co_changes
                    .iter()
                    .take(COCHANGE_LIMIT)
                    .map(|entry| entry.path.clone())
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    (deps, cochanges)
}

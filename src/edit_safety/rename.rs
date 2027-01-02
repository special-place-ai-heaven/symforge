//! Shared reference-aware rename planner for MCP and Embed. The caller supplies
//! a resolved definition from its own admitted source, then this planner applies
//! the same ambiguity, qualifier and overlap rules before any write.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::domain::index::{LanguageId, ReferenceKind, ReferenceRecord, SymbolKind, SymbolRecord};
use crate::live_index::store::IndexedFile;
use crate::live_index::{LiveIndex, qualified_usages};

pub(crate) struct RenamePlanInput {
    pub path: String,
    pub name: String,
    pub code_only: bool,
}

pub(crate) struct RenamePlan {
    pub by_file: HashMap<String, Vec<(u32, u32)>>,
    pub uncertain_lines: Vec<String>,
    pub language: LanguageId,
}

pub(crate) fn validate_rename_ranges(
    ranges: &mut Vec<(u32, u32)>,
    original: &[u8],
    old_name: &str,
    file_path: &str,
) -> Result<(), String> {
    let old_bytes = old_name.as_bytes();

    // Sort descending by (start, end) — current code only sorts by start
    ranges.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    ranges.dedup();

    // Validate bounds and text match; remove ranges that don't match (xref may
    // produce wider ranges for qualified paths like crate::Widget).
    ranges.retain(|&(start, end)| {
        if start >= end || end as usize > original.len() {
            return false;
        }
        let actual = &original[start as usize..end as usize];
        actual == old_bytes
    });

    // Check overlaps: ranges sorted descending, so prev.start >= curr.start
    for window in ranges.windows(2) {
        let prev = window[0]; // higher offset
        let curr = window[1]; // lower offset
        if curr.1 > prev.0 {
            return Err(format!(
                "{file_path}: overlapping ranges ({}, {}) and ({}, {})",
                curr.0, curr.1, prev.0, prev.1
            ));
        }
    }

    Ok(())
}

pub(crate) fn build_rename_plan(
    live: &LiveIndex,
    file: &IndexedFile,
    sym: &SymbolRecord,
    input: &RenamePlanInput,
) -> Result<RenamePlan, String> {
    if input.name.is_empty() {
        return Err("Rename target name is empty".to_string());
    }
    let body = file
        .content
        .get(sym.byte_range.0 as usize..sym.byte_range.1 as usize)
        .ok_or_else(|| "Rename target span is stale".to_string())?;
    let name_offset = body
        .windows(input.name.len())
        .position(|window| window == input.name.as_bytes())
        .ok_or_else(|| {
            format!(
                "Could not locate name `{}` within symbol body at {}:{}-{}",
                input.name, input.path, sym.byte_range.0, sym.byte_range.1
            )
        })?;
    let abs_start = sym.byte_range.0 + name_offset as u32;
    let def_name_range = (abs_start, abs_start + input.name.len() as u32);
    let language = file.language;
    let target_owner = crate::live_index::enclosing_impl_owner(&file.symbols, sym.line_range.0);

    // Phase 2: Find all references across the project. Carry each ref's
    // `qualified_name` (019 recall-recovery): the immediate qualifier lets the
    // ambiguity gate recover `Target::new()` call sites whose qualifier matches
    // the resolved target's owner.
    // A bare Rust function value is matched by name alone and may be a local or an
    // alias, so it is listed for review and never written.
    let renames_fn = matches!(sym.kind, SymbolKind::Function | SymbolKind::Method);
    let mut unconfirmed: Vec<(String, u32)> = Vec::new();
    let ref_sites: Vec<(String, (u32, u32), Option<String>)> = {
        let refs = live.find_references_for_name(&input.name, None, false);
        refs.into_iter()
            .filter(|(path, rr)| {
                let by_name_only = renames_fn
                    && rr.kind == ReferenceKind::ValueUse
                    && rr.qualified_name.is_none()
                    && live
                        .get_file(path)
                        .is_some_and(|file| file.language == LanguageId::Rust);
                if by_name_only {
                    unconfirmed.push((path.to_string(), rr.byte_range.0));
                }
                !by_name_only
            })
            .map(|(path, rr)| (path.to_string(), rr.byte_range, rr.qualified_name.clone()))
            .collect()
    };

    // Filter ref_sites by code_only
    let mut ref_sites: Vec<(String, (u32, u32), Option<String>)> = if input.code_only {
        ref_sites
            .into_iter()
            .filter(|(path, _, _)| {
                let ext = path.rsplit('.').next().unwrap_or("");
                match crate::domain::index::LanguageId::from_extension(ext) {
                    None => false,
                    Some(lang) => !crate::parsing::config_extractors::is_config_language(&lang),
                }
            })
            .collect()
    } else {
        ref_sites
    };

    // Phase 2b: Supplemental qualified-path scan with confidence classification.
    // The xref index tracks call targets (e.g. "new" in Widget::new()), not
    // path prefixes. find_qualified_usages catches Type::method() patterns,
    // import paths, and any other qualified usage the xref system doesn't index.
    // Matches are split into confident (code context) and uncertain (comments/strings).
    //
    // We collect file content snapshots under the lock, then run the scan outside it.
    let file_contents: Vec<(String, Vec<u8>)> = {
        live.files
            .iter()
            .filter(|(path, _)| {
                if !input.code_only {
                    return true;
                }
                let ext = path.rsplit('.').next().unwrap_or("");
                match crate::domain::index::LanguageId::from_extension(ext) {
                    None => false,
                    Some(lang) => !crate::parsing::config_extractors::is_config_language(&lang),
                }
            })
            .map(|(path, file)| (path.clone(), file.content.clone()))
            .collect()
    };

    // Collect confident and uncertain supplemental matches separately.
    // Each entry: (file_path, byte_range (start, end))
    let mut qualified_confident: Vec<(String, (u32, u32))> = Vec::new();
    // Uncertain entries also carry the display context string for the warning block.
    let mut qualified_uncertain: Vec<(String, u32, String)> = Vec::new(); // (path, line, context)

    let qualified_inputs =
        file_contents
            .iter()
            .map(|(path, content)| qualified_usages::QualifiedFileContent {
                file_path: path.as_str(),
                content: content.as_slice(),
            });
    for usage in qualified_usages::collect_qualified_usages(&input.name, qualified_inputs) {
        if usage.confident {
            qualified_confident.push((usage.file_path, usage.byte_range));
        } else {
            qualified_uncertain.push((usage.file_path, usage.line, usage.context));
        }
    }

    // Convert each demoted (path, byte_range) site into an uncertain
    // (path, line, context) tuple so it flows through the existing
    // uncertain-warning block instead of the confident write set.
    let demote = |path: &str, start: u32, sink: &mut Vec<(String, u32, String)>| {
        let content = file_contents
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, c)| c.as_slice())
            .unwrap_or(&[]);
        let text = String::from_utf8_lossy(content);
        let start = (start as usize).min(text.len());
        let line = text[..start].bytes().filter(|&b| b == b'\n').count() + 1;
        let context = text.lines().nth(line - 1).unwrap_or("").trim().to_string();
        sink.push((path.to_string(), line as u32, context));
    };

    for (path, start) in unconfirmed {
        demote(&path, start, &mut qualified_uncertain);
    }

    // Phase 2c: Ambiguity gate (P0 safety) with owner-name recall recovery.
    // Count how many DEFINITIONS the index holds for `input.name`. The bare-name
    // reverse-index refs (`ref_sites`) and the unscoped qualified matches
    // (`qualified_confident`) both key on the leaf name only, so for a name with
    // 2+ definitions they cannot be attributed to the resolved target definition
    // by the leaf alone (e.g. renaming `Target::new` must not rewrite
    // `SomeOther::new`).
    //
    // 019 recall-recovery: a qualified ref whose IMMEDIATE QUALIFIER equals the
    // resolved target's `impl` OWNER (`Target::new()` when renaming Target's
    // `new`) IS attributable and stays writable — BUT ONLY when that owner name
    // is UNIQUE among the ambiguous defs' owners. If two unrelated `impl Target`
    // exist, the qualifier can't disambiguate, so we fall back to demoting. Bare
    // (unqualified) refs and refs whose qualifier != owner still demote.
    let def_count = {
        live.files
            .values()
            .flat_map(|file| file.symbols.iter())
            .filter(|sym| sym.name == input.name)
            .count()
    };
    if def_count >= 2 {
        // Owner-uniqueness guard: count how many defs of `input.name` share the
        // resolved target's owner name. Recovery is sound only when EXACTLY ONE
        // does (mirrors resolve_ambiguous_callee's "matched >1 -> drop"). A `None`
        // target owner (free fn / non-Rust container) never recovers.
        let owner_is_unique = if let Some(owner) = target_owner.as_deref() {
            let same_owner_defs = live
                .files
                .values()
                .flat_map(|file| {
                    file.symbols.iter().filter_map(move |sym| {
                        if sym.name != input.name {
                            return None;
                        }
                        crate::live_index::enclosing_impl_owner(&file.symbols, sym.line_range.0)
                    })
                })
                .filter(|o| o == owner)
                .count();
            same_owner_defs == 1
        } else {
            false
        };

        // Immediate qualifier of a `qualified_name` string: the segment right
        // before the leaf (`Target::new` -> `Target`; `a::b::Foo::new` -> `Foo`).
        let immediate_qualifier = |qn: &str| -> Option<String> {
            let segs: Vec<&str> = qn
                .split(['.', ':'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            match segs.len() {
                0 | 1 => None,
                n => Some(segs[n - 2].to_string()),
            }
        };
        // Immediate qualifier for a byte-scanned match: the identifier ending at
        // the `::` immediately before the leaf at `leaf_start`.
        let qualifier_before = |content: &[u8], leaf_start: u32| -> Option<String> {
            let leaf_start = leaf_start as usize;
            if leaf_start < 2
                || leaf_start > content.len()
                || content[leaf_start - 2] != b':'
                || content[leaf_start - 1] != b':'
            {
                return None;
            }
            let end = leaf_start - 2;
            let mut start = end;
            while start > 0 {
                let b = content[start - 1];
                if b == b'_' || b.is_ascii_alphanumeric() {
                    start -= 1;
                } else {
                    break;
                }
            }
            if start == end {
                return None;
            }
            // Guard the byte slice against multi-byte UTF-8 splits before decode.
            while start < end && (content[start] & 0b1100_0000) == 0b1000_0000 {
                start += 1;
            }
            std::str::from_utf8(&content[start..end])
                .ok()
                .map(|s| s.to_string())
        };

        // Keep-writable predicate: recovery only when the owner is unique AND the
        // ref's immediate qualifier equals that owner.
        let recovers = |qualifier: Option<&str>| -> bool {
            owner_is_unique
                && match (qualifier, target_owner.as_deref()) {
                    (Some(q), Some(owner)) => q == owner,
                    _ => false,
                }
        };

        // Partition ref_sites: keep owner-recovered, demote the rest.
        let mut kept_refs: Vec<(String, (u32, u32), Option<String>)> = Vec::new();
        for (path, range, qn) in ref_sites.drain(..) {
            let qualifier = qn.as_deref().and_then(immediate_qualifier);
            if recovers(qualifier.as_deref()) {
                kept_refs.push((path, range, qn));
            } else {
                demote(&path, range.0, &mut qualified_uncertain);
            }
        }
        ref_sites = kept_refs;

        // Partition qualified_confident the same way, parsing the qualifier out
        // of the scanned file content (byte-scan matches carry no qualified_name).
        let mut kept_qual: Vec<(String, (u32, u32))> = Vec::new();
        for (path, range) in qualified_confident.drain(..) {
            let content = file_contents
                .iter()
                .find(|(p, _)| *p == path)
                .map(|(_, c)| c.as_slice())
                .unwrap_or(&[]);
            let qualifier = qualifier_before(content, range.0);
            if recovers(qualifier.as_deref()) {
                kept_qual.push((path, range));
            } else {
                demote(&path, range.0, &mut qualified_uncertain);
            }
        }
        qualified_confident = kept_qual;
    }

    // Phase 3: Group rename sites by file.
    // Confident sources: definition site, indexed refs, qualified confident matches.
    // Uncertain matches are NOT applied — only surfaced in output.
    let mut by_file: std::collections::HashMap<String, Vec<(u32, u32)>> =
        std::collections::HashMap::new();
    by_file
        .entry(input.path.clone())
        .or_default()
        .push(def_name_range);
    for (path, range, _qn) in &ref_sites {
        by_file.entry(path.clone()).or_default().push(*range);
    }
    for (path, range) in &qualified_confident {
        by_file.entry(path.clone()).or_default().push(*range);
    }
    // Validate, sort descending, dedup, and check for overlaps.
    for (path, ranges) in by_file.iter_mut() {
        let file = {
            live.capture_shared_file(path)
                .ok_or_else(|| format!("File disappeared: {path}"))?
        };
        validate_rename_ranges(ranges, &file.content, &input.name, path)?;
    }

    // A hit that its own file shows to lead elsewhere is listed, not written.
    let target = Target::new(live, file, sym, &input.path);
    for (path, ranges) in by_file.iter_mut() {
        let Some(other) = live.get_file(path) else {
            continue;
        };
        let imports = import_statements(other);
        ranges.retain(|&range| {
            let keep = (*path == input.path && range == def_name_range)
                || !target.goes_elsewhere(other, &imports, range.0 as usize);
            if !keep {
                demote(path, range.0, &mut qualified_uncertain);
            }
            keep
        });
    }
    by_file.retain(|_, ranges| !ranges.is_empty());

    // Build uncertain warning lines sorted by file then line, deduped.
    let mut sorted_uncertain = qualified_uncertain.clone();
    sorted_uncertain.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    sorted_uncertain.dedup();
    let uncertain_lines: Vec<String> = sorted_uncertain
        .iter()
        .map(|(path, line, ctx)| format!("  {}:{}  {}", path, line, ctx))
        .collect();

    Ok(RenamePlan {
        by_file,
        uncertain_lines,
        language,
    })
}

type Imports<'a> = Vec<(&'a ReferenceRecord, Range<usize>)>;

/// Each indexed import of `file` with the text of the statement it stands in.
fn import_statements(file: &IndexedFile) -> Imports<'_> {
    let content = &file.content;
    let line_start = |at: usize| {
        content[..at]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1)
    };
    let depth = |b: &u8| match b {
        b'(' | b'{' => 1,
        b')' | b'}' => -1,
        _ => 0,
    };
    file.references
        .iter()
        .filter(|reference| reference.kind == ReferenceKind::Import)
        .map(|reference| {
            let from = (reference.byte_range.0 as usize).min(content.len());
            let mut start = line_start(from);
            // Only an import's own bracket joins lines; a Go block lists
            // unrelated packages and a function body is not a statement.
            let bracketed = matches!(
                file.language,
                LanguageId::Python | LanguageId::JavaScript | LanguageId::TypeScript
            );
            let mut open = 0;
            for at in (start.saturating_sub(2000)..start).rev() {
                open += depth(&content[at]);
                if open > 0 && bracketed {
                    let line = line_start(at);
                    if [&b"from "[..], b"import ", b"export ", b"const "]
                        .iter()
                        .any(|keyword| content[line..].starts_with(keyword))
                    {
                        start = line;
                    }
                    break;
                }
            }
            let mut end = start;
            let mut open = 0;
            while end < content.len() {
                open += depth(&content[end]);
                if content[end] == b'\n'
                    && end >= reference.byte_range.1 as usize
                    && (open <= 0 || !bracketed)
                {
                    break;
                }
                end += 1;
            }
            (reference, start..end)
        })
        .collect()
}

/// Whether `statement` binds `name`: the word, not merely a step of a path.
fn binds(statement: &[u8], name: &str) -> bool {
    let text = String::from_utf8_lossy(statement);
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    !name.is_empty()
        && text.match_indices(name).any(|(at, _)| {
            let after = &text[at + name.len()..];
            !text[..at].ends_with(word)
                && !after.starts_with(word)
                && !after.starts_with(['.', ':', '/'])
        })
}

/// The first segment of the qualifier before the name at `start`, and whether
/// the separator next to the name is `::`. `None` for a bare name.
fn qualifier(file: &IndexedFile, start: usize) -> Option<(String, bool)> {
    let text = std::str::from_utf8(file.content.get(..start)?).ok()?;
    let pointer = matches!(
        file.language,
        LanguageId::C | LanguageId::Cpp | LanguageId::Php | LanguageId::Perl
    );
    let strip = |head: &str| -> Option<(usize, bool)> {
        if let Some(rest) = head.strip_suffix("::") {
            return Some((rest.len(), true));
        }
        // Elsewhere `->` introduces a return type.
        let arrow = pointer && !head.ends_with(") ->");
        ["?->", "->", "?.", "&.", "."]
            .iter()
            .filter(|sep| (arrow || !sep.ends_with('>')) && !head.ends_with(".."))
            .find_map(|sep| head.strip_suffix(sep))
            .map(|rest| (rest.len(), false))
    };
    let mut head = text.trim_end();
    // A full stop ending the comment above is not a qualifier.
    let above = head.rsplit('\n').next().unwrap_or_default().trim_start();
    if text[head.len()..].contains('\n') && (above.contains("//") || above.starts_with('#')) {
        return None;
    }
    let (mut end, by_path) = strip(head)?;
    loop {
        head = head[..end].trim_end();
        let rest = head.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == '$');
        match strip(rest.trim_end()) {
            Some((next, _)) if rest.len() < head.len() => {
                head = rest.trim_end();
                end = next;
            }
            _ => return Some((head[rest.len()..].to_string(), by_path)),
        }
    }
}

/// What the index knows about the rename target and about qualifiers.
struct Target<'a> {
    live: &'a LiveIndex,
    name: &'a str,
    path: &'a str,
    is_member: bool,
    /// Files, directories, namespaces and types that hold the target.
    holds: HashSet<String>,
    /// Everything a qualifier could name inside the project.
    names: HashSet<String>,
}

/// The file stem, directories and declared package or namespace of a file.
fn file_names(path: &str, file: &IndexedFile) -> Vec<String> {
    let path = path.rsplit_once('.').map_or(path, |(stem, _)| stem);
    let content = String::from_utf8_lossy(&file.content);
    let declared = content
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            line.strip_prefix("package ")
                .or_else(|| line.strip_prefix("namespace "))
        })
        .flat_map(|name| name.split(['.', '\\', ';', '{', ' ']));
    path.split('/')
        .chain(declared)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

impl<'a> Target<'a> {
    fn new(live: &'a LiveIndex, file: &IndexedFile, sym: &'a SymbolRecord, path: &'a str) -> Self {
        let mut holds: HashSet<String> = file_names(path, file).into_iter().collect();
        holds.extend(
            file.symbols
                .iter()
                .filter(|outer| {
                    outer.byte_range.0 < sym.byte_range.0 && sym.byte_range.1 <= outer.byte_range.1
                })
                .map(|outer| outer.name.clone()),
        );
        let mut names = HashSet::new();
        for (path, file) in live.files.iter() {
            names.extend(file_names(path, file));
            names.extend(file.symbols.iter().map(|symbol| symbol.name.clone()));
            if path.ends_with("Cargo.toml") {
                names.extend(
                    String::from_utf8_lossy(&file.content)
                        .lines()
                        .filter_map(|line| line.strip_prefix("name = "))
                        .map(|name| name.trim().trim_matches('"').replace('-', "_")),
                );
            }
        }
        Self {
            live,
            name: &sym.name,
            path,
            is_member: sym.kind == SymbolKind::Method
                || crate::live_index::enclosing_container_type(file, sym).is_some(),
            holds,
            names,
        }
    }

    fn goes_elsewhere(&self, file: &IndexedFile, imports: &Imports<'_>, start: usize) -> bool {
        let leads = |reference: &ReferenceRecord, wanted: Option<&str>| {
            // `use w::Widget` after `mod w;` names a module of this project.
            let root = reference
                .qualified_name
                .as_deref()
                .unwrap_or(&reference.name);
            (file.language == LanguageId::Rust
                && wanted.is_none()
                && root
                    .split("::")
                    .next()
                    .is_some_and(|root| self.names.contains(root)))
                || crate::live_index::import_leads_into_project(
                    &self.live.files,
                    file,
                    reference,
                    wanted,
                )
        };
        // A name inside an import statement follows that statement.
        let mut here = imports
            .iter()
            .filter(|(_, statement)| statement.contains(&start))
            .peekable();
        if here.peek().is_some() {
            return !here.any(|(reference, _)| leads(reference, None));
        }
        let bound = |name: &str| {
            imports
                .iter()
                .filter(|(reference, statement)| {
                    binds(&file.content[statement.clone()], name)
                        || file.alias_map.get(name) == Some(&reference.name)
                })
                .map(|(reference, _)| *reference)
                .collect::<Vec<_>>()
        };
        let Some((root, by_path)) = qualifier(file, start) else {
            // Go imports bind package names, never a bare function or type.
            let imported = bound(self.name);
            return file.language != LanguageId::Go
                && !imported.is_empty()
                && !imported.iter().any(|reference| leads(reference, None));
        };
        if matches!(
            root.as_str(),
            "crate" | "self" | "super" | "this" | "$this" | "Self" | "cls" | "base" | "static"
        ) {
            return false;
        }
        let imported = bound(&root);
        if !imported.is_empty() && !imported.iter().any(|reference| leads(reference, None)) {
            return true;
        }
        // `use w::Widget as W` leaves only its alias behind.
        let original = file.alias_map.get(&root).unwrap_or(&root);
        let original = original.split("::").next().unwrap_or(original);
        let unknown = imported.is_empty()
            && !matches!(original, "crate" | "self" | "super")
            && !self.names.contains(original);
        let value = !by_path && !root.starts_with(char::is_uppercase);
        if self.is_member {
            // A member may be reached through any value.
            unknown && !value
        } else if by_path {
            unknown
        } else {
            // A free item is reached through a value only if that is its module.
            !self.holds.contains(&root)
                && !imported
                    .iter()
                    .any(|reference| leads(reference, Some(self.path)))
        }
    }
}

/// The MCP dry-run presentation, reusable by the embedded preview after its
/// own output-safety and byte-budget checks.
pub(crate) fn render_rename_preview(
    live: &LiveIndex,
    plan: &RenamePlan,
    old_name: &str,
    new_name: &str,
) -> String {
    const MAX_PREVIEW_SITES_PER_FILE: usize = 10;
    let total_confident: usize = plan.by_file.values().map(Vec::len).sum();
    let mut lines = vec![format!("Dry run: `{old_name}` → `{new_name}`")];
    lines.push(format!(
        "\n── Confident matches (will be applied) — {} site(s) across {} file(s) ──",
        total_confident,
        plan.by_file.len(),
    ));
    let mut sorted_files: Vec<_> = plan.by_file.iter().collect();
    sorted_files.sort_by_key(|(path, _)| (*path).clone());
    for (path, ranges) in sorted_files {
        lines.push(format!("  {} ({} site(s))", path, ranges.len()));
        if let Some(file) = live.capture_shared_file(path) {
            let content = String::from_utf8_lossy(&file.content);
            let mut ascending = ranges.clone();
            ascending.sort_by_key(|(start, _)| *start);
            for (start, _) in ascending.iter().take(MAX_PREVIEW_SITES_PER_FILE) {
                let line_no = file.content[..(*start as usize).min(file.content.len())]
                    .iter()
                    .filter(|&&byte| byte == b'\n')
                    .count()
                    + 1;
                let src_line = content.lines().nth(line_no - 1).unwrap_or("").trim();
                lines.push(format!("    L{line_no}: {src_line}"));
            }
            let overflow = ranges.len().saturating_sub(MAX_PREVIEW_SITES_PER_FILE);
            if overflow > 0 {
                lines.push(format!("    … and {overflow} more"));
            }
        }
    }
    if !plan.uncertain_lines.is_empty() {
        lines.push(format!(
            "\n── Uncertain matches (NOT applied — review manually) — {} site(s) ──",
            plan.uncertain_lines.len(),
        ));
        lines.extend(plan.uncertain_lines.iter().cloned());
    }
    lines.join("\n")
}

#[cfg(all(test, feature = "server"))]
mod library_call_tests {
    use crate::domain::index::LanguageId;
    use crate::live_index::LiveIndex;
    use crate::live_index::store::IndexedFile;
    use crate::protocol::edit::{BatchRenameInput, execute_batch_rename};

    /// A `^` marks an occurrence that must be renamed; `listed` are the
    /// `path:line` sites that must be shown as uncertain and left alone. The
    /// first file defines the name.
    struct Case {
        name: &'static str,
        files: &'static [(&'static str, &'static str)],
        listed: &'static [&'static str],
    }

    const CASES: &[Case] = &[
        Case {
            name: "Command",
            files: &[(
                "g/exec.go",
                r#"package g
import "os/exec"
func ^Command(n string) string { return n }
func run() {
	_ = ^Command("own")
	exec.Command("lib")
}
"#,
            )],
            listed: &["g/exec.go:6"],
        },
        Case {
            name: "New",
            files: &[
                (
                    "errors/errors.go",
                    r#"package errors
func ^New(s string) error { return nil }
"#,
                ),
                (
                    "main.go",
                    r#"package main
import "errors"
func f() { errors.New("x") }
"#,
                ),
            ],
            listed: &["main.go:3"],
        },
        Case {
            name: "dumps",
            files: &[(
                "app/json.py",
                r#"def ^dumps(x):
    return x

def run():
    import json
    json.dumps(1)
    ^dumps(2)
"#,
            )],
            listed: &["app/json.py:6"],
        },
        Case {
            name: "dumps",
            files: &[
                (
                    "util.py",
                    r#"def ^dumps(x):
    return x
"#,
                ),
                (
                    "main.py",
                    r#"from json import dumps
dumps(1)
"#,
                ),
                (
                    "own.py",
                    r#"import json
import util
import util as u
json.dumps(1)
util.^dumps(2)
u.^dumps(3)
"#,
                ),
                (
                    "many.py",
                    r#"from util import (
    ^dumps,
)
^dumps(4)
"#,
                ),
            ],
            listed: &["main.py:1", "main.py:2", "own.py:4"],
        },
        Case {
            name: "join",
            files: &[
                (
                    "util.ts",
                    r#"export function ^join(a: string) { return a; }
"#,
                ),
                (
                    "main.ts",
                    r#"import path from "path";
import * as u from "./util";
import { ^join } from "./util";
export function run() {
  path.join("a");
  ["a"].join(",");
  u.^join("b");
  ^join("c");
}
"#,
                ),
            ],
            listed: &["main.ts:5", "main.ts:6"],
        },
        Case {
            name: "read",
            files: &[
                (
                    "src/util.rs",
                    r#"pub fn ^read(p: u32) {}
"#,
                ),
                (
                    "src/lib.rs",
                    r#"mod util;
use std::fs;
use crate::util::^read;
fn f(p: u32) {
    fs::read(p);
    std::fs::read(p);
    util::^read(p);
    crate::util::^read(p);
    ^read(p);
}
"#,
                ),
            ],
            listed: &["src/lib.rs:5", "src/lib.rs:6"],
        },
        Case {
            name: "max",
            files: &[
                (
                    "src/lib.rs",
                    r#"pub fn ^max(a: u32, b: u32) -> u32 { a + b }
"#,
                ),
                (
                    "src/other.rs",
                    r#"use std::cmp::max;
fn f() { max(1, 2); }
"#,
                ),
            ],
            listed: &["src/other.rs:1", "src/other.rs:2"],
        },
        Case {
            name: "format",
            files: &[
                (
                    "com/acme/core/Util.java",
                    r#"package com.acme.core;
public class Util {
  public static void ^format(int x) {}
}
"#,
                ),
                (
                    "Main.java",
                    r#"import com.acme.core.Util;
class Main {
  void f() {
    Util.^format(1);
    String.format("a");
  }
}
"#,
                ),
            ],
            listed: &["Main.java:5"],
        },
        Case {
            name: "Combine",
            files: &[
                (
                    "Util.cs",
                    r#"namespace Acme {
  public class Util {
    public static void ^Combine() {}
  }
}
"#,
                ),
                (
                    "Main.cs",
                    r#"using System.IO;
using U = Acme.Util;
class Main {
  void F() {
    U.^Combine();
    Acme.Util.^Combine();
    Path.Combine();
  }
}
"#,
                ),
            ],
            listed: &["Main.cs:7"],
        },
        Case {
            name: "Run",
            files: &[
                (
                    "core/core.go",
                    r#"package core
func ^Run() {}
"#,
                ),
                (
                    "main.go",
                    r#"package main
import "m/core"
func f() { core.^Run() }
"#,
                ),
                (
                    "alias.go",
                    r#"package main
import c "m/core"
func g() { c.^Run() }
"#,
                ),
                (
                    "dot.go",
                    r#"package main
import . "m/core"
func h() { ^Run() }
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "listen",
            files: &[(
                "s.go",
                r#"package p
type server struct{}
func (s *server) ^listen() {}
func (s *server) run() { s.^listen() }
"#,
            )],
            listed: &[],
        },
        Case {
            name: "parse",
            files: &[
                (
                    "pkg/util.py",
                    r#"def ^parse():
    pass
"#,
                ),
                (
                    "pkg/__init__.py",
                    r#"from .util import ^parse
"#,
                ),
                (
                    "main.py",
                    r#"import pkg
from pkg import ^parse
pkg.^parse()
^parse()
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "make",
            files: &[
                (
                    "util.py",
                    r#"class Foo:
    @classmethod
    def ^make(cls):
        cls.^make()
"#,
                ),
                (
                    "main.py",
                    r#"from util import Foo as F
F.^make()
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "create",
            files: &[
                (
                    "models.py",
                    r#"class User:
    def ^create():
        pass
"#,
                ),
                (
                    "main.py",
                    r#"import models
models.User.^create()
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "parse",
            files: &[
                (
                    "src/inner.rs",
                    r#"pub fn ^parse() {}
"#,
                ),
                (
                    "src/lib.rs",
                    r#"pub mod inner;
pub use inner::^parse;
pub fn f() { crate::^parse(); }
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "make",
            files: &[(
                "src/lib.rs",
                r#"pub fn ^make() {}
pub fn f() { self::^make(); }
"#,
            )],
            listed: &[],
        },
        Case {
            name: "new",
            files: &[
                (
                    "src/w.rs",
                    r#"pub struct Widget;
impl Widget {
    pub fn ^new() -> Self { Widget }
}
"#,
                ),
                (
                    "src/lib.rs",
                    r#"mod w;
use w::Widget as W;
fn f() { W::^new(); }
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "new",
            files: &[
                (
                    "src/w.rs",
                    r#"pub struct Widget;
impl Widget {
    pub fn ^new() -> Self { Widget }
}
"#,
                ),
                (
                    "src/lib.rs",
                    r#"mod w;
use w::Widget;
fn f() { Widget::^new(); }
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "read",
            files: &[
                ("src/util.rs", "pub fn ^read(p: u32) {}\n"),
                (
                    "src/lib.rs",
                    r#"mod util;
use std::fs as files;
fn f() { files::read("x"); }
"#,
                ),
            ],
            listed: &["src/lib.rs:3"],
        },
        Case {
            name: "Widget",
            files: &[
                (
                    "src/lib.rs",
                    r#"pub struct ^Widget;
"#,
                ),
                (
                    "src/main.rs",
                    r#"use crate::^Widget;
fn make() -> ^Widget {
    todo!()
}
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "f",
            files: &[(
                "Outer.java",
                r#"class Outer {
  static class Inner {
    static void ^f() {}
  }
  void g() { Outer.Inner.^f(); }
}
"#,
            )],
            listed: &[],
        },
    ];

    #[test]
    fn only_hits_that_lead_to_the_target_are_written() {
        let mut wrong = Vec::new();
        for case in CASES {
            let label = format!("{} in {}", case.name, case.files[0].0);
            let dir = tempfile::tempdir().unwrap();
            let handle = LiveIndex::empty();
            for (path, marked) in case.files {
                let source = marked.replace('^', "");
                let full = dir.path().join(path);
                std::fs::create_dir_all(full.parent().unwrap()).unwrap();
                std::fs::write(full, &source).unwrap();
                let extension = path.rsplit('.').next().unwrap();
                let language = LanguageId::from_extension(extension).unwrap();
                let parsed = crate::parsing::process_file(path, source.as_bytes(), language);
                handle.update_file(
                    path.to_string(),
                    IndexedFile::from_parse_result(parsed, source.into_bytes()),
                );
            }
            let mut input = BatchRenameInput {
                project: None,
                path: case.files[0].0.to_string(),
                name: case.name.to_string(),
                new_name: "renamed_x".to_string(),
                kind: None,
                symbol_line: None,
                dry_run: Some(true),
                idempotency_key: None,
                code_only: None,
                working_directory: None,
            };
            let preview = match execute_batch_rename(&handle, dir.path(), None, &input) {
                Ok((preview, _)) => preview,
                Err(error) => {
                    wrong.push(format!("{label}: {error}"));
                    continue;
                }
            };
            let mut listed: Vec<&str> = preview
                .split_once("Uncertain matches")
                .map(|(_, uncertain)| {
                    uncertain
                        .lines()
                        .filter_map(|line| line.strip_prefix("  "))
                        .filter_map(|line| line.split_whitespace().next())
                        .collect()
                })
                .unwrap_or_default();
            listed.sort_unstable();
            if listed != case.listed {
                wrong.push(format!("{label}: listed {listed:?}\n{preview}"));
            }

            input.dry_run = None;
            if let Err(error) = execute_batch_rename(&handle, dir.path(), None, &input) {
                wrong.push(format!("{label}: {error}"));
                continue;
            }
            for (path, marked) in case.files {
                let expected = marked.replace(&format!("^{}", case.name), "renamed_x");
                let written = std::fs::read_to_string(dir.path().join(path)).unwrap();
                if written != expected {
                    wrong.push(format!("{label}: {path}\n{written}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_function_values_are_listed_but_never_written() {
        for source in [
            "fn port() {}\nfn run() { use ext::x as port; listen(port); }\n",
            "fn port() {}\nfn run(v: V) { v.map(port); }\n",
        ] {
            let handle = LiveIndex::empty();
            let parsed =
                crate::parsing::process_file("src/a.rs", source.as_bytes(), LanguageId::Rust);
            handle.update_file(
                "src/a.rs".to_string(),
                IndexedFile::from_parse_result(parsed, source.as_bytes().to_vec()),
            );
            let live = handle.read();
            let file = live.get_file("src/a.rs").unwrap();
            let symbol = file.symbols.iter().find(|s| s.name == "port").unwrap();
            let input = RenamePlanInput {
                path: "src/a.rs".to_string(),
                name: "port".to_string(),
                code_only: false,
            };
            let plan = build_rename_plan(&live, file, symbol, &input).unwrap();
            assert_eq!(plan.by_file["src/a.rs"], vec![(3, 7)], "{source}");
            assert_eq!(plan.uncertain_lines.len(), 1, "{source}");
            assert!(
                plan.uncertain_lines[0].starts_with("  src/a.rs:2 "),
                "{source}"
            );
        }
    }
}

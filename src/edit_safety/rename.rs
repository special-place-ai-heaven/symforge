//! Shared reference-aware rename planner for MCP and Embed. The caller supplies
//! a resolved definition from its own admitted source, then this planner applies
//! the same ambiguity, qualifier and overlap rules before any write.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use tree_sitter::{Node, Tree};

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
    let project = Project::new(live, file, sym);
    for (path, ranges) in by_file.iter_mut() {
        let Some(other) = live.get_file(path) else {
            continue;
        };
        let imports = import_statements(other);
        let tree = OnceCell::new();
        ranges.retain(|&range| {
            let keep = (*path == input.path && range == def_name_range)
                || !project.goes_elsewhere(other, &imports, &tree, &input.name, range.0 as usize);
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

/// Languages whose imports bind names, so that a file shows where a qualifier
/// leads. Elsewhere an import only loads a file.
fn imports_bind_names(language: &LanguageId) -> bool {
    use LanguageId::{CSharp, Go, Java, JavaScript, Kotlin, Php, Python, Rust, TypeScript};
    matches!(
        language,
        CSharp | Go | Java | JavaScript | Kotlin | Php | Python | Rust | TypeScript
    )
}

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

/// Whether `statement` binds `name`: the word, not a step of a path, nor what
/// is given another name.
fn binds(statement: &[u8], name: &str) -> bool {
    let text = String::from_utf8_lossy(statement);
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    !name.is_empty()
        && text.match_indices(name).any(|(at, _)| {
            let after = &text[at + name.len()..];
            !text[..at].ends_with(word)
                && !after.starts_with(word)
                && !after.starts_with(['.', ':', '/'])
                && !after.trim_start().starts_with("as ")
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

/// The C# namespaces `file` declares.
fn scopes(file: &IndexedFile) -> Vec<String> {
    String::from_utf8_lossy(&file.content)
        .lines()
        .filter_map(|line| line.trim().strip_prefix("namespace "))
        .filter_map(|name| name.split([';', '{', ' ']).next().map(str::to_string))
        .collect()
}

/// The syntax tree of `file`, parsed once into `tree`.
fn syntax<'t>(file: &IndexedFile, tree: &'t OnceCell<Option<Tree>>) -> Option<&'t Tree> {
    tree.get_or_init(|| {
        let source = std::str::from_utf8(&file.content).ok()?;
        let tsx = LanguageId::is_tsx_path(&file.relative_path);
        crate::parsing::parse_source_tree(source, &file.language, tsx).ok()
    })
    .as_ref()
}

/// Nodes that bound where a local name or parameter is visible.
const SCOPES: [&str; 15] = [
    "function_definition",
    "lambda",
    "module",
    "class_definition",
    "statement_block",
    "program",
    "function_declaration",
    "function_expression",
    "generator_function_declaration",
    "generator_function",
    "arrow_function",
    "method_definition",
    "for_statement",
    "for_in_statement",
    "switch_body",
];

/// Reads from a syntax tree whether a call is made on the type `owner`.
struct Proof<'a> {
    content: &'a [u8],
    root: Node<'a>,
    owner: &'a str,
}

impl<'a> Proof<'a> {
    fn is(&self, node: Node<'_>, text: &str) -> bool {
        self.content.get(node.byte_range()) == Some(text.as_bytes())
    }

    /// Whether `node` is a type written as the owner, `: Owner` included.
    fn names_owner(&self, node: Node<'_>) -> bool {
        self.content.get(node.byte_range()).is_some_and(|text| {
            String::from_utf8_lossy(text).trim_start_matches(':').trim() == self.owner
        })
    }

    /// Whether a Python `from x import *` may rebind any name in the file.
    fn has_wildcard_import(&self) -> bool {
        let mut pending = vec![self.root];
        while let Some(node) = pending.pop() {
            if node.kind() == "wildcard_import" {
                return true;
            }
            pending.extend(node.children(&mut node.walk()));
        }
        false
    }

    /// `Item::name` at `at`, where the nearest `Item` is a type parameter bound
    /// by the owner trait.
    fn type_parameter(&self, at: usize) -> bool {
        let Some(path) = self
            .root
            .named_descendant_for_byte_range(at, at + 1)
            .and_then(|node| node.parent())
            .filter(|parent| parent.kind() == "scoped_identifier")
            .and_then(|parent| parent.child_by_field_name("path"))
            .filter(|path| path.kind() == "identifier")
        else {
            return false;
        };
        let mut scope = path.parent();
        while let Some(node) = scope {
            if let Some(parameters) = node.child_by_field_name("type_parameters") {
                let declared =
                    parameters
                        .named_children(&mut parameters.walk())
                        .find(|parameter| {
                            parameter.child_by_field_name("name").is_some_and(|name| {
                                self.content.get(name.byte_range())
                                    == self.content.get(path.byte_range())
                            })
                        });
                if let Some(declared) = declared {
                    return declared
                        .child_by_field_name("bounds")
                        .is_some_and(|bounds| {
                            bounds
                                .named_children(&mut bounds.walk())
                                .any(|bound| self.is(bound, self.owner))
                        });
                }
            }
            scope = node.parent();
        }
        false
    }

    /// Whether the member named at `start..end` is read from a value of the
    /// owner type.
    fn receiver(&self, start: usize, end: usize) -> bool {
        let Some(object) = self
            .root
            .named_descendant_for_byte_range(start, end)
            .and_then(|name| name.parent())
            .and_then(|parent| match parent.kind() {
                "attribute" | "member_expression" => parent.child_by_field_name("object"),
                _ => None,
            })
            .filter(|object| object.end_byte() <= start)
        else {
            return false;
        };
        object.kind() == "identifier" && self.variable(object, start)
    }

    /// Whether every binding of `variable` in the file gives it the owner type
    /// and one of them is visible at `at`.
    fn variable(&self, variable: Node<'a>, at: usize) -> bool {
        let wanted = self.content.get(variable.byte_range());
        let mut visible = false;
        let mut pending = vec![self.root];
        while let Some(node) = pending.pop() {
            pending.extend(node.children(&mut node.walk()));
            if !matches!(
                node.kind(),
                "identifier"
                    | "shorthand_property_identifier"
                    | "shorthand_property_identifier_pattern"
            ) || self.content.get(node.byte_range()) != wanted
            {
                continue;
            }
            let Some(parent) = node.parent() else {
                return false;
            };
            let only_read = match parent.kind() {
                "attribute" | "member_expression" | "argument_list" | "arguments" => true,
                "dotted_name" => parent.parent().is_some_and(|import| {
                    import.child_by_field_name("module_name") == Some(parent)
                }),
                _ => false,
            };
            if only_read {
                continue;
            }
            if !self.gives_owner(parent, node) {
                return false;
            }
            let scope = std::iter::successors(Some(parent), |node| node.parent())
                .find(|node| SCOPES.contains(&node.kind()));
            visible |= scope.is_some_and(|scope| {
                scope.kind() != "class_definition" && scope.byte_range().contains(&at)
            });
        }
        visible
    }

    /// Whether `declaration` binds `name` to a value of the owner type.
    fn gives_owner(&self, declaration: Node<'a>, name: Node<'a>) -> bool {
        let field = |field: &str| declaration.child_by_field_name(field);
        match declaration.kind() {
            "assignment" | "variable_declarator" => {
                let (target, value) = if declaration.kind() == "assignment" {
                    ("left", "right")
                } else {
                    ("name", "value")
                };
                field(target) == Some(name)
                    && match field("type") {
                        Some(declared) => self.names_owner(declared),
                        None => field(value)
                            .and_then(|value| match value.kind() {
                                "call" => value.child_by_field_name("function"),
                                "new_expression" => value.child_by_field_name("constructor"),
                                _ => None,
                            })
                            .is_some_and(|made| self.is(made, self.owner)),
                    }
            }
            "typed_parameter"
            | "typed_default_parameter"
            | "required_parameter"
            | "optional_parameter" => {
                field("value") != Some(name)
                    && field("type").is_some_and(|declared| self.names_owner(declared))
            }
            _ => false,
        }
    }
}

/// What the project contains, to tell its own qualifiers and imports from a
/// library's. Whatever could be the project's own counts as its own.
struct Project {
    /// Every file, directory, declared namespace and symbol name, but variables.
    names: HashSet<String>,
    /// Every variable and constant.
    values: HashSet<String>,
    /// Every trailing part of a file path without extension, with the file when
    /// only one has it, and of a directory path.
    paths: HashMap<String, Option<String>>,
    /// Declared packages and namespaces, separated by `/`.
    declared: HashSet<String>,
    target_is_member: bool,
    target_in_trait: bool,
    target_path: String,
    /// The C# namespaces the target's file declares.
    scopes: Vec<String>,
    /// The project type the target is called on.
    owner: Option<String>,
    /// An extension is called on values of types the project does not declare.
    target_is_extension: bool,
}

impl Project {
    fn new(live: &LiveIndex, file: &IndexedFile, sym: &SymbolRecord) -> Self {
        let mut names = HashSet::new();
        let mut values = HashSet::new();
        let mut paths: HashMap<String, Option<String>> = HashMap::new();
        let mut declared = HashSet::new();
        for (path, file) in live.files.iter() {
            let stem = path
                .rsplit_once('.')
                .map_or(path.as_str(), |(stem, _)| stem);
            names.extend(stem.split('/').map(str::to_string));
            for symbol in &file.symbols {
                let kind = if is_value(symbol) {
                    &mut values
                } else {
                    &mut names
                };
                kind.insert(symbol.name.clone());
            }
            let mut whole = stem;
            while !whole.is_empty() {
                let of_file = whole.len() == stem.len();
                let mut tail = whole;
                loop {
                    paths
                        .entry(tail.to_string())
                        .and_modify(|only| {
                            if !of_file || only.as_deref() != Some(path.as_str()) {
                                *only = None;
                            }
                        })
                        .or_insert_with(|| of_file.then(|| path.clone()));
                    match tail.split_once('/') {
                        Some((_, rest)) => tail = rest,
                        None => break,
                    }
                }
                whole = whole.rsplit_once('/').map_or("", |(dir, _)| dir);
            }
            for line in String::from_utf8_lossy(&file.content).lines() {
                let line = line.trim();
                if let Some(name) = ["package ", "namespace "]
                    .iter()
                    .find_map(|keyword| line.strip_prefix(keyword))
                {
                    let name = name.split([';', '{', ' ']).next().unwrap_or_default();
                    let name = slashed(name);
                    names.extend(name.split('/').map(str::to_string));
                    declared.insert(name);
                } else if path.ends_with("Cargo.toml")
                    && let Some((key, name)) = line.split_once('=')
                    && key.trim() == "name"
                {
                    names.insert(name.trim().trim_matches('"').replace('-', "_"));
                }
            }
        }
        let target_is_extension = file.language == LanguageId::CSharp
            && file
                .content
                .get(sym.byte_range.0 as usize..sym.byte_range.1 as usize)
                .is_some_and(|text| {
                    String::from_utf8_lossy(text).contains(&format!("{}(this ", sym.name))
                });
        let enclosing = file
            .symbols
            .iter()
            .filter(|outer| {
                outer.byte_range.0 < sym.byte_range.0
                    && sym.byte_range.1 <= outer.byte_range.1
                    && outer.kind != SymbolKind::Variable
            })
            .max_by_key(|outer| outer.byte_range.0);
        let owner = enclosing
            .filter(|outer| {
                matches!(
                    outer.kind,
                    SymbolKind::Class
                        | SymbolKind::Struct
                        | SymbolKind::Enum
                        | SymbolKind::Interface
                        | SymbolKind::Trait
                )
            })
            .map(|outer| outer.name.clone());
        Self {
            target_in_trait: enclosing.is_some_and(|outer| outer.kind == SymbolKind::Trait),
            target_path: file.relative_path.clone(),
            scopes: scopes(file),
            owner,
            target_is_extension,
            names,
            values,
            paths,
            declared,
            target_is_member: sym.kind == SymbolKind::Method
                || file.symbols.iter().any(|outer| {
                    outer.byte_range.0 < sym.byte_range.0
                        && sym.byte_range.1 <= outer.byte_range.1
                        && !matches!(outer.kind, SymbolKind::Module | SymbolKind::Function)
                }),
        }
    }

    /// Whether the import `spec` in `importer` could lead into the project.
    fn could_hold(&self, importer: &IndexedFile, spec: &str, name: &str) -> bool {
        let spec = spec.trim_matches(['"', '\'', '`', ' ', ';']);
        if spec.is_empty() || spec.starts_with(['.', '/', '~', '#', '@', '\\', '$']) {
            return true;
        }
        let spec = match importer.language {
            LanguageId::Go | LanguageId::JavaScript | LanguageId::TypeScript => spec.to_string(),
            _ => slashed(spec),
        };
        let steps: Vec<&str> = spec.split('/').collect();
        if importer.language == LanguageId::Go {
            // Only the standard library has no dot in the first step; a package
            // is a directory, or is declared under another name.
            let last = steps[steps.len() - 1];
            return (steps.len() > 1 && self.paths.get(last).is_some_and(Option::is_none))
                || (steps[0].contains('.') && self.declared.contains(name));
        }
        if matches!(steps[0], "crate" | "self" | "super") || self.declared.contains(steps[0]) {
            return true;
        }
        if importer.language == LanguageId::Rust && self.names.contains(steps[0]) {
            return true;
        }
        // `com` or `System` alone says nothing where names start that widely.
        let needed = match importer.language {
            LanguageId::Java | LanguageId::Kotlin | LanguageId::CSharp | LanguageId::Php => {
                steps.len().min(2)
            }
            _ => 1,
        };
        (needed..=steps.len()).any(|count| {
            let part = steps[..count].join("/");
            self.declared.contains(&part)
                || self
                    .paths
                    .get(&part)
                    .is_some_and(|only| only.as_ref() != Some(&importer.relative_path))
        })
    }

    /// `Some(own)` when imports in `file` bind `word`.
    fn bound(&self, file: &IndexedFile, imports: &Imports<'_>, word: &str) -> Option<bool> {
        let mut bindings = imports
            .iter()
            .filter(|(_, statement)| {
                let statement = &file.content[statement.clone()];
                // `using A.B;` opens a namespace and binds no name.
                binds(statement, word)
                    && (file.language != LanguageId::CSharp || statement.contains(&b'='))
            })
            .peekable();
        bindings.peek()?;
        Some(bindings.any(|(reference, statement)| {
            if file.content[statement.clone()].starts_with(b"from .") {
                return true;
            }
            let text = file
                .content
                .get(reference.byte_range.0 as usize..reference.byte_range.1 as usize)
                .map(String::from_utf8_lossy)
                .unwrap_or_default();
            let spec = match &reference.qualified_name {
                Some(path) => path.as_str(),
                None if text.contains(['/', '\\', ':', '.']) => text.as_ref(),
                None => reference.name.as_str(),
            };
            self.could_hold(file, spec, word)
        }))
    }

    /// Whether the hit at `start` is listed instead of written: `file` shows that
    /// it leads elsewhere and nothing in it proves it to be the target, or it is
    /// a Kotlin call on a receiver, whose type a file does not settle.
    fn goes_elsewhere(
        &self,
        file: &IndexedFile,
        imports: &Imports<'_>,
        tree: &OnceCell<Option<Tree>>,
        name: &str,
        start: usize,
    ) -> bool {
        let in_import = imports
            .iter()
            .any(|(_, statement)| statement.contains(&start));
        // In `app.Conn::class` the name is a type, not a call.
        let before_path = file
            .content
            .get(start + name.len()..)
            .is_some_and(|after| after.trim_ascii_start().starts_with(b"::"));
        if file.language == LanguageId::Kotlin
            && !before_path
            && syntax(file, tree).is_none_or(|tree| {
                tree.root_node()
                    .named_descendant_for_byte_range(start, start + name.len())
                    .and_then(|node| node.parent())
                    .is_some_and(|parent| {
                        parent.kind() == "navigation_suffix"
                            && parent
                                .children(&mut parent.walk())
                                .all(|child| child.kind() != "::")
                    })
            })
        {
            return true;
        }
        self.seems_elsewhere(file, imports, name, start)
            && (in_import || !self.is_proven(file, imports, tree, name, start))
    }

    /// Whether the import `statement` in `importer` takes `owner`, under its own
    /// name, from the target's file. A re-export or an alias is no proof.
    fn imports_owner(&self, importer: &IndexedFile, statement: &str, owner: &str) -> bool {
        let statement = statement.trim();
        let stem = self
            .target_path
            .rsplit_once('.')
            .map_or(self.target_path.as_str(), |(stem, _)| stem);
        // `a.ts` beside `a.js` leaves open which of them is meant.
        if self.paths.get(stem) != Some(&Some(self.target_path.clone()))
            || statement.contains(&format!(" as {owner}"))
        {
            return false;
        }
        let dir = importer
            .relative_path
            .rsplit_once('/')
            .map_or("", |(dir, _)| dir);
        let below = |dir: &str, spec: &str| {
            let mut steps: Vec<&str> = dir.split('/').filter(|step| !step.is_empty()).collect();
            for step in spec.split('/') {
                match step {
                    "" | "." => {}
                    ".." => {
                        steps.pop()?;
                    }
                    step => steps.push(step),
                }
            }
            Some(steps.join("/"))
        };
        match importer.language {
            LanguageId::Python => {
                let Some(spec) = statement
                    .strip_prefix("from ")
                    .and_then(|rest| rest.split_whitespace().next())
                else {
                    return false;
                };
                let module = stem.strip_suffix("/__init__").unwrap_or(stem);
                let steps = spec.trim_start_matches('.');
                let path = steps.replace('.', "/");
                match spec.len() - steps.len() {
                    0 => module == path || module.strip_prefix("src/") == Some(path.as_str()),
                    dots => {
                        below(dir, &format!("{}{path}", "../".repeat(dots - 1))).as_deref()
                            == Some(module)
                    }
                }
            }
            LanguageId::JavaScript | LanguageId::TypeScript => {
                let parts: Vec<&str> = statement.split(['"', '\'']).collect();
                let &[names, spec, _] = parts.as_slice() else {
                    return false;
                };
                let braced = names
                    .split_once('{')
                    .and_then(|(_, names)| names.split_once('}'))
                    .is_some_and(|(names, _)| {
                        !names.contains(':') && binds(names.as_bytes(), owner)
                    });
                let spec = [".js", ".jsx", ".ts", ".tsx", ".mjs", ".mts"]
                    .iter()
                    .find_map(|extension| spec.strip_suffix(extension))
                    .unwrap_or(spec);
                let module = stem.strip_suffix("/index").unwrap_or(stem);
                braced
                    && spec.starts_with('.')
                    && below(dir, spec).is_some_and(|path| path == stem || path == module)
            }
            LanguageId::Rust => {
                let Some(steps) = statement
                    .strip_prefix("use crate::")
                    .and_then(|rest| rest.strip_suffix(&format!("::{owner};")))
                else {
                    return false;
                };
                let root = importer
                    .relative_path
                    .find("src/")
                    .map_or("", |at| &importer.relative_path[..at + 4]);
                let module = stem.strip_suffix("/mod").unwrap_or(stem);
                !root.is_empty() && module == format!("{root}{}", steps.replace("::", "/"))
            }
            _ => false,
        }
    }

    fn is_proven(
        &self,
        file: &IndexedFile,
        imports: &Imports<'_>,
        tree: &OnceCell<Option<Tree>>,
        name: &str,
        start: usize,
    ) -> bool {
        if file.language == LanguageId::CSharp {
            let word = qualifier(file, start).map_or(name.to_string(), |(root, _)| root);
            let aliased = imports.iter().any(|(_, statement)| {
                let text = String::from_utf8_lossy(&file.content[statement.clone()]);
                text.split_once('=')
                    .is_some_and(|(alias, _)| binds(alias.as_bytes(), &word))
            });
            return !aliased
                && (word == name || self.owner.as_ref() == Some(&word))
                && self.shares_scope(file);
        }
        let Some(owner) = self.owner.as_deref() else {
            return false;
        };
        let declared = file
            .symbols
            .iter()
            .filter(|symbol| symbol.name == owner)
            .count();
        let own_file = file.relative_path == self.target_path;
        let mut bindings = imports
            .iter()
            .map(|(_, statement)| String::from_utf8_lossy(&file.content[statement.clone()]))
            .filter(|statement| binds(statement.as_bytes(), owner))
            .peekable();
        let trusted = if own_file {
            declared == 1 && bindings.peek().is_none()
        } else {
            declared == 0
                && bindings.peek().is_some()
                && bindings.all(|statement| self.imports_owner(file, &statement, owner))
        };
        if !trusted {
            return false;
        }
        let Some(tree) = syntax(file, tree) else {
            return false;
        };
        let proof = Proof {
            content: &file.content,
            root: tree.root_node(),
            owner,
        };
        if proof.has_wildcard_import() {
            return false;
        }
        match file.language {
            LanguageId::Rust => self.target_in_trait && proof.type_parameter(start),
            LanguageId::Python | LanguageId::JavaScript | LanguageId::TypeScript => {
                proof.receiver(start, start + name.len())
            }
            _ => false,
        }
    }

    fn shares_scope(&self, file: &IndexedFile) -> bool {
        !self.scopes.is_empty() && scopes(file) == self.scopes
    }

    /// Whether `file` itself shows that the name at `start` is not the
    /// project's. `name` is the renamed symbol's.
    fn seems_elsewhere(
        &self,
        file: &IndexedFile,
        imports: &Imports<'_>,
        name: &str,
        start: usize,
    ) -> bool {
        if !imports_bind_names(&file.language) {
            return false;
        }
        let bound = |word: &str| self.bound(file, imports, word);
        let in_import = imports
            .iter()
            .any(|(_, statement)| statement.contains(&start));
        let Some((root, by_path)) = qualifier(file, start).filter(|_| !in_import) else {
            // Go imports bind package names, never a bare function or type.
            return file.language != LanguageId::Go && bound(name) == Some(false);
        };
        if matches!(
            root.as_str(),
            "crate"
                | "$crate"
                | "self"
                | "super"
                | "this"
                | "$this"
                | "Self"
                | "cls"
                | "base"
                | "parent"
                | "static"
        ) {
            return false;
        }
        if self.target_is_extension {
            return false;
        }
        if let Some(own) = bound(&root) {
            return !own;
        }
        let text = String::from_utf8_lossy(&file.content);
        let loaded = |line: &str| line.contains("require(") || line.contains("import(");
        if root.is_empty() {
            // The result of an expression has no free functions.
            let before = text.get(..start).unwrap_or_default();
            let line = before.rsplit('\n').next().unwrap_or_default();
            return !by_path && !self.target_is_member && !loaded(line);
        }
        let original = file.alias_map.get(&root).unwrap_or(&root);
        // A variable holds the function only if it is given it.
        let given = file.symbols.iter().any(|symbol| {
            symbol.name == root
                && is_value(symbol)
                && file
                    .content
                    .get(symbol.byte_range.0 as usize..symbol.byte_range.1 as usize)
                    .is_some_and(|declaration| binds(declaration, name))
        }) || text
            .match_indices(&format!("{root}.{name}"))
            .any(|(at, found)| {
                let after = text[at + found.len()..].trim_start();
                after.starts_with('=') && !after.starts_with("==")
            });
        if given
            || self.names.contains(original)
            || text
                .lines()
                .any(|line| loaded(line) && binds(line.as_bytes(), &root))
        {
            return false;
        }
        // A single capital is a type parameter; any value may hold a member, a
        // property written like a type included.
        let property = || {
            text.match_indices(&root).any(|(at, _)| {
                (at == 0 || text[..at].ends_with([' ', '\t', '\n']))
                    && text[at + root.len()..]
                        .trim_start()
                        .starts_with(['{', '=', ';'])
            })
        };
        let type_like = root.len() > 1
            && root.starts_with(char::is_uppercase)
            && !self.values.contains(&root)
            && !property();
        by_path && root.len() > 1 || type_like || !by_path && !self.target_is_member
    }
}

/// A variable, or a constant that is not written like a type.
fn is_value(symbol: &SymbolRecord) -> bool {
    symbol.kind == SymbolKind::Variable
        || symbol.kind == SymbolKind::Constant
            && symbol.name.starts_with(|c: char| c.is_lowercase())
}

/// `path` with every language's separator as `/`.
fn slashed(path: &str) -> String {
    path.replace("::", "/").replace(['.', '\\'], "/")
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
            name: "push_job",
            files: &[
                (
                    "jobs.py",
                    r#"class JobQueue:
    def ^push_job(self):
        pass
"#,
                ),
                (
                    "main.py",
                    r#"from queue import Queue
from jobs import JobQueue
queue = JobQueue()
queue.^push_job()
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "publish",
            files: &[
                (
                    "bus.ts",
                    r#"export class Bus {
  ^publish(): void {}
}
"#,
                ),
                (
                    "main.ts",
                    r#"import x from "events";
import { Bus } from "./bus";
const events = new Bus();
events.^publish();
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "Timer",
            files: &[
                (
                    "Timer.cs",
                    r#"namespace App;
public class ^Timer { }
"#,
                ),
                (
                    "Main.cs",
                    r#"using SysTimer = System.Timers.Timer;
namespace App;
class M {
    ^Timer own = new ^Timer();
    SysTimer other = new SysTimer();
}
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "build",
            files: &[(
                "src/lib.rs",
                r#"pub trait Build {
    fn ^build() {}
}
pub fn make<Item: Build>() { Item::^build(); }
pub struct Maker<Item>(Item);
impl<Item: Build> Maker<Item> {
    pub fn go() { Item::^build(); }
}
pub fn other() { Item::build(); }
"#,
            )],
            listed: &["src/lib.rs:9"],
        },
        Case {
            name: "shout",
            files: &[
                (
                    "Ext.kt",
                    r#"package app
fun String.^shout(): String = this.uppercase()
"#,
                ),
                (
                    "Main.kt",
                    r#"package app
fun f(name: String) {
    name.shout()
    "x".shout()
    name?.shout()
}
"#,
                ),
            ],
            listed: &["Main.kt:3", "Main.kt:4", "Main.kt:5"],
        },
        Case {
            name: "open",
            files: &[
                (
                    "Box.kt",
                    r#"package app
class Box {
    fun ^open() {}
    fun again() { this.open() }
}
"#,
                ),
                (
                    "Main.kt",
                    r#"package app
import java.nio.file.Files
fun f(b: Box) {
    b.open()
    Files.open()
}
"#,
                ),
            ],
            listed: &["Box.kt:4", "Main.kt:4", "Main.kt:5"],
        },
        Case {
            name: "show",
            files: &[
                (
                    "Ext.kt",
                    r#"package app
fun View.^show() {}
"#,
                ),
                (
                    "Main.kt",
                    r#"package app
fun f(c: Context) {
    Toast.makeText(c, "x", 0).show()
}
"#,
                ),
            ],
            listed: &["Main.kt:3"],
        },
        Case {
            name: "close",
            files: &[
                (
                    "Conn.kt",
                    r#"package app
class Conn {
    fun ^close() {}
}
"#,
                ),
                (
                    "Main.kt",
                    r#"package app
fun f(inputStream: InputStream) {
    inputStream.close()
    inputStream.apply { this.close() }
}
"#,
                ),
            ],
            listed: &["Main.kt:3", "Main.kt:4"],
        },
        Case {
            name: "close",
            files: &[
                (
                    "Conn.kt",
                    r#"package app
class Conn
fun Conn.^close() {}
"#,
                ),
                (
                    "Main.kt",
                    r#"package app
fun f(s: InputStream) {
    val conn = Conn()
    conn.close()
    s.close()
}
"#,
                ),
            ],
            listed: &["Main.kt:4", "Main.kt:5"],
        },
        Case {
            name: "close",
            files: &[
                (
                    "Conn.kt",
                    r#"package app
class Conn {
    fun ^close() {}
}
"#,
                ),
                (
                    "Main.kt",
                    r#"package app
import java.sql.*
fun f(conn: Conn) {
    conn.close()
}
"#,
                ),
            ],
            listed: &["Main.kt:4"],
        },
        Case {
            name: "close",
            files: &[(
                "Conn.kt",
                r#"package app
class Conn {
    fun ^close() {}
    val other = object : Closeable { fun g() { this.close() } }
    companion object { fun h() { this.close() } }
}
"#,
            )],
            listed: &["Conn.kt:4", "Conn.kt:5"],
        },
        Case {
            name: "close",
            files: &[
                (
                    "Conn.kt",
                    r#"package app
class Conn {
    fun ^close() {}
}
"#,
                ),
                (
                    "Main.kt",
                    r#"package app
fun f(h: Holder, conn: Conn) {
    with(h) { conn.close() }
    h.let { it.close() }
}
"#,
                ),
            ],
            listed: &["Main.kt:3", "Main.kt:4"],
        },
        Case {
            name: "Builder",
            files: &[
                (
                    "Req.kt",
                    r#"package app
class Req {
    class ^Builder
}
"#,
                ),
                (
                    "Main.kt",
                    r#"package app
fun f() {
    Req.Builder()
    Request.Builder()
}
"#,
                ),
            ],
            listed: &["Main.kt:3", "Main.kt:4"],
        },
        Case {
            name: "put",
            files: &[
                (
                    "jobs.py",
                    r#"class JobQueue:
    def ^put(self, item):
        pass
"#,
                ),
                (
                    "b.py",
                    r#"from queue import Queue
class JobQueue(Queue):
    pass
"#,
                ),
                (
                    "main.py",
                    r#"from queue import Empty
from b import JobQueue
queue = JobQueue()
queue.put(1)
"#,
                ),
            ],
            listed: &["main.py:4"],
        },
        Case {
            name: "publish",
            files: &[
                (
                    "bus.ts",
                    r#"export class Bus {
  ^publish(): void {}
}
"#,
                ),
                (
                    "other.ts",
                    r#"import { EventEmitter } from "events";
export class Bus extends EventEmitter {}
"#,
                ),
                (
                    "main.ts",
                    r#"import { once } from "events";
import { Bus } from "./other";
const events = new Bus();
events.publish();
"#,
                ),
            ],
            listed: &["main.ts:4"],
        },
        Case {
            name: "close",
            files: &[(
                "Conn.kt",
                r#"package app
class Conn {
    fun ^close() {}
    fun all(list: List<Int>) { list.forEach(this::^close) }
}
"#,
            )],
            listed: &[],
        },
        Case {
            name: "put",
            files: &[
                (
                    "jobs.py",
                    r#"class JobQueue:
    def ^put(self, item):
        pass
"#,
                ),
                (
                    "main.py",
                    r#"from queue import Empty
from jobs import JobQueue
from lib import *  # noqa
queue = JobQueue()
queue.put(1)
"#,
                ),
            ],
            listed: &["main.py:5"],
        },
        Case {
            name: "Conn",
            files: &[
                (
                    "Conn.kt",
                    r#"package app
class ^Conn
"#,
                ),
                (
                    "Main.kt",
                    r#"package app
val k = app.^Conn::class
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "get",
            files: &[
                (
                    "cache.py",
                    r#"class Cache:
    def ^get(self, key):
        pass
"#,
                ),
                (
                    "main.py",
                    r#"from redis import Redis
redis = Redis()
redis.get("k")
"#,
                ),
            ],
            listed: &["main.py:3"],
        },
        Case {
            name: "emit",
            files: &[
                (
                    "bus.ts",
                    r#"export class Bus {
  ^emit(): void {}
}
"#,
                ),
                (
                    "main.ts",
                    r#"import { EventEmitter } from "events";
const events = new EventEmitter();
events.emit();
"#,
                ),
            ],
            listed: &["main.ts:3"],
        },
        Case {
            name: "parse",
            files: &[
                (
                    "src/cfg.rs",
                    r#"pub struct Cfg;
impl Cfg {
    pub fn ^parse() {}
}
"#,
                ),
                (
                    "src/main.rs",
                    r#"fn load<Args: clap::Parser>() { Args::parse(); }
"#,
                ),
            ],
            listed: &["src/main.rs:1"],
        },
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
                    r#"import util as u
u.^dumps(1)
"#,
                ),
            ],
            listed: &[],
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
                    r#"try:
    from fast import ^dumps
except ImportError:
    from util import ^dumps
^dumps(1)
"#,
                ),
            ],
            listed: &[],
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
                    r#"import json as j
j.dumps(1)
"#,
                ),
            ],
            listed: &["main.py:2"],
        },
        Case {
            name: "parse",
            files: &[
                (
                    "src/pkg/impl.py",
                    r#"def ^parse(x):
    return x
"#,
                ),
                (
                    "src/pkg/__init__.py",
                    r#"from .impl import ^parse
"#,
                ),
                (
                    "tests/test_a.py",
                    r#"from pkg import ^parse
^parse(1)
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "parse",
            files: &[
                (
                    "pkg/__init__.py",
                    r#"def ^parse(x):
    return x
"#,
                ),
                (
                    "pkg/b.py",
                    r#"from . import ^parse
^parse(1)
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "parse",
            files: &[
                (
                    "pkg/impl.py",
                    r#"def ^parse(x):
    return x
"#,
                ),
                (
                    "pkg/api.py",
                    r#"from .impl import ^parse
"#,
                ),
                (
                    "main.py",
                    r#"from pkg import api
api.^parse(1)
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "join",
            files: &[
                (
                    "util.js",
                    r#"function ^join(a) { return a; }
module.exports = { ^join };
"#,
                ),
                (
                    "main.js",
                    r#"const helpers = require("./util");
helpers.^join(1);
"#,
                ),
            ],
            listed: &[],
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
                    "index.ts",
                    r#"export * from "./util";
"#,
                ),
                (
                    "main.ts",
                    r#"import * as db from "./index";
db.^join("a");
"#,
                ),
            ],
            listed: &[],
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
                    r#"function f() {
  const parts = ["a"];
  parts.join(",");
  ["a"].join(",");
}
"#,
                ),
            ],
            listed: &["main.ts:3", "main.ts:4"],
        },
        Case {
            name: "new",
            files: &[
                (
                    "src/stack.rs",
                    r#"pub struct Stack<T>(T);
impl<T: Default> Stack<T> {
    pub fn ^new() -> Self { todo!() }
}
"#,
                ),
                (
                    "src/main.rs",
                    r#"mod stack;
use stack::Stack;
fn f() { Stack::<i32>::^new(); }
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "f",
            files: &[
                (
                    "a.hpp",
                    r#"namespace acme::core {
void ^f() {}
}
"#,
                ),
                (
                    "b.cpp",
                    r#"#include "a.hpp"
void g() { acme::core::^f(); }
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "f",
            files: &[
                (
                    "src/com/acme/Outer.java",
                    r#"package com.acme;
public class Outer {
    public static class Inner {
        public static void ^f() {}
    }
}
"#,
                ),
                (
                    "src/com/acme/b/Main.java",
                    r#"package com.acme.b;
import com.acme.Outer.Inner;
class Main {
    void g() { Inner.^f(); }
}
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "Run",
            files: &[
                (
                    "foo.go",
                    r#"package foo
func ^Run() {}
"#,
                ),
                (
                    "cmd/main.go",
                    r#"package main
import "github.com/x/go-foo"
func main() { foo.^Run() }
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "Make",
            files: &[
                (
                    "g/a.go",
                    r#"package g
func ^Make() {}
"#,
                ),
                (
                    "main.go",
                    r#"package main
import (
	"fmt"
	"example.com/app/g"
)
func main() {
	g.^Make()
	fmt.Make()
}
"#,
                ),
            ],
            listed: &["main.go:8"],
        },
        Case {
            name: "make",
            files: &[
                (
                    "app/Util.php",
                    r#"<?php
namespace App;
class Util {
    public static function ^make() {}
}
"#,
                ),
                (
                    "main.php",
                    r#"<?php
use App\Util as U;
U::^make();
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "parse",
            files: &[
                (
                    "parse.rb",
                    r#"def ^parse(x)
  x
end
"#,
                ),
                (
                    "main.rb",
                    r#"require_relative "parse"
^parse(1)
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "format",
            files: &[
                (
                    "util.rb",
                    r#"class Util
  def self.^format(x)
    x
  end
end
"#,
                ),
                (
                    "main.rb",
                    r#"require_relative "util"
Util.^format(1)
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "join",
            files: &[
                (
                    "util.ts",
                    "export function ^join(a: string) { return a; }\n",
                ),
                (
                    "main.ts",
                    r#"import { ^join } from "./util";
const api = { ^join };
api.^join("a");
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "dumps",
            files: &[(
                "main.py",
                r#"from json import dumps as _dumps
def ^dumps(x):
    return _dumps(x)
^dumps(1)
"#,
            )],
            listed: &[],
        },
        Case {
            name: "Error",
            files: &[(
                "src/main.rs",
                r#"use std::io::{self, Error as IoError};
pub enum ^Error { Io(IoError) }
fn f() -> ^Error { todo!() }
"#,
            )],
            listed: &[],
        },
        Case {
            name: "Parse",
            files: &[
                (
                    "Json.cs",
                    r#"namespace App;
public static class Json {
    public static void ^Parse() {}
}
"#,
                ),
                (
                    "Main.cs",
                    r#"using Newtonsoft.Json;
class M {
    void F() { Json.^Parse(); }
}
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "evict",
            files: &[
                (
                    "Cache.java",
                    r#"class Cache {
    void ^evict() {}
}
"#,
                ),
                (
                    "Main.java",
                    r#"class Main {
    static final Cache CACHE = new Cache();
    void f() { CACHE.^evict(); }
}
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "FindActive",
            files: &[
                (
                    "Repo.cs",
                    r#"public class Repo {
    public void ^FindActive() {}
}
"#,
                ),
                (
                    "Main.cs",
                    r#"class M {
    Repo Users { get; set; }
    void F() { Users.^FindActive(); }
}
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "Save",
            files: &[
                (
                    "db/db.go",
                    r#"package db
type Store struct{}
func (s *Store) ^Save() {}
"#,
                ),
                (
                    "main.go",
                    r#"package main
var DB = New()
func f() { DB.^Save() }
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "read",
            files: &[
                (
                    "src/util.rs",
                    r#"pub fn ^read() {}
"#,
                ),
                (
                    "src/lib.rs",
                    r#"mod util;
macro_rules! go {
    () => { $crate::util::^read() };
}
fn f() { crate::util::^read(); }
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "parse",
            files: &[
                (
                    "util.dart",
                    r#"void ^parse() {}
"#,
                ),
                (
                    "main.dart",
                    r#"import 'util.dart' as u;
void main() { u.^parse(); }
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "GetTenantId",
            files: &[
                (
                    "Ext.cs",
                    r#"public static class Ext {
    public static string ^GetTenantId(this HttpContext c) { return null; }
}
"#,
                ),
                (
                    "Home.cs",
                    r#"using Microsoft.AspNetCore.Mvc;
class Home : Controller {
    void F() { HttpContext.^GetTenantId(); }
}
"#,
                ),
            ],
            listed: &[],
        },
        Case {
            name: "save",
            files: &[(
                "db.py",
                r#"class Database:
    def ^save(self):
        pass

DB = Database()
DB.^save()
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
